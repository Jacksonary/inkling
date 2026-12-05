//! Application shell: tabs, workspace navigation, search and file lifecycle.

mod appearance;
mod commands;
mod floating_panel;
mod header;
mod image_delete;
mod image_preview;
mod language;
#[cfg(target_os = "linux")]
mod linux_language;
#[cfg(any(target_os = "linux", all(test, debug_assertions)))]
mod linux_prompt;
#[cfg(target_os = "macos")]
mod macos_language;
mod menus;
mod navigation;
mod outline;
mod preferences;
mod semantics;
mod sidebar;
mod sidebar_menu;
mod sidebar_search;
#[cfg(target_os = "macos")]
mod system_appearance;
mod updater;

use crate::{
    document::{Document, DocumentKind, Format},
    editor::{
        Changed, Editor, EditorEvent, ExternalImageHit, FindDirection, InlineFormat, LinkKind,
        MediaBitmap, Mode, PastedImageSource, RichPreparation, theme::ShellPalette,
    },
    workspace::{self, Entry, Recovery, RecoveryDocument, RestoreStartup},
};
use appearance::{AppearanceSettings, ContrastPreference, MotionPreference, ThemePreference};
use commands::Command;
use floating_panel::FloatingPanel;
use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, DispatchPhase, Element,
    ElementId, ElementInputHandler, Entity, EntityInputHandler, ExternalPaths, FocusHandle,
    Focusable, Font, FontWeight, GlobalElementId, ImageSource, IntoElement, KeyBinding,
    KeyDownEvent, LayoutId, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, PaintQuad, PathPromptOptions, Pixels, Point, PromptButton,
    PromptLevel, Render, Role, ScrollHandle, ShapedLine, SharedString, Style, Subscription,
    TextAlign, TextRun, Toggled, UTF16Selection, UnderlineStyle, Window, WindowAppearance,
    WindowBounds, WindowOptions, actions, canvas, div, fill, img, point, prelude::*, px, relative,
    rgb, rgba, size,
};
use image_preview::{ImagePreviewItem, ImagePreviewState};
pub use menus::set_menus;
use menus::{NativeMenuState, app_menus};
use navigation::{HeadingRef, ImageTarget, ItemKind, Navigation};
use outline::PopoverState;
use preferences::WritingPreferences;
use semantics::{Lease as SemanticLease, Probe as SemanticProbe, RevisionKey, TabSemantics};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    env, fs, io,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const RECOVERY_DELAY_MS: u64 = 700;
const AUTOSAVE_DELAY_MS: u64 = 1_200;
const SEARCH_OVERLAY_MARGIN: f32 = 16.;
const MACOS_TITLEBAR_HEIGHT: f32 = 28.;
// With the sidebar visible, the traffic lights sit over its empty top row. When
// it is hidden, reserve the same native hit targets in the editor title band.
const MACOS_TITLEBAR_SIDE_INSET: f32 = 84.;
static DARK_UI: AtomicBool = AtomicBool::new(false);
static HIGH_CONTRAST_UI: AtomicBool = AtomicBool::new(false);

fn ui_shell() -> ShellPalette {
    ShellPalette::for_preferences(
        DARK_UI.load(Ordering::Relaxed),
        HIGH_CONTRAST_UI.load(Ordering::Relaxed),
    )
}

#[cfg(any(target_os = "linux", test))]
fn theme_name_is_high_contrast(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase().replace(['_', '-', ' '], "");
    normalized.contains("highcontrast")
        || normalized.contains("adwaitahc")
        || normalized.contains("contrastwhite")
        || normalized.contains("contrastblack")
}

fn system_requests_high_contrast() -> bool {
    #[cfg(target_os = "macos")]
    if let Some(high_contrast) = system_appearance::system_high_contrast() {
        return high_contrast;
    }
    #[cfg(target_os = "linux")]
    if let Ok(theme) = std::env::var("GTK_THEME") {
        return theme_name_is_high_contrast(&theme);
    }
    false
}

fn ui_bg() -> u32 {
    ui_shell().background
}
fn ui_panel() -> u32 {
    ui_shell().panel
}
fn ui_panel_hover() -> u32 {
    ui_shell().panel_hover
}
fn ui_border() -> u32 {
    ui_shell().border
}
fn ui_ink() -> u32 {
    ui_shell().text
}
fn ui_muted() -> u32 {
    ui_shell().secondary
}
fn ui_tertiary() -> u32 {
    ui_shell().tertiary
}
fn ui_accent() -> u32 {
    ui_shell().accent
}
fn ui_selection() -> u32 {
    ui_shell().selection
}
fn ui_icon_ink() -> u32 {
    ui_tertiary()
}
fn ui_mode_selected_bg() -> u32 {
    ui_shell().mode_selected_bg
}
fn ui_mode_selected_text() -> u32 {
    ui_shell().mode_selected_text
}

fn ui_scrim() -> gpui::Rgba {
    rgba(if DARK_UI.load(Ordering::Relaxed) {
        0x00000066
    } else {
        0x00000026
    })
}

fn ui_font_family() -> &'static str {
    if cfg!(target_os = "macos") {
        ".SystemUIFont"
    } else if cfg!(windows) {
        "Segoe UI"
    } else {
        "sans-serif"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnnouncementKind {
    /// Rapidly changing result counts are coalesced and announced once the
    /// query settles.
    Results,
    /// Caret/row movement can repeat quickly while a key is held.
    Location,
    /// Discrete state changes are announced immediately and deduplicated.
    Empty,
    Loading,
    Mode,
    /// Save/recovery failures must never be rate-limited away.
    #[allow(dead_code)]
    Error,
}

const LOCATION_ANNOUNCE_INTERVAL: Duration = Duration::from_millis(150);
const RESULT_ANNOUNCE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
enum AnnouncementPlan {
    Deliver,
    /// Deliver this message after the remaining quiet interval unless a newer
    /// plan supersedes it.
    Coalesce(Duration),
}

/// Deduplicate live-region messages and rate-limit the categories that change
/// on every keystroke or arrow press. The visible status text is not delayed;
/// only the polite announcement is.
#[derive(Default)]
struct AnnouncementGate {
    last: Option<(AnnouncementKind, SharedString)>,
    last_result_at: Option<Instant>,
    last_location_at: Option<Instant>,
}

impl AnnouncementGate {
    fn plan(
        &self,
        kind: AnnouncementKind,
        message: &SharedString,
        now: Instant,
    ) -> Option<AnnouncementPlan> {
        if self.last.as_ref().is_some_and(|(_, last)| last == message) {
            return None;
        }
        let (last_at, interval) = match kind {
            AnnouncementKind::Results => (&self.last_result_at, RESULT_ANNOUNCE_INTERVAL),
            AnnouncementKind::Location => (&self.last_location_at, LOCATION_ANNOUNCE_INTERVAL),
            _ => return Some(AnnouncementPlan::Deliver),
        };
        match last_at {
            Some(at) => {
                let elapsed = now.saturating_duration_since(*at);
                if elapsed < interval {
                    Some(AnnouncementPlan::Coalesce(interval - elapsed))
                } else {
                    Some(AnnouncementPlan::Deliver)
                }
            }
            None => Some(AnnouncementPlan::Deliver),
        }
    }

    fn commit(&mut self, kind: AnnouncementKind, message: SharedString, now: Instant) {
        match kind {
            AnnouncementKind::Results => self.last_result_at = Some(now),
            AnnouncementKind::Location => self.last_location_at = Some(now),
            _ => {}
        }
        self.last = Some((kind, message));
    }
}

#[derive(Default)]
struct FindState {
    open: bool,
    replace_open: bool,
    status: Option<SharedString>,
    live_status: Option<SharedString>,
    announcement_gate: AnnouncementGate,
    announcement_generation: u64,
    announcement_task: Option<gpui::Task<()>>,
    count_generation: u64,
    count_task: Option<gpui::Task<()>>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl FindState {
    fn announcement_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }
}

fn find_live_announcement(find: &FindState) -> SharedString {
    find.live_status
        .clone()
        .or_else(|| find.status.clone())
        .unwrap_or_else(|| tr!("输入查找文字", "Enter search text").into())
}

fn app_name() -> &'static str {
    tr!("轻墨", "Inkling")
}

fn language_help_text() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        tr!(
            "切换界面语言后需重启轻墨，窗口标题与应用内文案会一起切换。",
            "Restart Inkling after switching the interface language; the window title and in-app copy will switch together."
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        tr!(
            "切换界面语言后需重启轻墨，菜单栏、Dock 或启动器名称与应用内文案会一起切换。",
            "Restart Inkling after switching the interface language; the menu bar, Dock, or launcher name and in-app copy will switch together."
        )
    }
}

fn workspace_scan_error(path: &Path, error: &io::Error) -> String {
    #[cfg(target_os = "macos")]
    if error.kind() == io::ErrorKind::PermissionDenied {
        return trf!(
            "无法读取 {path}：{error}\n\n如果工作区位于桌面、文稿或下载，请在「系统设置 → 隐私与安全性 → 文件与文件夹」中检查轻墨的访问权限，然后重新打开工作区。",
            "Could not read {path}: {error}\n\nIf the workspace is in Desktop, Documents, or Downloads, check Inkling’s access in System Settings → Privacy & Security → Files & Folders, then reopen the workspace.",
            path = path.display(),
            error = error,
        );
    }
    trf!(
        "无法读取 {path}：{error}\n\n请确认文件夹存在，且你有读取权限。",
        "Could not read {path}: {error}\n\nCheck that the folder exists and that you have permission to read it.",
        path = path.display(),
        error = error,
    )
}

fn app_state_dir() -> Option<PathBuf> {
    workspace::app_data_dir().ok()
}

/// Resolve a loaded preference for GUI startup.
///
/// A valid persisted macOS "follow system" choice resolves from the device or
/// global locale. `NSLocale::preferredLanguages` may still have a stale
/// per-app override as its first item, which must not replace the Rust UI
/// language for one launch. Without a valid `language.v1`, resolution remains
/// application-aware so a first-launch choice made in macOS System Settings is
/// still respected.
fn resolve_saved_language(
    preference: language::LanguagePreference,
    persisted: bool,
) -> crate::i18n::Lang {
    #[cfg(target_os = "macos")]
    if persisted && preference == language::LanguagePreference::System {
        return crate::i18n::global_system_lang();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = persisted;
    preference.resolve()
}

/// Read the saved UI language from a validated application data directory and
/// install it before menus, windows, or IPC are created.
///
/// This is read-only: it never creates the directory and never rewrites Linux
/// launcher entries or macOS defaults. Headless exports and diagnostics do not
/// call this; they keep the global device language installed by `main`. A
/// normal GUI calls it before the instance check so IPC errors use the saved
/// language.
pub fn read_language(state_dir: &Path) {
    let (preference, persisted) = language::load_with_presence(Some(state_dir));
    crate::i18n::set_lang(resolve_saved_language(preference, persisted));
}

/// Reconcile OS-owned language metadata for the primary GUI.
///
/// The primary re-reads `language.v1` after winning the instance lock so a
/// preference saved during startup wins ties. Only a primary GUI calls this
/// entry point; CLI exports and scratch diagnostics never rewrite OS state.
/// The macOS override is skipped on first launch so an OS per-app language
/// choice survives. With a valid persisted System choice, the Rust UI uses the
/// device or global locale while the app-domain override is removed.
pub fn sync_primary_language(state_dir: &Path) {
    let (preference, persisted) = language::load_with_presence(Some(state_dir));
    crate::i18n::set_lang(resolve_saved_language(preference, persisted));

    // GUI bundle naming may already have been resolved before startup, so this
    // launch may keep that name. Reconcile the override now so a manual defaults
    // change or a partially completed previous save heals on the next launch.
    #[cfg(target_os = "macos")]
    if persisted && let Err(error) = macos_language::set_override(preference) {
        eprintln!("failed to sync macOS language override: {error}");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = persisted;

    // The launcher entry is the closest Linux equivalent of a localized
    // application-menu name. It is owned by the per-user install, so only
    // touch it when it already exists.
    #[cfg(target_os = "linux")]
    if let Err(error) = linux_language::sync_desktop_name(crate::i18n::lang()) {
        eprintln!("failed to sync Linux launcher name: {error}");
    }
}

fn resolved_dark(theme: ThemePreference, system: WindowAppearance) -> bool {
    match theme {
        ThemePreference::Dark => true,
        ThemePreference::Light => false,
        ThemePreference::System => matches!(
            system,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    }
}

fn apply_theme_preference(theme: ThemePreference, cx: &App) -> WindowAppearance {
    if theme == ThemePreference::System {
        #[cfg(target_os = "macos")]
        if let Some(appearance) = system_appearance::apply_system_appearance() {
            return appearance;
        }
    }
    cx.set_window_appearance(theme.appearance());
    cx.window_appearance()
}

/// A successful write always advances the document snapshot, even when newer
/// text arrived while it was running. Only the revision that was actually
/// written may become clean.
fn successful_write_state(saved_revision: u64, current_revision: u64) -> (u64, bool) {
    (saved_revision, saved_revision != current_revision)
}

/// Selects a workspace for startup restoration without letting crash recovery
/// override the user's "do not restore" choice. Recovery documents can still
/// open as dirty tabs; only their remembered workspace is suppressed.
fn startup_workspace_folder(
    strategy: RestoreStartup,
    session_folder: Option<PathBuf>,
    recovered_folder: Option<PathBuf>,
) -> Option<PathBuf> {
    if strategy == RestoreStartup::None {
        None
    } else {
        session_folder.or(recovered_folder)
    }
}

actions!(
    app,
    [
        NewNote,
        OpenNote,
        OpenFolder,
        SaveNote,
        SaveCopy,
        CloseNote,
        QuitApp,
        ToggleSource,
        RichMode,
        SourceMode,
        ReadingMode,
        NextTab,
        PrevTab,
        FocusSearch,
        FocusNext,
        FocusPrevious,
        ToggleSidebar,
        RefreshWorkspace,
        OpenCommandPalette,
        FindInDocument,
        ReplaceInDocument,
        FormatBold,
        FormatItalic,
        FormatStrike,
        FormatCode,
        FormatLink,
        Heading1,
        Heading2,
        Heading3,
        Quote,
        BulletList,
        NumberedList,
        TaskList,
        InsertTable,
        InsertImage,
        PasteImage,
        ExportHtml,
        ExportPdf,
        PrintDocument,
        ToggleFocusMode,
        ToggleTypewriterMode,
        ToggleOutline,
        ToggleBookmark,
        NextBookmark,
        PrevBookmark,
        QuickOpen,
        OpenRecent,
        FollowLinkAtCursor,
        UndoDocument,
        RedoDocument,
        EditImageProperties,
        ToggleHeadingFold,
        OpenPreferences,
        CloseOverlay,
        PreviousImage,
        NextImage,
        FontLarger,
        FontSmaller
    ]
);

#[derive(Clone)]
struct Heading {
    level: usize,
    text: String,
    line: usize,
    id: Option<String>,
    anchor: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabDisposition {
    Keep,
    Preview,
    KeepPreview,
}

struct PendingPreviewOpen {
    path: PathBuf,
    disposition: TabDisposition,
    next_preview: Option<PathBuf>,
    _task: gpui::Task<()>,
}

struct Tab {
    id: u64,
    disposition: TabDisposition,
    editor: Entity<Editor>,
    media: Rc<crate::media::NativeMediaProvider>,
    _editor_events: Subscription,
    _editor_ui_events: Subscription,
    document: Option<Document>,
    document_kind: DocumentKind,
    path_hint: Option<PathBuf>,
    dirty: bool,
    revision: u64,
    semantics: TabSemantics,
    force_save_as: bool,
    external_changed: bool,
    /// Disk revision whose external-change prompt, warning, or reload was
    /// already presented. This suppresses repeated polling work while allowing
    /// deliberate tab activation to present the conflict again.
    external_prompt_disk_revision: Option<u64>,
    /// Invalidates older background reloads when a newer one starts.
    external_reload_generation: u64,
    outline: Vec<Heading>,
    outline_revision: Option<(RevisionKey, Option<usize>)>,
    outline_pending: Option<(RevisionKey, usize)>,
    /// TOC branch keys collapsed for this document. Hidden descendants keep
    /// their own entries so restoring an ancestor restores the same tree.
    outline_collapsed: BTreeSet<String>,
    outline_generation: u64,
    outline_debounce_pending: bool,
    /// Delayed automatic file-save request for this tab. Every edit advances
    /// this token; an older timer silently does nothing.
    autosave_generation: u64,
    saving: bool,
    /// Revision of the text represented by the current `Document` snapshot on
    /// disk. Successful writes advance the `Document` stamp even when the user
    /// has already typed a newer revision.
    committed_disk_revision: u64,
    /// Revision included in the last successfully written recovery snapshot.
    recovery_revision: Option<u64>,
    /// Format of the recovered original while the draft has no disk snapshot.
    recovered_format: Format,
    /// A failed automatic write. Automatic file writes stay blocked so a
    /// conflict or read-only file is always represented by a recovery draft.
    write_blocked: bool,
    /// A manual save requested while another write for this tab is in flight.
    queued_manual_save: bool,
    queued_save_as: bool,
    close_after_save: bool,
    bookmarks: BTreeSet<usize>,
    /// Last Reading top-line/intra-row location for this tab. Reader is one
    /// shared entity, so this per-tab value is what survives document switches.
    reader_anchor: Option<crate::reader::ReaderViewportAnchor>,
    /// The latest explicit source line requested before its Reading view was ready.
    reader_pending_jump: Option<(RevisionKey, usize)>,
    image_deletions: image_delete::ImageDeletions,
}

impl Tab {
    fn is_preview(&self) -> bool {
        self.disposition == TabDisposition::Preview
    }

    fn path(&self) -> Option<&Path> {
        self.document
            .as_ref()
            .map(|d| d.path.as_path())
            .or(self.path_hint.as_deref())
    }
    fn title(&self) -> SharedString {
        self.path()
            .and_then(|path| path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("未命名", "Untitled").into())
            .into()
    }
    fn mode(&self, cx: &App) -> Mode {
        self.editor.read(cx).mode()
    }
    fn document_kind(&self) -> DocumentKind {
        self.document_kind
    }
    fn save_format(&self) -> Format {
        self.document
            .as_ref()
            .map_or(self.recovered_format, |document| document.format)
    }
    fn is_plain_text(&self) -> bool {
        self.document_kind().is_plain_text()
    }
    fn text(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }
    /// Text safe to write to disk: active IME preedit is excluded so an
    /// autosave or explicit save cannot persist raw Pinyin before it commits.
    fn persistable_text(&self, cx: &App) -> String {
        self.editor.read(cx).persistable_text(cx)
    }
    fn semantic_probe(&self, cx: &App) -> SemanticProbe {
        let editor = self.editor.read(cx);
        SemanticProbe {
            tab_revision: self.revision,
            editor_revision: editor.source_revision(),
            composing: editor.is_composing(cx),
        }
    }
    fn semantic_lease(&mut self, cx: &App) -> Option<Arc<SemanticLease>> {
        if self.is_plain_text() {
            return None;
        }
        let probe = self.semantic_probe(cx);
        let editor = self.editor.clone();
        Some(self.semantics.capture(self.id, probe, || {
            editor.read(cx).snapshot_committed_markdown(cx)
        }))
    }
    fn matches_semantic(&self, key: RevisionKey, cx: &App) -> bool {
        !self.is_plain_text() && self.semantics.matches(key, self.semantic_probe(cx))
    }
    fn current_outline_revision(&self, cx: &App) -> Option<(RevisionKey, Option<usize>)> {
        self.outline_revision.filter(|(key, draft)| {
            self.matches_semantic(*key, cx) && self.editor.read(cx).outline_draft_line(cx) == *draft
        })
    }
    fn outline_is_pending(&self, cx: &App) -> bool {
        if self.is_plain_text()
            || self.is_composing(cx)
            || self.current_outline_revision(cx).is_some()
        {
            return false;
        }
        self.semantics.publishing_nonblank(self.semantic_probe(cx))
            || self.outline_pending.is_some_and(|(key, line)| {
                self.matches_semantic(key, cx)
                    && self.editor.read(cx).outline_draft_line(cx) == Some(line)
            })
            || (self.outline_debounce_pending && self.editor.read(cx).has_nonblank_source())
    }
    fn is_composing(&self, cx: &App) -> bool {
        self.editor.read(cx).is_composing(cx)
    }
    fn can_auto_save_file(&self) -> bool {
        self.dirty
            && !self.saving
            && !self.force_save_as
            && !self.external_changed
            && !self.write_blocked
            && self
                .document
                .as_ref()
                .is_some_and(Document::can_save_in_place)
    }
    fn persisted_to_recovery(&self) -> bool {
        self.recovery_revision == Some(self.revision)
    }
    fn safely_persisted(&self) -> bool {
        !self.dirty || self.persisted_to_recovery()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableFinish {
    None,
    Committed,
    Rejected,
}

struct TableHost {
    generation: u64,
    tab_id: u64,
    base_offset: usize,
    expected_source: String,
}

/// Validate a table patch against the exact table snapshot last accepted from
/// this host, then apply it to a copy of the document. This keeps queued table
/// events ordered without relying on a delayed `Changed` notification.
fn checked_table_patch(
    text: &str,
    base_offset: usize,
    expected_source: &str,
    patch: &crate::tables::TablePatch,
) -> Result<String, String> {
    let layout = crate::tables::find_table(text, base_offset).map_err(|_| {
        tr!(
            "找不到对应的表格，可能已被修改或删除。",
            "Could not find the table; it may have been changed or removed."
        )
        .to_owned()
    })?;
    if layout.range.start != base_offset {
        return Err(tr!(
            "表格位置已发生变化，请重新打开表格编辑器后再试。",
            "The table position changed. Reopen the table editor and try again."
        )
        .into());
    }
    let current_table = &text[layout.range.clone()];
    if current_table != expected_source {
        return Err(tr!(
            "表格内容已在其他位置被修改，请重新打开表格编辑器。",
            "The table was changed elsewhere. Reopen the table editor."
        )
        .into());
    }
    if patch.range.start < layout.range.start || patch.range.end > layout.range.end {
        return Err(tr!(
            "修改范围超出当前表格，请重新打开表格编辑器。",
            "The change extends beyond the current table. Reopen the table editor."
        )
        .into());
    }
    if text.get(patch.range.clone()) != Some(patch.expected.as_str()) {
        return Err(tr!(
            "表格内容已变化，无法应用这次修改。",
            "The table changed; this edit could not be applied."
        )
        .into());
    }
    let mut updated = text.to_owned();
    updated.replace_range(patch.range.clone(), &patch.replacement);
    crate::tables::find_table(&updated, base_offset).map_err(|_| {
        tr!(
            "修改后的表格格式有误，无法保存。",
            "The edited table is malformed and could not be saved."
        )
        .to_owned()
    })?;
    Ok(updated)
}

enum FolderLoad {
    Open,
    Refresh { reveal_dir: Option<PathBuf> },
    RestoreAndOpen(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspaceSwitchPhase {
    AwaitingDecision,
    SavingAll,
    ClearingRecovery,
}

struct PendingWorkspaceSwitch {
    generation: u64,
    path: PathBuf,
    entries: Vec<Entry>,
    scan_complete: bool,
    phase: Option<WorkspaceSwitchPhase>,
    save_queue: VecDeque<u64>,
    saving_tab: Option<u64>,
    recovery_cleared: bool,
    discard_changes: bool,
}

struct Probe {
    path: PathBuf,
    source: bool,
    exercise: bool,
    keep_open: bool,
    started: Instant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QuickMode {
    #[default]
    Files,
    Recent,
}

#[derive(Clone, Debug)]
struct QuickRow {
    label: String,
    detail: String,
    path: Option<PathBuf>,
    line: Option<usize>,
}

const QUICK_RESULT_LIMIT: usize = 24;

fn quick_file_rows(entries: &[Entry], query: &str, in_workspace: bool) -> Vec<QuickRow> {
    workspace::quick_open(entries, query, QUICK_RESULT_LIMIT)
        .into_iter()
        .map(|matched| QuickRow {
            label: display_path(&matched.entry.relative),
            detail: if in_workspace {
                tr!("工作区文件", "Workspace files").into()
            } else {
                tr!("同目录文件", "Files in the same folder").into()
            },
            path: Some(matched.entry.path),
            line: None,
        })
        .collect()
}

#[derive(Default)]
struct QuickState {
    visible: bool,
    mode: QuickMode,
    selection: usize,
    scroll: ScrollHandle,
    rows: Vec<QuickRow>,
    anchor_revision: Option<(RevisionKey, Option<usize>)>,
    anchor_loading: bool,
    recent_paths: Vec<PathBuf>,
    /// Standalone files have no workspace folder. Keep a bounded sibling scan
    /// so Quick Open still works when only one note was opened.
    fallback_root: Option<PathBuf>,
    fallback_entries: Arc<[Entry]>,
    loading: bool,
    generation: u64,
    search_generation: u64,
    ranking: Option<gpui::Task<()>>,
    live_message: Option<SharedString>,
    announcement_gate: AnnouncementGate,
    announcement_generation: u64,
    announcement_task: Option<gpui::Task<()>>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl QuickState {
    fn announcement_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }
}

fn quick_progress(quick: &QuickState, query: &str) -> Option<&'static str> {
    if quick.mode == QuickMode::Files && query.trim_start().starts_with('#') {
        return quick.anchor_loading.then(|| tr!("正在搜索…", "Searching…"));
    }
    if quick.ranking.is_some() {
        return Some(tr!("正在搜索…", "Searching…"));
    }
    quick.loading.then(|| match quick.mode {
        QuickMode::Files => tr!("正在读取文件…", "Reading files…"),
        QuickMode::Recent => tr!("正在加载最近文件…", "Loading recent files…"),
    })
}

fn quick_live_kind(quick: &QuickState, query: &str) -> AnnouncementKind {
    if quick_progress(quick, query).is_some() {
        AnnouncementKind::Loading
    } else if quick.rows.is_empty() {
        AnnouncementKind::Empty
    } else {
        AnnouncementKind::Results
    }
}

fn quick_live_announcement(quick: &QuickState, query: &str) -> SharedString {
    if let Some(row) = quick.rows.get(quick.selection) {
        return trf!(
            "第 {index} 项，共 {count} 项：{label}，{detail}",
            "Result {index} of {count}: {label}, {detail}",
            index = quick.selection + 1,
            count = quick.rows.len(),
            label = row.label,
            detail = row.detail,
        )
        .into();
    }
    if let Some(progress) = quick_progress(quick, query) {
        return progress.into();
    }
    if quick.mode == QuickMode::Files && query.trim_start().starts_with('#') {
        tr!(
            "当前文档中没有匹配的标题",
            "No matching headings in this document"
        )
        .into()
    } else if quick.mode == QuickMode::Recent {
        tr!("没有匹配的最近文件", "No matching recent files").into()
    } else {
        tr!(
            "没有匹配的 Markdown 或纯文本文件",
            "No matching Markdown or plain text files"
        )
        .into()
    }
}

struct ImageEditorState {
    tab_id: u64,
    expected: String,
    target: ImageTarget,
    invalid_width: bool,
    placement: FloatingPanel,
}

struct NavigationIntent {
    key: RevisionKey,
    path: Option<PathBuf>,
    mode: Mode,
    selection: Range<usize>,
    focus: Option<FocusHandle>,
}

struct NativeIntentIdentity {
    request: u64,
    key: RevisionKey,
    editor_revision: u64,
    path: Option<PathBuf>,
    from: Mode,
    selection: (usize, usize),
    focus: Option<FocusHandle>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FoldTarget {
    AtCaret(usize),
    All {
        folded: bool,
        line: usize,
    },
    Painted {
        line: usize,
        was_folded: bool,
        display: u64,
    },
}

struct PendingFold {
    identity: NativeIntentIdentity,
    target: FoldTarget,
}

struct ReaderHost {
    tab_id: u64,
    revision: RevisionKey,
    folded_heads: Vec<usize>,
    entity: Entity<crate::reader::Reader>,
    _events: Subscription,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Alert {
    title: SharedString,
    detail: SharedString,
}

/// An unsupported file selected in the editor. This is a transient
/// read-only page, not a tab or a draft: no bytes are read or written and the
/// previously active note stays untouched in its tab.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnsupportedFile {
    path: PathBuf,
    /// Workspace-relative path when the file is inside the open folder; used
    /// for the breadcrumb and the in-pane identification.
    relative: PathBuf,
    /// Human-readable extension label, e.g. `PNG`, `DOCX`, or `无扩展名`.
    format: String,
}

impl UnsupportedFile {
    fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path(&self.path))
    }
}

fn editor_document_path(path: PathBuf) -> Result<PathBuf, PathBuf> {
    if !workspace::is_supported_document(&path) {
        return Err(path);
    }
    let canonical = path.canonicalize().unwrap_or(path);
    // The resolved name controls the editor mode and the file we write back.
    if !workspace::is_supported_document(&canonical) {
        return Err(canonical);
    }
    Ok(canonical)
}

fn unsupported_format_label(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty())
        .map(str::to_uppercase)
        .unwrap_or_else(|| tr!("无扩展名", "No extension").to_owned())
}

#[derive(Clone, Debug)]
struct ImageInsertion {
    tab_id: u64,
    range: Range<usize>,
    revision: u64,
    fallback_to_current: bool,
    drop_editor_revision: Option<u64>,
}

struct PendingExternalImageDrop {
    tab_id: u64,
    path: Option<PathBuf>,
    mode: Mode,
    editor_revision: u64,
    generation: u64,
    hit: ExternalImageHit,
    sources: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
struct PendingImageImport {
    insertion: ImageInsertion,
    sources: Vec<PastedImageSource>,
}

/// Immutable identity for an externally visible document snapshot. Background
/// checks compare every field before changing text or presenting a prompt.
#[derive(Clone)]
struct ExternalTabSnapshot {
    id: u64,
    path: PathBuf,
    revision: u64,
    dirty: bool,
    committed_disk_revision: u64,
}

impl ExternalTabSnapshot {
    fn from_tab(tab: &Tab) -> Option<Self> {
        Some(Self {
            id: tab.id,
            path: tab.document.as_ref()?.path.clone(),
            revision: tab.revision,
            dirty: tab.dirty,
            committed_disk_revision: tab.committed_disk_revision,
        })
    }
}

/// Serializes recovery snapshot writes and clears. This token deliberately
/// covers only the single atomic recovery file; per-document file saves use
/// their own tab state and must never cancel another tab's write.
#[derive(Clone)]
struct DraftIo {
    generation: Arc<AtomicU64>,
    lock: Arc<Mutex<()>>,
}

struct RecoveryWrite {
    recovery: Recovery,
    revisions: Vec<(u64, u64)>,
}

impl DraftIo {
    fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            lock: Arc::new(Mutex::new(())),
        }
    }

    fn begin(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == generation
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Clone)]
struct PreferenceFocus {
    handle: FocusHandle,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

pub struct Inkling {
    tabs: Vec<Tab>,
    active: Option<usize>,
    next_tab_id: u64,
    folder: Option<PathBuf>,
    /// A startup fallback. Do not publish it as the active workspace until
    /// the explorer has loaded its entries.
    recovered_workspace: Option<PathBuf>,
    entries: Arc<[Entry]>,
    /// A non-Markdown explorer selection rendered in place of the document.
    /// `None` means the normal editor is visible.
    unsupported: Option<UnsupportedFile>,
    unsupported_focus: FocusHandle,
    search_input: Entity<SearchInput>,
    _search_events: Subscription,
    sidebar_search: sidebar_search::SidebarSearchState,
    sidebar_search_input: Entity<SearchInput>,
    _sidebar_search_events: Subscription,
    find_input: Entity<SearchInput>,
    replace_input: Entity<SearchInput>,
    _find_events: Subscription,
    _replace_events: Subscription,
    find: FindState,
    palette_visible: bool,
    palette_selection: usize,
    palette_scroll: ScrollHandle,
    palette_return_focus: Option<FocusHandle>,
    theme: ThemePreference,
    contrast: ContrastPreference,
    motion: MotionPreference,
    dark_ui: bool,
    high_contrast_ui: bool,
    _appearance_events: Subscription,
    #[cfg(target_os = "macos")]
    _system_appearance_observer: system_appearance::SystemAppearanceObserver,
    #[cfg(target_os = "macos")]
    _system_accessibility_observer: system_appearance::AccessibilityDisplayObserver,
    focus_mode: bool,
    typewriter_mode: bool,
    sidebar_visible: bool,
    sidebar: sidebar::SidebarState,
    sidebar_resize_pending: bool,
    sidebar_menu: Option<sidebar_menu::SidebarMenu>,
    sidebar_name_prompt: Option<sidebar_menu::SidebarNamePrompt>,
    recycle_prompt: Option<sidebar_menu::RecyclePrompt>,
    sidebar_menu_focus: FocusHandle,
    workspace_picker_focus_handles: Vec<FocusHandle>,
    workspace_picker_items: Vec<sidebar::WorkspacePickerItem>,
    workspace_picker_scroll: ScrollHandle,
    sidebar_clipboard: Option<sidebar_menu::TreeClipboard>,
    close_tab_queue: VecDeque<u64>,
    sidebar_focus: FocusHandle,
    sidebar_scroll: gpui::UniformListScrollHandle,
    sidebar_browse_scroll: Option<Point<Pixels>>,
    sidebar_search_scroll: ScrollHandle,
    busy: bool,
    pending_preview_open: Option<PendingPreviewOpen>,
    pending_image_imports: BTreeMap<u64, PendingImageImport>,
    image_drop_marker: Option<(u64, u64, Bounds<Pixels>)>,
    image_drop_generation: u64,
    folder_scan_generation: u64,
    /// Generation for the in-flight workspace switch destination scan. Kept
    /// separate from `folder_scan_generation` so refreshing the outgoing
    /// workspace cannot invalidate the pending switch and strand it.
    workspace_switch_generation: u64,
    pending_workspace_switch: Option<PendingWorkspaceSwitch>,
    recent_workspaces: Vec<PathBuf>,
    image_imports_inflight: usize,
    image_restores_inflight: usize,
    draft_io: DraftIo,
    recovery_generation: u64,
    recovery_io_pending: usize,
    recovery_manifest: Vec<(u64, u64)>,
    /// Leave an unreadable startup snapshot alone until the next launch.
    recovery_startup_blocked: bool,
    quit_requested: bool,
    quit_recovery_blocked: bool,
    recovery_write_alerted: bool,
    recovery_clear_alerted: bool,
    prompting: bool,
    pending_alerts: VecDeque<Alert>,
    active_alert: Option<Alert>,
    alert_pump_scheduled: bool,
    root_ready: bool,
    focus_handle: FocusHandle,
    quick_focus: FocusHandle,
    native_menu_state: Option<NativeMenuState>,
    probe: Option<Probe>,
    session_restore_queue: VecDeque<PathBuf>,
    /// Tab saved as active by the session being restored. Applied only after
    /// every queued document has opened, because each open activates its tab.
    session_restore_active: Option<PathBuf>,
    external_polling_started: bool,
    table_view: Option<Entity<crate::tables::TableView>>,
    _table_events: Option<Subscription>,
    table_host: Option<TableHost>,
    table_generation: u64,
    table_pending_changes: BTreeMap<u64, usize>,
    quick: QuickState,
    quick_input: Entity<SearchInput>,
    _quick_events: Subscription,
    quick_return_focus: Option<FocusHandle>,
    image_editor: Option<ImageEditorState>,
    image_preview: Option<ImagePreviewState>,
    image_preview_request: u64,
    pending_rich: Option<NativeIntentIdentity>,
    rich_request: u64,
    pending_fold: Option<PendingFold>,
    fold_request: u64,
    image_preview_focus: FocusHandle,
    image_alt_input: Entity<SearchInput>,
    image_width_input: Entity<SearchInput>,
    _image_alt_events: Subscription,
    _image_width_events: Subscription,
    writing: WritingPreferences,
    writing_io: DraftIo,
    sidebar_width: Option<f32>,
    theme_io: DraftIo,
    workspace_preferences_io: DraftIo,
    workspace_preferences: workspace::Preferences,
    session_io: DraftIo,
    startup_session: Option<workspace::Session>,
    session_write_alerted: bool,
    state_dir: Option<PathBuf>,
    #[cfg(any(target_os = "macos", test))]
    language_scope: language::LanguageScope,
    language_preference: language::LanguagePreference,
    #[cfg(test)]
    language_platform_writer: Option<LanguagePlatformWriter>,
    updater: updater::Updater,
    preferences_visible: bool,
    preferences_placement: FloatingPanel,
    preferences_shortcuts_visible: bool,
    preferences_focus: FocusHandle,
    preferences_return_focus: Option<FocusHandle>,
    /// Focus handles for settings controls, keyed by their element id. Cached
    /// so the modal can cycle Tab within the dialog without rebuilding focus
    /// state on every frame.
    preferences_focus_handles: RefCell<BTreeMap<String, PreferenceFocus>>,
    /// Control order recorded during the last settings render. Tab and
    /// Shift-Tab wrap through this list while the modal is open.
    preferences_tab_order: RefCell<Vec<PreferenceFocus>>,
    preferences_scroll: ScrollHandle,
    reader: Option<ReaderHost>,
    outline_focus: FocusHandle,
    _outline_focus_events: Option<Subscription>,
    outline_popover: PopoverState,
    outline_scroll: ScrollHandle,
}

fn outline_pointer_updated(
    entity: &Entity<Inkling>,
    inside: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let transition = entity.update(cx, |this, _| {
        this.outline_popover.pointer_transition(inside)
    });
    match transition {
        outline::PointerTransition::Unchanged => {}
        outline::PointerTransition::Entered { opened } => {
            if opened {
                entity.update(cx, |this, cx| {
                    this.update_active_outline(window, cx);
                    cx.notify();
                });
            }
        }
        outline::PointerTransition::Left { generation } => {
            schedule_outline_hover_close(entity.clone(), generation, true, window, cx);
        }
    }
}

fn schedule_outline_hover_close(
    entity: Entity<Inkling>,
    generation: u64,
    recheck_bounds: bool,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            _ = cx.update(|window, cx| {
                _ = entity.update(cx, |this, cx| {
                    let closed = if recheck_bounds {
                        this.outline_popover
                            .finish_pointer_leave_at(generation, window.mouse_position())
                    } else {
                        this.outline_popover.finish_pointer_leave(generation)
                    };
                    if closed {
                        cx.notify();
                    }
                });
            });
        })
        .detach();
}

fn observe_outline_hover(entity: Entity<Inkling>, bounds: Bounds<Pixels>, window: &mut Window) {
    window.on_mouse_event({
        let entity = entity.clone();
        move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            outline_pointer_updated(&entity, bounds.contains(&event.position), window, cx);
        }
    });
    window.on_mouse_event(move |_: &MouseExitEvent, phase, window, cx| {
        if phase != DispatchPhase::Capture {
            return;
        }
        let generation = entity.update(cx, |this, _| this.outline_popover.pointer_exited());
        if let Some(generation) = generation {
            schedule_outline_hover_close(entity.clone(), generation, false, window, cx);
        }
    });
}

#[cfg(test)]
type LanguagePlatformWriter = Rc<dyn Fn(language::LanguagePreference) -> io::Result<()>>;

impl Inkling {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_shell(window, cx, false)
    }

    /// Open the normal window shell with state restricted to the caller's
    /// scratch runtime directory. The language setter may persist `language.v1`
    /// there, but must not mirror the choice into platform-owned metadata.
    pub fn new_for_diagnostics(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_shell(window, cx, true)
    }

    fn new_shell(window: &mut Window, cx: &mut Context<Self>, diagnostic: bool) -> Self {
        let state_dir = app_state_dir();
        let updater = updater::Updater::new(!diagnostic, state_dir.as_deref());
        #[cfg(any(target_os = "macos", test))]
        let language_scope = if diagnostic {
            language::LanguageScope::Diagnostic
        } else {
            language::LanguageScope::Ordinary
        };
        let appearance_settings = appearance::load(state_dir.as_deref());
        let theme = appearance_settings.theme;
        let contrast = appearance_settings.contrast;
        let motion = appearance_settings.motion;
        let appearance = apply_theme_preference(theme, cx);
        let dark_ui = resolved_dark(theme, appearance);
        // High contrast has two independent sources: Inkling's explicit
        // preference and the platform accessibility setting that the r6
        // system-appearance observer follows. Either one activates the
        // independent high-contrast token set.
        let high_contrast_ui = contrast.is_high() || system_requests_high_contrast();
        DARK_UI.store(dark_ui, Ordering::Relaxed);
        HIGH_CONTRAST_UI.store(high_contrast_ui, Ordering::Relaxed);
        crate::editor::theme::set_effective_dark(dark_ui);
        crate::editor::theme::set_effective_high_contrast(high_contrast_ui);
        cx.set_reduce_motion(motion.reduces_motion());
        let appearance_events = cx.observe_window_appearance(window, |this, window, cx| {
            this.set_effective_appearance(window.appearance(), cx);
            this.invalidate_theme_views(cx);
            window.refresh();
        });
        #[cfg(target_os = "macos")]
        let system_appearance_observer = {
            let window_handle = window.window_handle();
            let async_cx = cx.to_async();
            let foreground = cx.foreground_executor().clone();
            let this = cx.weak_entity();
            system_appearance::observe_system_appearance(move || {
                let mut async_cx = async_cx.clone();
                let this = this.clone();
                foreground
                    .spawn(async move {
                        _ = window_handle.update(&mut async_cx, |_, window, cx| {
                            _ = this
                                .update(cx, |this, cx| this.refresh_system_appearance(window, cx));
                        });
                    })
                    .detach();
            })
        };
        #[cfg(target_os = "macos")]
        let system_accessibility_observer = {
            let window_handle = window.window_handle();
            let async_cx = cx.to_async();
            let foreground = cx.foreground_executor().clone();
            let this = cx.weak_entity();
            system_appearance::observe_accessibility_display_options(move || {
                let mut async_cx = async_cx.clone();
                let this = this.clone();
                foreground
                    .spawn(async move {
                        _ = window_handle.update(&mut async_cx, |_, window, cx| {
                            _ = this.update(cx, |this, cx| {
                                this.set_effective_appearance(window.appearance(), cx);
                                window.refresh();
                            });
                        });
                    })
                    .detach();
            })
        };
        let writing = preferences::load(state_dir.as_deref());
        let language_preference = language::load(state_dir.as_deref());
        let workspace_preferences = workspace::read_preferences()
            .ok()
            .flatten()
            .unwrap_or_default();
        // Window posture is window/session state. Restore it only when startup
        // restoration is enabled; a fresh launch must not inherit stale chrome.
        let restored_session = if workspace_preferences.restore_startup != RestoreStartup::None {
            workspace::read_session_for_startup()
        } else {
            Ok(workspace::SessionStartup::Loaded(None))
        };
        let (restored_session, session_alert, session_write_alerted) = match restored_session {
            Ok(workspace::SessionStartup::Loaded(session)) => (session, None, false),
            Ok(workspace::SessionStartup::Preserved { path, error }) => (
                None,
                Some(trf!(
                    "上次工作区和标签页无法恢复：{error}\n\n原会话文件已备份到：\n{path}",
                    "Could not restore the previous workspace and tabs: {error}\n\nThe original session file was backed up to:\n{path}",
                    error = error,
                    path = path.display(),
                )),
                false,
            ),
            Err(error) => (
                None,
                Some(trf!(
                    "上次工作区和标签页无法恢复：{error}\n\n原会话文件未被替换。",
                    "Could not restore the previous workspace and tabs: {error}\n\nThe original session file was left untouched.",
                    error = error,
                )),
                true,
            ),
        };
        let focus_mode = restored_session
            .as_ref()
            .is_some_and(|session| session.focus_mode);
        let typewriter_mode = restored_session
            .as_ref()
            .is_some_and(|session| session.typewriter_mode);
        let sidebar_visible = restored_session
            .as_ref()
            .map_or(true, |session| session.sidebar_visible);
        let sidebar_width = restored_session
            .as_ref()
            .and_then(|session| session.sidebar_width);
        let recent_workspaces = workspace::read_recent_workspaces().unwrap_or_default();
        let search_input = cx.new(|cx| SearchInput::new(window, cx));
        let search_events = cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => {
                    if this.palette_visible {
                        this.palette_selection = 0;
                        this.palette_scroll.set_offset(point(px(0.), px(0.)));
                        cx.notify();
                    }
                }
                SearchEvent::Submitted => {
                    if this.palette_visible {
                        this.run_palette_command(window, cx);
                    }
                }
                SearchEvent::Cancelled => this.close_command_palette(window, cx),
                SearchEvent::Next => {
                    if this.palette_visible {
                        this.move_palette_selection(1, cx);
                    }
                }
                SearchEvent::Previous => {
                    if this.palette_visible {
                        this.move_palette_selection(-1, cx);
                    }
                }
            },
        );
        let sidebar_search_input = cx.new(|cx| {
            SearchInput::new_with(
                "sidebar-search",
                tr!("搜索文件名或正文…", "Search file names or text…"),
                tr!("侧边栏搜索", "Sidebar search"),
                window,
                cx,
            )
            .centered_line()
        });
        let sidebar_search_events = cx.subscribe_in(
            &sidebar_search_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => this.sidebar_search_query_changed(window, cx),
                SearchEvent::Submitted => this.submit_sidebar_search(window, cx),
                SearchEvent::Cancelled => {
                    if this.sidebar.search_open() {
                        this.close_sidebar_search(window, cx);
                    } else {
                        this.focus_active_editor(window, cx);
                    }
                }
                SearchEvent::Next => this.move_sidebar_search_selection(1, cx),
                SearchEvent::Previous => this.move_sidebar_search_selection(-1, cx),
            },
        );
        let find_input = cx.new(|cx| {
            SearchInput::new_with(
                "document-find",
                tr!("查找…", "Find…"),
                tr!("在当前文档中查找", "Find in the current document"),
                window,
                cx,
            )
        });
        let find_events = cx.subscribe_in(
            &find_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => this.update_find_status(cx),
                SearchEvent::Submitted | SearchEvent::Next => this.find_next(window, cx),
                SearchEvent::Cancelled => this.close_find(window, cx),
                SearchEvent::Previous => this.find_previous(window, cx),
            },
        );
        let replace_input = cx.new(|cx| {
            SearchInput::new_with(
                "document-replace",
                tr!("替换为…", "Replace with…"),
                tr!("替换文本", "Replace text"),
                window,
                cx,
            )
        });
        let replace_events = cx.subscribe_in(
            &replace_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => {}
                SearchEvent::Submitted => this.replace_current(window, cx),
                SearchEvent::Cancelled => this.close_find(window, cx),
                SearchEvent::Next => this.find_next(window, cx),
                SearchEvent::Previous => this.find_previous(window, cx),
            },
        );
        let quick_input = cx.new(|cx| {
            SearchInput::new_with(
                "quick-open",
                tr!("快速打开文件…", "Quick Open…"),
                tr!(
                    "模糊查找 Markdown 或纯文本文件",
                    "Fuzzy search Markdown or plain text files"
                ),
                window,
                cx,
            )
        });
        let quick_events = cx.subscribe_in(
            &quick_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => {
                    this.quick.selection = 0;
                    this.request_quick_anchor_outline(window, cx);
                    this.refresh_quick_rows(cx);
                }
                SearchEvent::Submitted => this.run_quick_selection(window, cx),
                SearchEvent::Cancelled => this.close_quick_open(window, cx),
                SearchEvent::Next => this.move_quick_selection(1, cx),
                SearchEvent::Previous => this.move_quick_selection(-1, cx),
            },
        );
        let image_alt_input = cx.new(|cx| {
            SearchInput::new_with(
                "image-alt",
                tr!("替代文本…", "Alt text…"),
                tr!("图片替代文本", "Image alt text"),
                window,
                cx,
            )
        });
        let image_width_input = cx.new(|cx| {
            SearchInput::new_with(
                "image-width",
                tr!(
                    "宽度（px），留空则使用原始宽度",
                    "Width (px); leave empty for the original width"
                ),
                tr!("图片宽度", "Image width"),
                window,
                cx,
            )
        });
        let image_alt_events = cx.subscribe_in(
            &image_alt_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Submitted => this.apply_image_properties(window, cx),
                SearchEvent::Cancelled => this.close_image_editor(window, cx),
                _ => {}
            },
        );
        let image_width_events = cx.subscribe_in(
            &image_width_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => {
                    if let Some(image) = &mut this.image_editor
                        && image.invalid_width
                    {
                        image.invalid_width = false;
                        cx.notify();
                    }
                }
                SearchEvent::Submitted => this.apply_image_properties(window, cx),
                SearchEvent::Cancelled => this.close_image_editor(window, cx),
                _ => {}
            },
        );
        let focus_handle = cx.focus_handle();
        let quick_focus = cx.focus_handle();
        let image_preview_focus = cx.focus_handle();
        let outline_focus = cx.focus_handle();
        let sidebar_focus = cx.focus_handle();
        let mut this = Self {
            tabs: Vec::new(),
            active: None,
            next_tab_id: 1,
            folder: None,
            recovered_workspace: None,
            entries: Arc::default(),
            unsupported: None,
            unsupported_focus: cx.focus_handle(),
            search_input,
            _search_events: search_events,
            sidebar_search: sidebar_search::SidebarSearchState::default(),
            sidebar_search_input,
            _sidebar_search_events: sidebar_search_events,
            find_input,
            replace_input,
            _find_events: find_events,
            _replace_events: replace_events,
            find: FindState::default(),
            palette_visible: false,
            palette_selection: 0,
            palette_scroll: ScrollHandle::new(),
            palette_return_focus: None,
            theme,
            contrast,
            motion,
            dark_ui,
            high_contrast_ui,
            _appearance_events: appearance_events,
            #[cfg(target_os = "macos")]
            _system_appearance_observer: system_appearance_observer,
            #[cfg(target_os = "macos")]
            _system_accessibility_observer: system_accessibility_observer,
            focus_mode,
            typewriter_mode,
            sidebar_visible,
            sidebar: sidebar::SidebarState::default(),
            sidebar_resize_pending: false,
            sidebar_menu: None,
            sidebar_name_prompt: None,
            recycle_prompt: None,
            sidebar_menu_focus: cx.focus_handle(),
            workspace_picker_focus_handles: Vec::new(),
            workspace_picker_items: Vec::new(),
            workspace_picker_scroll: ScrollHandle::new(),
            sidebar_clipboard: None,
            close_tab_queue: VecDeque::new(),
            sidebar_focus,
            sidebar_scroll: gpui::UniformListScrollHandle::new(),
            sidebar_browse_scroll: None,
            sidebar_search_scroll: ScrollHandle::new(),
            busy: false,
            pending_preview_open: None,
            pending_image_imports: BTreeMap::new(),
            image_drop_marker: None,
            image_drop_generation: 0,
            folder_scan_generation: 0,
            workspace_switch_generation: 0,
            pending_workspace_switch: None,
            recent_workspaces,
            image_imports_inflight: 0,
            image_restores_inflight: 0,
            draft_io: DraftIo::new(),
            recovery_generation: 0,
            recovery_io_pending: 0,
            recovery_manifest: Vec::new(),
            recovery_startup_blocked: false,
            quit_requested: false,
            quit_recovery_blocked: false,
            recovery_write_alerted: false,
            recovery_clear_alerted: false,
            prompting: false,
            pending_alerts: VecDeque::new(),
            active_alert: None,
            alert_pump_scheduled: false,
            root_ready: false,
            focus_handle,
            quick_focus,
            native_menu_state: None,
            probe: None,
            session_restore_queue: VecDeque::new(),
            session_restore_active: None,
            external_polling_started: false,
            table_view: None,
            _table_events: None,
            table_host: None,
            table_generation: 0,
            table_pending_changes: BTreeMap::new(),
            quick: QuickState::default(),
            quick_input,
            _quick_events: quick_events,
            quick_return_focus: None,
            image_editor: None,
            image_preview: None,
            image_preview_request: 0,
            pending_rich: None,
            rich_request: 0,
            pending_fold: None,
            fold_request: 0,
            image_preview_focus,
            image_alt_input,
            image_width_input,
            _image_alt_events: image_alt_events,
            _image_width_events: image_width_events,
            writing,
            writing_io: DraftIo::new(),
            sidebar_width,
            theme_io: DraftIo::new(),
            workspace_preferences_io: DraftIo::new(),
            workspace_preferences,
            session_io: DraftIo::new(),
            startup_session: restored_session,
            session_write_alerted,
            state_dir,
            #[cfg(any(target_os = "macos", test))]
            language_scope,
            language_preference,
            #[cfg(test)]
            language_platform_writer: None,
            updater,
            preferences_visible: false,
            preferences_placement: FloatingPanel::default(),
            preferences_shortcuts_visible: false,
            preferences_focus: cx.focus_handle(),
            preferences_return_focus: None,
            preferences_focus_handles: RefCell::new(BTreeMap::new()),
            preferences_tab_order: RefCell::new(Vec::new()),
            preferences_scroll: ScrollHandle::new(),
            reader: None,
            outline_focus,
            _outline_focus_events: None,
            outline_popover: PopoverState::default(),
            outline_scroll: ScrollHandle::new(),
        };
        let outline_focus = this.outline_focus.clone();
        this._outline_focus_events =
            Some(cx.on_focus_out(&outline_focus, window, |this, _, _, cx| {
                if this.outline_popover.after_focus_leave() {
                    cx.notify();
                }
            }));
        this.start_external_polling(window, cx);
        this.schedule_update_checks(window, cx);
        this.restore_recovery_at_startup(window, cx);
        if let Some(detail) = session_alert {
            this.show_alert(
                tr!("无法恢复上次会话", "Could not restore the previous session"),
                detail,
                window,
                cx,
            );
        }
        if this.active_tab().is_none() {
            this.focus_handle.focus(window, cx);
        }
        this.update_title(window);
        this
    }

    pub fn restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut session_folder = None;
        let mut restore_files = Vec::new();
        if let Some(session) = self.startup_session.take() {
            if self.workspace_preferences.restore_startup == RestoreStartup::WorkspaceAndTabs {
                restore_files = workspace::session_restore_files(&session, |path| path.is_file());
                self.session_restore_active = session
                    .active_file
                    .filter(|active| restore_files.contains(active));
            }
            session_folder = session.workspace.filter(|folder| folder.is_dir());
        }
        if restore_files.is_empty() {
            self.session_restore_active = None;
        } else {
            self.session_restore_queue = restore_files.into();
        }
        let recovered_folder = self.recovered_workspace.take();
        if let Some(folder) = startup_workspace_folder(
            self.workspace_preferences.restore_startup,
            session_folder,
            recovered_folder,
        ) {
            self.load_folder(folder, FolderLoad::Open, window, cx);
        } else {
            self.open_next_session_tab(window, cx);
        }
        self.focus_active_editor(window, cx);
    }

    pub(crate) fn accepts_external_open(&self) -> bool {
        !self.quit_requested
    }

    /// System open requests use the same workspace switch and the same
    /// document deduplication as the in-app commands. Process at most one
    /// item at a time while session restores and file reads are in flight.
    pub(crate) fn open_external_paths(
        &mut self,
        paths: &mut VecDeque<PathBuf>,
        invalid_urls: &mut bool,
        additional_folders: &mut bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy
            || self.prompting
            || self.quit_requested
            || !self.session_restore_queue.is_empty()
        {
            return;
        }
        // Open the supported paths before presenting any input warnings.
        if let Some(path) = paths.pop_front() {
            if path.is_dir() {
                self.open_folder(path, window, cx);
            } else {
                self.open_path(path, None, window, cx);
            }
            return;
        }
        if std::mem::take(invalid_urls) {
            self.show_alert(
                tr!("无法打开链接", "Could not open the link"),
                tr!(
                    "轻墨只支持通过系统打开本机文件或文件夹。",
                    "Inkling can open local files and folders from the system."
                ),
                window,
                cx,
            );
        } else if std::mem::take(additional_folders) {
            self.show_alert(
                tr!("只能打开一个工作区", "Only one workspace can be open"),
                tr!(
                    "同时打开多个文件夹时，轻墨只会使用其中第一个文件夹作为工作区。",
                    "When opening several folders at once, Inkling uses the first folder as the workspace."
                ),
                window,
                cx,
            );
        }
    }

    fn restore_recovery_at_startup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_startup_recovery(workspace::read_recovery_for_startup(), window, cx);
    }

    fn apply_startup_recovery(
        &mut self,
        result: io::Result<workspace::RecoveryStartup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let recovery = match result {
            Ok(workspace::RecoveryStartup::Loaded(Some(recovery))) => recovery,
            Ok(workspace::RecoveryStartup::Loaded(None)) => return,
            Ok(workspace::RecoveryStartup::Preserved { path, error }) => {
                self.show_alert(
                    tr!("恢复副本已备份", "Recovery copy backed up"),
                    trf!(
                        "无法恢复上次未保存的内容：{error}\n\n原始恢复文件已备份到：\n{path}",
                        "Could not recover unsaved content: {error}\n\nThe original recovery file was backed up to:\n{path}",
                        error = error,
                        path = path.display(),
                    ),
                    window,
                    cx,
                );
                return;
            }
            Err(error) => {
                self.recovery_startup_blocked = true;
                self.show_alert(
                    tr!("无法读取恢复副本", "Could not read the recovery copy"),
                    trf!(
                        "读取恢复文件失败：{error}\n\n本次启动不会替换或清除该恢复文件。请保存新编辑的内容，检查应用数据目录权限，然后重启轻墨。",
                        "Could not read the recovery file: {error}\n\nInkling will leave the recovery file alone for this run. Save any new edits, check application data folder permissions, then restart Inkling.",
                        error = error,
                    ),
                    window,
                    cx,
                );
                return;
            }
        };

        self.recovered_workspace.clone_from(&recovery.workspace);
        self.restore_recovery_tabs(recovery, window, cx);
    }

    /// Restores every recovered document as an independent dirty tab. Passing
    /// no `Document` is deliberate: a recovered tab may keep its original path
    /// as a hint, but automatic recovery must never overwrite that file.
    fn restore_recovery_tabs(
        &mut self,
        recovery: Recovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Recovery {
            active, documents, ..
        } = recovery;
        let mut active_id = None;
        for (document_index, document) in documents.into_iter().enumerate() {
            let path_hint = document
                .path
                .filter(|path| workspace::is_supported_document(path));
            let Some(id) = self.new_tab(None, path_hint, document.text, true, window, cx) else {
                break;
            };
            if let Some(index) = self.tab_index(id) {
                self.tabs[index].dirty = true;
                self.tabs[index].force_save_as = true;
                self.tabs[index].recovered_format = document.format;
                // This exact revision is already the snapshot being restored.
                self.tabs[index].recovery_revision = Some(self.tabs[index].revision);
                self.recovery_manifest.push((id, self.tabs[index].revision));
            }
            if active == Some(document_index) {
                active_id = Some(id);
            }
        }
        if let Some(id) = active_id
            && let Some(index) = self.tab_index(id)
        {
            self.capture_active_reader_anchor(cx);
            self.active = Some(index);
            self.focus_active_editor(window, cx);
        }
        self.update_title(window);
        cx.notify();
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.active.and_then(|i| self.tabs.get(i))
    }
    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }
    /// Queue a native warning for a failed or blocked user operation.
    ///
    /// `prompting` is shared with close, trash, reload, and other confirmation
    /// dialogs. If one is active (or the root window has not rendered yet),
    /// keep at most one copy of this alert and let the next render/deferred pump
    /// present it after the current native dialog has finished.
    fn show_alert(
        &mut self,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.queue_alert(title, detail, cx);
        self.schedule_alert_pump(window, cx);
    }

    fn queue_alert(
        &mut self,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let alert = Alert {
            title: title.into(),
            detail: detail.into(),
        };
        if self.active_alert.as_ref() != Some(&alert) && !self.pending_alerts.contains(&alert) {
            self.pending_alerts.push_back(alert);
        }
        cx.notify();
    }

    fn present_alert(&mut self, alert: Alert, window: &mut Window, cx: &mut Context<Self>) {
        self.prompting = true;
        self.active_alert = Some(alert.clone());
        let prompt = window.prompt(
            PromptLevel::Warning,
            alert.title.as_ref(),
            Some(alert.detail.as_ref()),
            &[tr!("确定", "OK")],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let _ = prompt.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.prompting = false;
                    this.active_alert = None;
                    this.schedule_alert_pump(window, cx);
                })
                .ok();
            });
        })
        .detach();
    }

    fn schedule_alert_pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.root_ready
            || self.prompting
            || self.pending_alerts.is_empty()
            || self.alert_pump_scheduled
        {
            return;
        }
        self.alert_pump_scheduled = true;
        let entity = cx.entity().clone();
        window.defer(cx, move |window, cx| {
            _ = entity.update(cx, |this, cx| {
                this.alert_pump_scheduled = false;
                if !this.prompting
                    && this.root_ready
                    && let Some(alert) = this.pending_alerts.pop_front()
                {
                    this.present_alert(alert, window, cx);
                }
            });
        });
    }
    fn window_title_text(&self) -> SharedString {
        let app = app_name();
        if let Some(unsupported) = &self.unsupported {
            return format!("{} — {app}", unsupported.file_name()).into();
        }
        let Some(tab) = self.active_tab() else {
            return app.into();
        };
        let name = tab.title();
        let dirty = tab.dirty;
        let marker = if dirty { " ●" } else { "" };
        format!("{name}{marker} — {app}").into()
    }
    fn update_title(&self, window: &mut Window) {
        window.set_window_title(&self.window_title_text());
    }

    fn new_tab(
        &mut self,
        document: Option<Document>,
        path_hint: Option<PathBuf>,
        text: String,
        force_save_as: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        self.pending_preview_open = None;
        self.new_tab_with_disposition(
            document,
            path_hint,
            text,
            force_save_as,
            TabDisposition::Keep,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_tab_with_disposition(
        &mut self,
        document: Option<Document>,
        path_hint: Option<PathBuf>,
        text: String,
        force_save_as: bool,
        disposition: TabDisposition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return None;
        }
        let path_hint = path_hint.or_else(|| document.as_ref().map(|d| d.path.clone()));
        let kind = if let Some(path) = &path_hint {
            let Some(kind) = DocumentKind::from_path(path) else {
                self.show_unsupported(path.clone(), window, cx);
                return None;
            };
            kind
        } else {
            DocumentKind::default()
        };
        self.reset_unsupported();
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let editor = cx.new(|cx| Editor::new(window, cx));
        let media = crate::media::new(editor.downgrade(), cx);
        editor.update(cx, |editor, cx| {
            editor.attach_committed_markdown();
            editor.set_media_provider(media.clone(), cx);
        });
        let source_probe = self.probe.as_ref().is_some_and(|probe| {
            probe.source && path_hint.as_deref() == Some(probe.path.as_path())
        });
        let initial_mode = if kind.is_plain_text() || source_probe {
            Mode::Source
        } else {
            Mode::Rich
        };
        let typewriter = self.effective_typewriter(cx);
        let font_size = self.writing.font_size;
        let content_width = self.writing.content_width;
        editor.update(cx, |editor, cx| {
            editor.set_document_path(path_hint.clone(), window, cx);
            editor.load_for_mode(text.clone(), initial_mode, window, cx);
            editor.set_typography(font_size, content_width, cx);
            editor.set_mode(initial_mode, window, cx);
            editor.set_typewriter(typewriter, window, cx);
            editor.focus(window, cx);
        });
        let subscription =
            cx.subscribe_in(&editor, window, move |this, _, _: &Changed, window, cx| {
                this.on_editor_changed(id, window, cx)
            });
        let ui_subscription = cx.subscribe_in(
            &editor,
            window,
            move |this, _, event: &EditorEvent, window, cx| {
                this.on_editor_event(id, event.clone(), window, cx)
            },
        );
        let loaded_text = editor.read(cx).text(cx);
        let mut document = document;
        let mixed_line_endings = document
            .as_ref()
            .is_some_and(|file| file.mixed_line_endings);
        let identical = loaded_text == text;
        if !identical && let Some(document) = &mut document {
            document.can_replace = false;
        }
        let tab = Tab {
            id,
            disposition,
            editor,
            media,
            _editor_events: subscription,
            _editor_ui_events: ui_subscription,
            document,
            document_kind: kind,
            path_hint,
            dirty: false,
            revision: 0,
            semantics: TabSemantics::default(),
            force_save_as,
            external_changed: false,
            external_prompt_disk_revision: None,
            external_reload_generation: 0,
            outline: Vec::new(),
            outline_revision: None,
            outline_pending: None,
            outline_collapsed: BTreeSet::new(),
            outline_generation: 0,
            outline_debounce_pending: false,
            autosave_generation: 0,
            saving: false,
            committed_disk_revision: 0,
            recovery_revision: None,
            recovered_format: Format::default(),
            write_blocked: false,
            queued_manual_save: false,
            queued_save_as: false,
            close_after_save: false,
            bookmarks: BTreeSet::new(),
            reader_anchor: None,
            reader_pending_jump: None,
            image_deletions: image_delete::ImageDeletions::default(),
        };
        self.capture_active_reader_anchor(cx);
        if self.find.open {
            self.clear_find_marks(cx);
        }
        let previous_preview = match disposition {
            TabDisposition::Keep => None,
            TabDisposition::Preview | TabDisposition::KeepPreview => {
                self.tabs.iter().position(Tab::is_preview)
            }
        };
        self.active = Some(if let Some(index) = previous_preview {
            // This tab is clean: editing or requesting a save promotes it
            // before the next preview can replace it.
            self.tabs[index] = tab;
            index
        } else {
            self.tabs.push(tab);
            self.tabs.len() - 1
        });
        self.image_drop_generation = self.image_drop_generation.wrapping_add(1);
        self.image_preview = None;
        self.pending_rich = None;
        self.pending_fold = None;
        self.update_find_status(cx);
        self.reveal_sidebar_active();
        self.outline_popover.after_document_switch();
        self.schedule_outline_refresh(id, window, cx);
        if mixed_line_endings {
            self.warn_about_mixed_line_endings(window, cx);
        } else if !identical {
            self.show_alert(
                tr!("原文件未被覆盖", "The original file was not overwritten"),
                tr!("编辑器载入时调整了文本格式。为避免覆盖磁盘上的原文件，请使用「文件 > 另存为…」保存。", "The editor adjusted the text format while loading. To avoid overwriting the original file, use File > Save As…."),
                window,
                cx,
            );
        }
        self.update_title(window);
        cx.notify();
        Some(id)
    }

    fn warn_about_mixed_line_endings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_alert(
            tr!("原文件不会被覆盖", "The original file will be preserved"),
            tr!("文件混用了 LF 和 CRLF 换行符。可以阅读和编辑，保存时请选择另存为。副本将统一使用 LF。", "This file mixes LF and CRLF line endings. You can read and edit it, then use Save As to create a copy with LF line endings."),
            window,
            cx,
        );
    }

    fn mark_tab_changed(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let became_dirty = !self.tabs[index].dirty;
        self.tabs[index].disposition = TabDisposition::Keep;
        self.tabs[index].dirty = true;
        self.tabs[index].revision += 1;
        if became_dirty {
            self.update_title(window);
        }
        self.schedule_autosave(self.tabs[index].id, window, cx);
        self.schedule_outline_refresh(self.tabs[index].id, window, cx);
        cx.notify();
    }

    fn schedule_outline_refresh(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        self.tabs[index].outline_generation += 1;
        self.tabs[index].outline_debounce_pending = false;
        if self.tabs[index].is_plain_text() {
            self.tabs[index].outline.clear();
            return;
        }
        if self.active != Some(index) || self.tabs[index].is_composing(cx) {
            return;
        }
        self.tabs[index].outline_debounce_pending = true;
        self.refresh_quick_outline(index, cx);
        let generation = self.tabs[index].outline_generation;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(index) = this.tab_index(id) else {
                        return;
                    };
                    if this.tabs[index].outline_generation == generation {
                        this.tabs[index].outline_debounce_pending = false;
                        this.request_open_semantics(index, window, cx);
                        this.refresh_quick_outline(index, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn request_open_semantics(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active != Some(index) || self.tabs[index].is_composing(cx) {
            return;
        }
        let Some(lease) = self.tabs[index].semantic_lease(cx) else {
            self.tabs[index].outline.clear();
            self.tabs[index].outline_revision = None;
            self.tabs[index].outline_pending = None;
            return;
        };
        let key = lease.key;
        if let Some(snapshot) = lease.ready() {
            self.publish_open_semantics(key, snapshot, window, cx);
            return;
        }
        lease.start(cx.background_executor());
        if !self.tabs[index].semantics.arm_publisher(key) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let snapshot = lease.wait().await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if let Some(index) = this.tab_index(key.tab_id) {
                        this.tabs[index].semantics.finish_publisher(key);
                    }
                    this.publish_open_semantics(key, snapshot, window, cx);
                    if let Some(index) = this.tab_index(key.tab_id) {
                        this.refresh_quick_outline(index, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn publish_open_semantics(
        &mut self,
        key: RevisionKey,
        snapshot: Arc<crate::rendering::SemanticDocument>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(key.tab_id) else {
            return;
        };
        if !self.tabs[index].matches_semantic(key, cx) {
            return;
        }
        self.publish_outline(index, key, &snapshot, window, cx);
        if self.active == Some(index) && self.tabs[index].mode(cx) == Mode::Reading {
            self.install_reader(index, key, snapshot, window, cx);
            if let Some((requested, line)) = self.tabs[index].reader_pending_jump.take()
                && requested == key
                && let Some(reader) = self.find_reader(cx)
                && reader.update(cx, |reader, cx| reader.jump_to_line(line, window, cx))
            {
                // Tab activation can restore the viewport after this publish.
                self.tabs[index].reader_anchor =
                    Some(crate::reader::ReaderViewportAnchor::new(line, 0.));
            }
            self.update_find_status(cx);
        }
        cx.notify();
    }

    fn publish_outline(
        &mut self,
        index: usize,
        key: RevisionKey,
        snapshot: &crate::rendering::SemanticDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[index];
        let draft_line = tab.editor.read(cx).outline_draft_line(cx);
        if tab.outline_revision == Some((key, draft_line)) {
            return;
        }
        if draft_line.is_some_and(|line| tab.outline_pending == Some((key, line))) {
            return;
        }
        if let Some(line) = draft_line
            && let std::borrow::Cow::Owned(masked) =
                tab.editor.read(cx).outline_source(&snapshot.source, cx)
        {
            tab.outline_pending = Some((key, line));
            cx.spawn_in(window, async move |this, cx| {
                // A draft is a separate view projection and never fills the
                // lease used by Reader, navigation or output.
                let headings = cx
                    .background_spawn(async move { parse_headings(&masked) })
                    .await;
                _ = cx.update(|_, cx| {
                    this.update(cx, |this, cx| {
                        let Some(index) = this.tab_index(key.tab_id) else {
                            return;
                        };
                        let tab = &mut this.tabs[index];
                        if tab.outline_pending != Some((key, line)) {
                            return;
                        }
                        tab.outline_pending = None;
                        if !tab.matches_semantic(key, cx)
                            || tab.editor.read(cx).outline_draft_line(cx) != Some(line)
                        {
                            return;
                        }
                        tab.outline = headings;
                        tab.outline_revision = Some((key, Some(line)));
                        this.refresh_quick_outline(index, cx);
                        cx.notify();
                    })
                    .ok();
                });
            })
            .detach();
            return;
        }
        tab.outline_pending = None;
        tab.outline = outline_rows(snapshot.headings.iter().take(300).cloned().collect());
        tab.outline_revision = Some((key, draft_line));
        self.refresh_quick_outline(index, cx);
    }

    fn refresh_quick_outline(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.active == Some(index)
            && self.quick.visible
            && self.quick.mode == QuickMode::Files
            && self
                .quick_input
                .read(cx)
                .content
                .trim_start()
                .starts_with('#')
        {
            self.refresh_quick_rows(cx);
        }
    }

    fn schedule_autosave(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if !self.tabs[index].dirty {
            return;
        }
        self.tabs[index].autosave_generation += 1;
        let generation = self.tabs[index].autosave_generation;
        self.schedule_recovery_snapshot(window, cx);
        if self.tabs[index].saving {
            // The active write completes with the newer document stamp and
            // schedules another write if the text is still dirty.
            return;
        }
        let delay = AUTOSAVE_DELAY_MS;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay))
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(index) = this.tab_index(id) else {
                        return;
                    };
                    if this.tabs[index].autosave_generation != generation
                        || !this.tabs[index].can_auto_save_file()
                    {
                        return;
                    }
                    this.start_auto_file_save(id, window, cx);
                })
                .ok();
            });
        })
        .detach();
    }

    fn anticipate_table_changed(&mut self, id: u64) {
        *self.table_pending_changes.entry(id).or_default() += 1;
    }

    fn consume_table_changed(&mut self, id: u64) -> bool {
        let Some(pending) = self.table_pending_changes.get_mut(&id) else {
            return false;
        };
        if *pending == 0 {
            return false;
        }
        *pending -= 1;
        if *pending == 0 {
            self.table_pending_changes.remove(&id);
        }
        true
    }

    fn on_editor_event(
        &mut self,
        id: u64,
        event: EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let EditorEvent::ImageMediaReady { source, .. } = &event {
            if let Some(preview) = self.current_image_preview(cx)
                && preview.lease.key.tab_id == id
                && preview.media.is_none()
                && (preview.current().source == source.as_ref() || preview.retry_when_available)
            {
                self.poll_gallery_bitmap(preview.retry_when_available, cx);
            }
            return;
        }
        if let EditorEvent::ImageActivated {
            source_revision,
            document_path,
            source,
            source_range,
            media,
        } = event
        {
            if self.active_tab().is_some_and(|tab| {
                tab.id == id
                    && tab.path() == document_path.as_deref()
                    && tab.editor.read(cx).source_revision() == source_revision
                    && !tab.is_composing(cx)
            }) && let Some(media) = media
            {
                self.open_image_preview(source.as_ref(), source_range, media, window, cx);
            }
            return;
        }
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if self.active != Some(index) {
            self.activate_tab(index, window, cx);
            if self.active != Some(index) {
                return;
            }
        }
        match event {
            EditorEvent::LinkActivated {
                target,
                kind,
                local,
                ..
            } => {
                if !local {
                    self.open_external_target(target.as_ref(), window, cx);
                    return;
                }
                match kind {
                    LinkKind::Image => {}
                    LinkKind::Link | LinkKind::WikiLink => {
                        self.navigate_to_destination(target.as_ref(), window, cx)
                    }
                }
            }
            EditorEvent::ImageActivated { .. } | EditorEvent::ImageMediaReady { .. } => {}
            EditorEvent::ImageDeleted(source) => self.queue_image_deletion(index, &source, cx),
            EditorEvent::PasteImages(sources) => {
                self.import_pasted_images(sources, window, cx);
            }
            EditorEvent::InsertLink => self.insert_link(window, cx),
            EditorEvent::RequestInsertImage => self.pick_insert_image(window, cx),
            EditorEvent::RequestPasteImage => self.paste_image(window, cx),
            EditorEvent::RequestEditImage => self.edit_image_at_cursor(window, cx),
            EditorEvent::OpenTableCellEditor => self.open_table_editor(window, cx),
            EditorEvent::ApplyTableOperation { operation, offset } => {
                self.apply_table_at(operation, Some(offset), window, cx);
            }
        }
    }

    fn on_editor_changed(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_fold.as_ref().is_some_and(|pending| {
            let issued = &pending.identity;
            issued.key.tab_id == id
                && self.tab_index(id).is_none_or(|index| {
                    let editor = self.tabs[index].editor.read(cx);
                    editor.source_revision() != issued.editor_revision || editor.is_composing(cx)
                })
        }) {
            self.pending_fold = None;
        }
        if self.pending_rich.as_ref().is_some_and(|request| {
            request.key.tab_id == id
                && self.tab_index(id).is_none_or(|index| {
                    let editor = self.tabs[index].editor.read(cx);
                    editor.source_revision() != request.editor_revision || editor.is_composing(cx)
                })
        }) {
            self.pending_rich = None;
        }
        // Table patches account for dirty/revision before the queued editor
        // effect arrives, so Save and tab actions observe the new source.
        if self.consume_table_changed(id) {
            return;
        }
        if self
            .image_editor
            .as_ref()
            .is_some_and(|editor| editor.tab_id == id)
        {
            self.image_editor = None;
        }
        if self
            .image_preview
            .as_ref()
            .is_some_and(|preview| preview.lease.key.tab_id == id)
        {
            self.image_preview = None;
            if self.image_preview_focus.is_focused(window) {
                self.focus_active_editor(window, cx);
            }
        }
        let Some(index) = self.tab_index(id) else {
            return;
        };
        self.mark_tab_changed(index, window, cx);
        self.restore_deleted_images(index, window, cx);
        if self.tabs[index].mode(cx) == Mode::Reading {
            // Programmatic edits (image import/properties, undo from a hidden
            // source transaction, and table commands) must replace the Reader
            // snapshot rather than waiting for a mode switch.
            self.ensure_reader(index, window, cx);
            if self.active == Some(index) {
                self.update_find_status(cx);
            }
        }
        let edited_after_discard_confirmation =
            self.pending_workspace_switch
                .as_ref()
                .is_some_and(|switch| {
                    switch.discard_changes
                        && switch.phase == Some(WorkspaceSwitchPhase::ClearingRecovery)
                });
        if edited_after_discard_confirmation {
            self.cancel_workspace_switch();
            self.start_recovery_write(window, cx);
            self.schedule_recovery_snapshot(window, cx);
        }
        self.advance_workspace_switch(window, cx);
    }

    fn schedule_recovery_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.iter().any(|tab| tab.dirty) {
            return;
        }
        self.recovery_generation += 1;
        let generation = self.recovery_generation;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(RECOVERY_DELAY_MS))
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if this.recovery_generation == generation
                        && this.tabs.iter().any(|tab| tab.dirty)
                    {
                        this.start_recovery_write(window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn recovery_snapshot(&self, cx: &App) -> Option<RecoveryWrite> {
        let mut documents = Vec::new();
        let mut revisions = Vec::new();
        let mut active = None;
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            if !tab.dirty {
                continue;
            }
            let text = tab.persistable_text(cx);
            if tab.is_composing(cx)
                && tab
                    .document
                    .as_ref()
                    .is_some_and(|document| document.matches_disk_text(&text))
            {
                // Only the uncommitted preedit differs from disk; it is not
                // recovery content and must not reappear as a dirty draft.
                continue;
            }
            if self.active == Some(tab_index) {
                active = Some(documents.len());
            }
            revisions.push((tab.id, tab.revision));
            documents.push(RecoveryDocument {
                path: tab.path().map(Path::to_path_buf),
                text,
                format: tab.save_format(),
            });
        }
        (!documents.is_empty()).then(|| RecoveryWrite {
            recovery: Recovery {
                workspace: self.folder.clone(),
                active,
                documents,
            },
            revisions,
        })
    }

    fn start_recovery_write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.recovery_startup_blocked {
            return;
        }
        let Some(snapshot) = self.recovery_snapshot(cx) else {
            return;
        };
        let io_generation = self.draft_io.begin();
        let io = self.draft_io.clone();
        self.recovery_io_pending += 1;
        let write = cx.background_spawn(async move {
            let _guard = io.lock();
            if !io.is_current(io_generation) {
                return Ok(false);
            }
            workspace::write_recovery(&snapshot.recovery).map(|()| true)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = write.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.recovery_io_pending = this.recovery_io_pending.saturating_sub(1);
                    let current = this.draft_io.is_current(io_generation);
                    if current {
                        match &result {
                            Ok(true) => {
                                this.quit_recovery_blocked = false;
                                this.recovery_write_alerted = false;
                                this.recovery_manifest.clone_from(&snapshot.revisions);
                                for (id, revision) in &snapshot.revisions {
                                    if let Some(index) = this.tab_index(*id)
                                        && this.tabs[index].revision == *revision
                                    {
                                        this.tabs[index].recovery_revision = Some(*revision);
                                    }
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                if this.quit_requested {
                                    this.quit_recovery_blocked = true;
                                } else if !this.recovery_write_alerted {
                                    this.recovery_write_alerted = true;
                                    this.show_alert(
                                        tr!("恢复副本写入失败", "Could not write the recovery copy"),
                                        trf!(
                                            "当前编辑内容仍保留在编辑器中，但暂时无法写入恢复副本：{error}\n\n请检查磁盘空间和应用数据目录权限，稍后继续编辑会自动重试。",
                                            "The current edits are still open, but the recovery copy could not be written: {error}\n\nCheck disk space and application data folder permissions; editing will retry automatically.",
                                            error = error,
                                        ),
                                        window,
                                        cx,
                                    );
                                }
                                cx.notify();
                            }
                        }
                    }
                    if this.quit_requested {
                        this.try_finish_quit(window, cx);
                    } else if !this.tabs.iter().any(|tab| tab.dirty) && current {
                        this.spawn_clear_draft(window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn start_auto_file_save(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if !self.tabs[index].can_auto_save_file() || self.tabs[index].is_composing(cx) {
            // A commit or cancel emits Changed and schedules a fresh autosave.
            return;
        }
        let Some(document) = self.tabs[index].document.clone() else {
            return;
        };
        let text = self.tabs[index].persistable_text(cx);
        let revision = self.tabs[index].revision;
        self.tabs[index].saving = true;
        self.spawn_write(id, Some(document), None, text, revision, true, window, cx);
    }

    fn spawn_clear_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.recovery_startup_blocked || self.tabs.iter().any(|tab| tab.dirty) {
            return;
        }
        let io_generation = self.draft_io.begin();
        let io = self.draft_io.clone();
        self.recovery_io_pending += 1;
        let clear = cx.background_spawn(async move {
            let _guard = io.lock();
            if !io.is_current(io_generation) {
                return Ok(());
            }
            workspace::clear_recovery()
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = clear.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.recovery_io_pending = this.recovery_io_pending.saturating_sub(1);
                    if this.draft_io.is_current(io_generation) {
                        match result {
                            Ok(()) => {
                                this.recovery_clear_alerted = false;
                                this.recovery_manifest.clear();
                            }
                            Err(error) if !this.recovery_clear_alerted => {
                                this.recovery_clear_alerted = true;
                                this.show_alert(
                                    tr!("无法清除恢复副本", "Could not clear the recovery copy"),
                                    trf!(
                                        "旧的恢复副本暂时无法删除：{error}\n\n请检查应用数据目录权限，当前文档内容不受影响。",
                                        "The old recovery copy could not be deleted: {error}\n\nCheck application data folder permissions; the current document is unaffected.",
                                        error = error,
                                    ),
                                    window,
                                    cx,
                                );
                                cx.notify();
                            }
                            Err(_) => {}
                        }
                    }
                    if this.tabs.iter().any(|tab| tab.dirty) {
                        // An edit can race a clear that was already in flight.
                        // Re-arm the debounce without waiting for another edit.
                        this.schedule_recovery_snapshot(window, cx);
                    }
                    if this.quit_requested {
                        this.try_finish_quit(window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn focus_active_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            window.focus(&self.unsupported_focus, cx);
            return;
        }
        if let Some(tab) = self.active_tab() {
            if tab.mode(cx) == Mode::Reading {
                // Keep app shortcuts reachable without sending input to the
                // now-hidden writing surface.
                self.focus_handle.focus(window, cx);
            } else {
                let editor = tab.editor.clone();
                editor.update(cx, |editor, cx| editor.focus(window, cx));
            }
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    /// Search overlays own an editable input and no independent tab stops.
    /// Keep Tab traversal inside that single control rather than reaching the
    /// occluded workspace. Arrow navigation remains handled by SearchInput.
    fn keep_focus_in_search_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.quick.visible {
            self.quick_input
                .update(cx, |input, cx| input.focus(window, cx));
            return true;
        }
        if self.palette_visible {
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
            return true;
        }
        false
    }

    fn focus_or_tab_in_active_table(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preferences_visible && self.trap_preferences_focus(backwards, window, cx) {
            return;
        }
        if self.keep_focus_in_search_overlay(window, cx) {
            return;
        }
        if self.table_view.is_none()
            && self.active_tab().is_some_and(|tab| {
                tab.editor.update(cx, |editor, cx| {
                    editor.tab_in_active_table(backwards, window, cx)
                })
            })
        {
            return;
        }
        if backwards {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
    }

    /// Clears the transient unsupported-file page without touching tabs,
    /// drafts, or the previously active note.
    fn reset_unsupported(&mut self) {
        self.unsupported = None;
    }

    fn unsupported_active(&self) -> bool {
        self.unsupported.is_some()
    }

    fn dismiss_unsupported(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported.take().is_none() {
            return;
        }
        self.reveal_sidebar_active();
        let selection = self
            .active_tab()
            .and_then(|tab| tab.path())
            .map(Path::to_path_buf);
        self.sidebar.select(selection);
        self.update_title(window);
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    /// Explicit selection via the keyboard, file creation, or search.
    fn open_tree_selection(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tree_selection_with_disposition(path, TabDisposition::Keep, window, cx);
    }

    fn open_tree_selection_with_disposition(
        &mut self,
        path: PathBuf,
        disposition: TabDisposition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match disposition {
            TabDisposition::Keep | TabDisposition::KeepPreview => {
                self.open_path(path, None, window, cx)
            }
            TabDisposition::Preview => self.preview_path(path, window, cx),
        }
    }

    fn show_unsupported(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_preview_open = None;
        if self.table_view.is_some()
            && self.finish_table_editor(window, cx) == TableFinish::Rejected
        {
            return;
        }
        if self.find.open {
            self.clear_find_marks(cx);
            self.find = FindState::default();
        }
        self.image_editor = None;
        self.image_preview = None;
        self.outline_popover.dismiss();
        let relative = self
            .folder
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.clone());
        self.unsupported = Some(UnsupportedFile {
            format: unsupported_format_label(&path),
            path,
            relative,
        });
        window.focus(&self.unsupported_focus, cx);
        self.update_title(window);
        cx.notify();
    }

    /// The explorer's current row: the unsupported page when it is showing,
    /// otherwise the active tab path.
    fn sidebar_current_path(&self) -> Option<PathBuf> {
        self.unsupported
            .as_ref()
            .map(|unsupported| unsupported.path.clone())
            .or_else(|| {
                self.active_tab()
                    .and_then(|tab| tab.path())
                    .map(Path::to_path_buf)
            })
    }
    fn activate_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        self.pending_preview_open = None;
        self.image_preview = None;
        if self.active != Some(index) {
            self.image_drop_generation = self.image_drop_generation.wrapping_add(1);
            self.pending_rich = None;
            self.pending_fold = None;
        }
        let table_finish = self.finish_table_editor(window, cx);
        if table_finish == TableFinish::Rejected {
            return;
        }
        self.reset_unsupported();
        if let Some(previous) = self.active
            && previous != index
            && let Some(tab) = self.tabs.get(previous)
            && tab.dirty
            && !tab.saving
        {
            let previous_id = tab.id;
            // Capture every dirty tab before moving focus. The delayed snapshot
            // no longer depends on the old tab remaining active.
            self.schedule_autosave(previous_id, window, cx);
        }
        if let Some(previous) = self.active
            && previous != index
            && self
                .tabs
                .get(previous)
                .is_some_and(|tab| tab.mode(cx) == Mode::Reading)
        {
            self.capture_reader_anchor(previous, cx);
        }
        if let Some(previous) = self.active.filter(|&previous| previous != index) {
            self.tabs[previous]
                .editor
                .read(cx)
                .table_scroll_state()
                .cancel_drag();
        }
        if self.find.open && self.active != Some(index) {
            self.clear_find_marks(cx);
        }
        self.active = Some(index);
        self.reveal_sidebar_active();
        self.outline_popover.after_document_switch();
        self.update_title(window);
        let editor = self.tabs[index].editor.clone();
        let typewriter = self.effective_typewriter(cx);
        editor.update(cx, |editor, cx| {
            editor.set_typewriter(typewriter, window, cx)
        });
        self.request_open_semantics(index, window, cx);
        if self.tabs[index].mode(cx) == Mode::Reading {
            self.restore_reader_anchor(index, cx);
        }
        self.update_find_status(cx);
        self.focus_active_editor(window, cx);
        self.reopen_external_conflict(window, cx);
        self.persist_session(cx);
        cx.notify();
    }
    fn cycle_tab(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let current = self.active.unwrap_or(0);
        let next = if backwards {
            (current + self.tabs.len() - 1) % self.tabs.len()
        } else {
            (current + 1) % self.tabs.len()
        };
        self.activate_tab(next, window, cx);
    }
    fn remove_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        self.pending_image_imports.remove(&id);
        self.pending_preview_open = None;
        let table_finish = self.finish_table_editor(window, cx);
        if table_finish == TableFinish::Rejected {
            return;
        }
        if self
            .pending_rich
            .as_ref()
            .is_some_and(|request| request.key.tab_id == id)
        {
            self.pending_rich = None;
        }
        if self
            .pending_fold
            .as_ref()
            .is_some_and(|pending| pending.identity.key.tab_id == id)
        {
            self.pending_fold = None;
        }
        self.reset_unsupported();
        let active_id = self.active_tab().map(|tab| tab.id);
        let removed_active = active_id == Some(id);
        if removed_active {
            self.capture_reader_anchor(index, cx);
            if self.find.open {
                self.clear_find_marks(cx);
            }
        }
        if self
            .image_preview
            .as_ref()
            .is_some_and(|preview| preview.lease.key.tab_id == id)
        {
            self.image_preview = None;
        }
        self.tabs.remove(index);
        self.recovery_generation += 1;
        if self.tabs.iter().any(|tab| tab.dirty) {
            self.schedule_recovery_snapshot(window, cx);
        } else {
            self.spawn_clear_draft(window, cx);
        }
        if self.tabs.is_empty() {
            self.active = None;
        } else {
            self.active = active_id
                .and_then(|id| self.tab_index(id))
                .or(Some(index.min(self.tabs.len() - 1)));
            if removed_active
                && let Some(index) = self.active
                && self.tabs[index].external_changed
            {
                let id = self.tabs[index].id;
                self.present_external_change(id, window, cx);
            }
        }
        if let Some(index) = self.active
            && self.tabs[index].mode(cx) == Mode::Reading
        {
            self.ensure_reader(index, window, cx);
        }
        if removed_active {
            self.update_find_status(cx);
        }
        self.reveal_sidebar_active();
        self.outline_popover.after_document_switch();
        self.update_title(window);
        self.persist_session(cx);
        self.focus_active_editor(window, cx);
        cx.notify();
        if self.close_tab_queue.front() == Some(&id) {
            self.close_tab_queue.pop_front();
            if !self.close_tab_queue.is_empty() {
                let owner = cx.entity();
                window.defer(cx, move |window, cx| {
                    owner.update(cx, |this, cx| this.advance_close_tab_queue(window, cx));
                });
            }
        }
    }

    fn advance_close_tab_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting {
            self.close_tab_queue.clear();
            return;
        }
        while let Some(&id) = self.close_tab_queue.front() {
            if self.tab_index(id).is_some() {
                self.close_tab(id, window, cx);
                return;
            }
            self.close_tab_queue.pop_front();
        }
    }

    fn cancel_close_tab_queue(&mut self, id: u64) {
        if self.close_tab_queue.front() == Some(&id) {
            self.close_tab_queue.clear();
        }
    }

    fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting {
            return;
        }
        // Closing the transient page returns to the note behind it.
        if self.unsupported_active() {
            self.dismiss_unsupported(window, cx);
            return;
        }
        if let Some(id) = self.active_tab().map(|tab| tab.id) {
            self.close_tab(id, window, cx);
        }
    }

    fn close_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting || self.finish_table_editor(window, cx) == TableFinish::Rejected {
            self.cancel_close_tab_queue(id);
            return;
        }
        let Some(tab) = self.tab_index(id).map(|index| &self.tabs[index]) else {
            return;
        };
        if !tab.dirty && !tab.saving {
            self.remove_tab(id, window, cx);
            return;
        }
        if tab.saving || tab.can_auto_save_file() {
            self.start_save(id, false, Some(id), window, cx);
            return;
        }
        let title = tab.title();
        self.prompting = true;
        let prompt = window.prompt(
            PromptLevel::Warning,
            &trf!(
                "「{title}」有未保存的更改",
                "“{title}” has unsaved changes",
                title = title
            ),
            Some(tr!(
                "保存后再关闭，或放弃这次更改。",
                "Save before closing, or discard this change."
            )),
            &[
                tr!("取消", "Cancel"),
                tr!("不保存", "Don't Save"),
                tr!("保存", "Save"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = prompt.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.prompting = false;
                    this.schedule_alert_pump(window, cx);
                    match answer {
                        Ok(1) => this.remove_tab(id, window, cx),
                        Ok(2) => this.start_save(id, false, Some(id), window, cx),
                        _ => this.cancel_close_tab_queue(id),
                    }
                })
                .ok();
            });
        })
        .detach();
    }
    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        self.quit_requested = true;
        self.quit_recovery_blocked = false;
        self.try_finish_quit(window, cx);
    }

    pub(crate) fn has_unsaved(&self) -> bool {
        self.tabs.iter().any(|tab| tab.dirty)
            || self.tabs.iter().any(|tab| tab.saving)
            || self.recovery_io_pending > 0
            || self.image_restores_inflight > 0
    }

    fn try_finish_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.quit_requested {
            return;
        }
        if self.tabs.iter().any(|tab| tab.saving)
            || self.recovery_io_pending > 0
            || self.image_restores_inflight > 0
        {
            return;
        }

        let writable = self
            .tabs
            .iter()
            .filter(|tab| tab.can_auto_save_file())
            .map(|tab| tab.id)
            .collect::<Vec<_>>();
        for id in writable {
            self.start_auto_file_save(id, window, cx);
        }
        if self.tabs.iter().any(|tab| tab.saving) {
            return;
        }

        // A saved or closed tab can still be in the previous snapshot alongside
        // a dirty tab. Refresh that snapshot before a quick quit.
        let dirty_tabs = self.tabs.iter().filter(|tab| tab.dirty);
        let needs_recovery = dirty_tabs.clone().next().is_some()
            && dirty_tabs
                .map(|tab| (tab.id, tab.revision))
                .ne(self.recovery_manifest.iter().copied());
        if needs_recovery {
            if self.quit_recovery_blocked {
                self.quit_requested = false;
                self.quit_recovery_blocked = false;
                #[cfg(target_os = "macos")]
                self.cancel_pending_update_install(cx);
                self.show_alert(
                    tr!("无法退出", "Could not quit"),
                    tr!("恢复副本写入失败，窗口保持打开。请检查磁盘空间和应用数据目录权限，或先另存为…后再退出。", "The recovery copy could not be written, so the window stayed open. Check disk space and application data folder permissions, or use Save As… before quitting."),
                    window,
                    cx,
                );
                cx.notify();
                return;
            }
            self.start_recovery_write(window, cx);
            if self.recovery_io_pending > 0 {
                return;
            }
        }

        if self.tabs.iter().all(Tab::safely_persisted) {
            self.quit_requested = false;
            #[cfg(target_os = "macos")]
            if !self.finish_pending_update_install(window, cx) {
                return;
            }
            window.remove_window();
        } else {
            self.quit_requested = false;
            #[cfg(target_os = "macos")]
            self.cancel_pending_update_install(cx);
            self.show_alert(
                tr!("无法退出", "Could not quit"),
                tr!("仍有内容未能保存到文件或恢复副本，窗口保持打开。请先保存或另存为…，再重试退出。", "Some content could not be saved to a file or the recovery copy, so the window stayed open. Save or use Save As…, then try quitting again."),
                window,
                cx,
            );
            cx.notify();
        }
    }

    fn new_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.new_tab(None, None, String::new(), false, window, cx);
    }
    fn pick_open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.pending_preview_open = None;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("打开笔记或文本文件", "Open a note or text file").into()),
        });
        self.busy = true;
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.busy = false;
                    match picked {
                        Ok(Ok(Some(paths))) => {
                            for path in paths {
                                this.open_path(path, None, window, cx);
                            }
                        }
                        Ok(Err(error)) => {
                            this.show_alert(
                                tr!("无法打开文件选择器", "Could not open the file picker"),
                                trf!(
                                    "打开文件选择器失败：{error}",
                                    "Could not open the file picker: {error}",
                                    error = error
                                ),
                                window,
                                cx,
                            );
                        }
                        Err(_) => {}
                        Ok(Ok(None)) => {}
                    }
                })
                .ok();
            });
        })
        .detach();
    }
    fn pick_open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.pending_preview_open = None;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("打开文件夹", "Open Folder").into()),
        });
        self.busy = true;
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.busy = false;
                    match picked {
                        Ok(Ok(Some(paths))) => {
                            if let Some(path) = paths.into_iter().next() {
                                this.open_folder(path, window, cx);
                            }
                        }
                        Ok(Err(error)) => {
                            this.show_alert(
                                tr!("无法选择文件夹", "Could not choose the folder"),
                                trf!(
                                    "打开文件夹选择器失败：{error}",
                                    "Could not open the folder picker: {error}",
                                    error = error
                                ),
                                window,
                                cx,
                            );
                        }
                        Err(_) => {}
                        Ok(Ok(None)) => {}
                    }
                })
                .ok();
            });
        })
        .detach();
    }
    pub fn open_folder(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting
            || self.quit_requested
            || (self.busy && self.pending_workspace_switch.is_none())
        {
            return;
        }
        let path = path.canonicalize().unwrap_or(path);
        if self.folder.as_deref() == Some(path.as_path()) {
            if self.pending_workspace_switch.is_some() {
                self.cancel_workspace_switch();
                self.focus_active_editor(window, cx);
                cx.notify();
            }
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        self.pending_preview_open = None;
        self.workspace_switch_generation = self.workspace_switch_generation.wrapping_add(1);
        let generation = self.workspace_switch_generation;
        let scan_path = path.clone();
        self.pending_workspace_switch = Some(PendingWorkspaceSwitch {
            generation,
            path: path.clone(),
            entries: Vec::new(),
            scan_complete: false,
            phase: None,
            save_queue: VecDeque::new(),
            saving_tab: None,
            recovery_cleared: false,
            discard_changes: false,
        });
        self.busy = true;
        cx.notify();
        let scan = cx.background_spawn(async move { workspace::scan_file_tree(&scan_path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = scan.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if generation != this.workspace_switch_generation
                        || this.pending_workspace_switch.as_ref().is_none_or(|switch| {
                            switch.generation != generation || switch.path != path
                        })
                    {
                        return;
                    }
                    match result {
                        Ok(entries) if path.is_dir() => {
                            if let Some(switch) = &mut this.pending_workspace_switch {
                                switch.entries = entries;
                                switch.scan_complete = true;
                            }
                            this.advance_workspace_switch(window, cx);
                        }
                        Ok(_) => {
                            this.busy = false;
                            this.pending_workspace_switch = None;
                            this.show_alert(
                                tr!("无法打开工作区", "Could not open the workspace"),
                                trf!(
                                    "目标文件夹已不存在或无法读取：{path}",
                                    "The target folder no longer exists or cannot be read: {path}",
                                    path = path.display()
                                ),
                                window,
                                cx,
                            );
                        }
                        Err(error) => {
                            this.busy = false;
                            this.pending_workspace_switch = None;
                            this.show_alert(
                                tr!("扫描文件夹失败", "Could not scan the folder"),
                                workspace_scan_error(&path, &error),
                                window,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                })
                .ok();
            });
        })
        .detach();
    }

    fn advance_workspace_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .pending_workspace_switch
            .as_ref()
            .is_some_and(|switch| switch.scan_complete)
        {
            return;
        }
        if self.tabs.iter().any(|tab| tab.is_composing(cx)) {
            self.cancel_workspace_switch();
            self.show_alert(
                tr!("暂时无法切换工作区", "Cannot switch workspaces yet"),
                tr!(
                    "请先完成输入法正在进行的输入，再切换工作区。",
                    "Finish the current input method composition before switching workspaces."
                ),
                window,
                cx,
            );
            self.focus_active_editor(window, cx);
            return;
        }
        let Some(phase) = self
            .pending_workspace_switch
            .as_ref()
            .and_then(|switch| switch.phase)
        else {
            if self.tabs.iter().any(|tab| tab.saving)
                || self.image_imports_inflight > 0
                || !self.pending_image_imports.is_empty()
            {
                return;
            }

            let auto_save = self
                .tabs
                .iter()
                .filter(|tab| tab.can_auto_save_file())
                .map(|tab| tab.id)
                .collect::<Vec<_>>();
            if !auto_save.is_empty() {
                for id in auto_save {
                    self.start_auto_file_save(id, window, cx);
                }
                return;
            }

            let dirty = self.tabs.iter().filter(|tab| tab.dirty).collect::<Vec<_>>();
            if dirty.is_empty() {
                self.commit_workspace_switch(window, cx);
                return;
            }
            let names = dirty
                .iter()
                .map(|tab| format!("• {}", tab.title()))
                .collect::<Vec<_>>()
                .join("\n");
            let prompt = window.prompt(
                PromptLevel::Warning,
                tr!("切换工作区", "Switch Workspace"),
                Some(&trf!(
                    "以下文档仍有未保存的更改：\n\n{names}",
                    "These documents still have unsaved changes:\n\n{names}",
                    names = names
                )),
                &[
                    tr!("取消", "Cancel"),
                    tr!("全部不保存", "Don't Save All"),
                    tr!("全部保存", "Save All"),
                ],
                cx,
            );
            if let Some(switch) = &mut self.pending_workspace_switch {
                switch.phase = Some(WorkspaceSwitchPhase::AwaitingDecision);
            }
            self.prompting = true;
            cx.spawn_in(window, async move |this, cx| {
                let answer = prompt.await;
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| {
                        this.prompting = false;
                        this.schedule_alert_pump(window, cx);
                        match answer {
                            Ok(1) => {
                                if let Some(switch) = &mut this.pending_workspace_switch {
                                    switch.phase = None;
                                    switch.discard_changes = true;
                                }
                                if this.image_imports_inflight == 0
                                    && this.pending_image_imports.is_empty()
                                {
                                    this.commit_workspace_switch(window, cx);
                                } else {
                                    this.cancel_workspace_switch();
                                }
                            }
                            Ok(2) => {
                                if let Some(switch) = &mut this.pending_workspace_switch {
                                    switch.phase = Some(WorkspaceSwitchPhase::SavingAll);
                                    switch.save_queue = this
                                        .tabs
                                        .iter()
                                        .filter(|tab| tab.dirty)
                                        .map(|tab| tab.id)
                                        .collect();
                                    switch.saving_tab = None;
                                }
                                this.start_next_workspace_save(window, cx);
                            }
                            _ => {
                                this.cancel_workspace_switch();
                                this.focus_active_editor(window, cx);
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                });
            })
            .detach();
            cx.notify();
            return;
        };

        match phase {
            WorkspaceSwitchPhase::AwaitingDecision => {}
            WorkspaceSwitchPhase::SavingAll => {
                if self
                    .pending_workspace_switch
                    .as_ref()
                    .is_some_and(|switch| {
                        switch.saving_tab.is_some() || !switch.save_queue.is_empty()
                    })
                {
                    self.start_next_workspace_save(window, cx);
                    return;
                }
                if self.tabs.iter().any(|tab| tab.saving)
                    || self.image_imports_inflight > 0
                    || !self.pending_image_imports.is_empty()
                {
                    return;
                }
                if self.tabs.iter().any(|tab| tab.dirty) {
                    let retries = self
                        .tabs
                        .iter()
                        .filter(|tab| tab.dirty)
                        .map(|tab| tab.id)
                        .collect::<VecDeque<_>>();
                    if let Some(switch) = &mut self.pending_workspace_switch {
                        switch.save_queue = retries;
                    }
                    self.start_next_workspace_save(window, cx);
                } else {
                    self.commit_workspace_switch(window, cx);
                }
            }
            WorkspaceSwitchPhase::ClearingRecovery => {}
        }
    }

    fn start_next_workspace_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .pending_workspace_switch
            .as_ref()
            .is_none_or(|switch| switch.saving_tab.is_some())
        {
            return;
        }
        loop {
            let id = self
                .pending_workspace_switch
                .as_mut()
                .and_then(|switch| switch.save_queue.pop_front());
            let Some(id) = id else { break };
            let Some(index) = self.tab_index(id) else {
                continue;
            };
            if !self.tabs[index].dirty {
                continue;
            }
            if let Some(switch) = &mut self.pending_workspace_switch {
                switch.saving_tab = Some(id);
            }
            self.start_save(id, false, None, window, cx);
            if self
                .tab_index(id)
                .is_some_and(|index| self.tabs[index].saving)
            {
                return;
            }
            if self
                .pending_workspace_switch
                .as_ref()
                .is_some_and(|switch| switch.saving_tab == Some(id))
            {
                self.cancel_workspace_switch();
                return;
            }
        }
        self.advance_workspace_switch(window, cx);
    }

    fn workspace_switch_save_finished(
        &mut self,
        id: u64,
        success: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .pending_workspace_switch
            .as_ref()
            .is_some_and(|switch| {
                switch.phase == Some(WorkspaceSwitchPhase::SavingAll)
                    && switch.saving_tab == Some(id)
            })
        {
            self.advance_workspace_switch(window, cx);
            return;
        }
        if !success {
            self.cancel_workspace_switch();
            return;
        }
        let dirty = self
            .tab_index(id)
            .is_some_and(|index| self.tabs[index].dirty);
        if let Some(switch) = &mut self.pending_workspace_switch {
            switch.saving_tab = None;
            if dirty && !switch.save_queue.contains(&id) {
                switch.save_queue.push_front(id);
            }
        }
        self.start_next_workspace_save(window, cx);
    }

    fn cancel_workspace_switch(&mut self) {
        self.pending_workspace_switch = None;
        self.busy = false;
        self.workspace_switch_generation = self.workspace_switch_generation.wrapping_add(1);
        self.folder_scan_generation = self.folder_scan_generation.wrapping_add(1);
    }

    fn commit_workspace_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut switch) = self.pending_workspace_switch.take() else {
            return;
        };
        if self.tabs.iter().any(|tab| tab.saving)
            || self.image_imports_inflight > 0
            || !self.pending_image_imports.is_empty()
        {
            self.pending_workspace_switch = Some(switch);
            return;
        }
        if !switch.path.is_dir() {
            self.cancel_workspace_switch();
            self.show_alert(
                tr!("无法切换工作区", "Could not switch workspaces"),
                tr!("目标文件夹在切换完成前已被移除。原工作区和文档仍保持打开。", "The target folder was removed before the switch finished. The previous workspace and documents remain open."),
                window,
                cx,
            );
            self.focus_active_editor(window, cx);
            return;
        }
        if !switch.discard_changes && self.tabs.iter().any(|tab| tab.dirty) {
            switch.phase = None;
            switch.recovery_cleared = false;
            self.pending_workspace_switch = Some(switch);
            for id in self
                .tabs
                .iter()
                .filter(|tab| tab.dirty)
                .map(|tab| tab.id)
                .collect::<Vec<_>>()
            {
                self.schedule_autosave(id, window, cx);
            }
            self.advance_workspace_switch(window, cx);
            return;
        }
        if !switch.recovery_cleared {
            switch.phase = Some(WorkspaceSwitchPhase::ClearingRecovery);
            let switch_generation = switch.generation;
            self.pending_workspace_switch = Some(switch);
            self.recovery_generation = self.recovery_generation.wrapping_add(1);
            let io_generation = self.draft_io.begin();
            let io = self.draft_io.clone();
            let protect_startup_recovery = self.recovery_startup_blocked;
            self.recovery_io_pending += 1;
            let clear = cx.background_spawn(async move {
                let _guard = io.lock();
                if !io.is_current(io_generation) {
                    return Ok(false);
                }
                if protect_startup_recovery {
                    return Ok(true);
                }
                workspace::clear_recovery().map(|()| true)
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = clear.await;
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| {
                        this.recovery_io_pending = this.recovery_io_pending.saturating_sub(1);
                        if this
                            .pending_workspace_switch
                            .as_ref()
                            .is_some_and(|switch| {
                                switch.generation == switch_generation
                                    && switch.phase
                                        == Some(WorkspaceSwitchPhase::ClearingRecovery)
                            })
                        {
                            match result {
                                Ok(true) => {
                                    if !this
                                        .pending_workspace_switch
                                        .as_ref()
                                        .is_some_and(|switch| switch.path.is_dir())
                                    {
                                        this.cancel_workspace_switch();
                                        if this.tabs.iter().any(|tab| tab.dirty) {
                                            this.start_recovery_write(window, cx);
                                            this.schedule_recovery_snapshot(window, cx);
                                        }
                                        this.show_alert(
                                            tr!("无法切换工作区", "Could not switch workspaces"),
                                            tr!("目标文件夹在切换完成前已被移除。原工作区和文档仍保持打开。", "The target folder was removed before the switch finished. The previous workspace and documents remain open."),
                                            window,
                                            cx,
                                        );
                                        cx.notify();
                                        return;
                                    }
                                    this.recovery_manifest.clear();
                                    if let Some(switch) = &mut this.pending_workspace_switch {
                                        switch.recovery_cleared = true;
                                        switch.phase = None;
                                    }
                                    this.commit_workspace_switch(window, cx);
                                }
                                Ok(false) => {
                                    if let Some(switch) = &mut this.pending_workspace_switch {
                                        switch.recovery_cleared = false;
                                        switch.phase = None;
                                    }
                                    this.advance_workspace_switch(window, cx);
                                }
                                Err(error) => {
                                    this.cancel_workspace_switch();
                                    this.show_alert(
                                        tr!("无法切换工作区", "Could not switch workspaces"),
                                        format!(
                                            "无法清除旧工作区的恢复副本：{error}\n\n原工作区和文档仍保持打开。请检查磁盘空间和文件夹权限后重试。"
                                        ),
                                        window,
                                        cx,
                                    );
                                    if this.tabs.iter().any(|tab| tab.dirty) {
                                        this.schedule_recovery_snapshot(window, cx);
                                    }
                                    for id in this
                                        .tabs
                                        .iter()
                                        .filter(|tab| tab.dirty)
                                        .map(|tab| tab.id)
                                        .collect::<Vec<_>>()
                                    {
                                        this.schedule_autosave(id, window, cx);
                                    }
                                }
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                });
            })
            .detach();
            return;
        }
        self.pending_preview_open = None;
        self.pending_image_imports.clear();
        self.image_editor = None;
        self.image_preview = None;
        self.clear_table_editor();
        self.reader = None;
        self.find = FindState::default();
        self.quick.visible = false;
        self.quick.loading = false;
        self.quick.ranking = None;
        self.quick.generation = self.quick.generation.wrapping_add(1);
        self.quick_input.update(cx, |input, cx| input.clear(cx));
        self.search_input.update(cx, |input, cx| input.clear(cx));
        self.find_input.update(cx, |input, cx| input.clear(cx));
        self.replace_input.update(cx, |input, cx| input.clear(cx));
        self.palette_visible = false;
        self.palette_selection = 0;
        self.preferences_visible = false;
        self.unsupported = None;
        self.sidebar_menu = None;
        self.sidebar_name_prompt = None;
        self.recycle_prompt = None;
        self.sidebar_clipboard = None;
        self.tabs.clear();
        self.active = None;
        self.recovered_workspace = None;
        self.close_tab_queue.clear();
        self.close_sidebar_search(window, cx);
        self.folder = Some(switch.path.clone());
        self.entries = switch.entries.into();
        self.sidebar.invalidate_rows();
        self.sidebar.set_workspace(Some(switch.path.clone()));
        self.sidebar_browse_scroll = None;
        self.sidebar.select(None);
        self.reset_sidebar_search_after_workspace_scan(window, cx);
        self.outline_popover.dismiss();
        self.recovery_generation = self.recovery_generation.wrapping_add(1);
        self.recovery_manifest.clear();
        self.persist_session(cx);
        self.busy = false;
        self.focus_handle.focus(window, cx);
        self.update_title(window);
        if let Ok(recent) = workspace::remember_recent_workspace(&switch.path) {
            self.recent_workspaces = recent;
        }
        cx.notify();
    }

    pub fn open_startup_file(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let recovered_folder = self.recovered_workspace.take();
        if let Some(folder) = startup_workspace_folder(
            self.workspace_preferences.restore_startup,
            None,
            recovered_folder,
        ) {
            self.load_folder(folder, FolderLoad::RestoreAndOpen(path), window, cx);
        } else {
            self.open_path(path, None, window, cx);
        }
    }

    fn load_folder(
        &mut self,
        path: PathBuf,
        load: FolderLoad,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // While a workspace switch is pending the destination scan owns the
        // busy flag and its completed entries. Refreshing the outgoing folder
        // would bump the load epoch, discard the destination scan, and then
        // resume with stale entries after the switch commits. Ignore it.
        if matches!(load, FolderLoad::Refresh { .. }) && self.pending_workspace_switch.is_some() {
            return;
        }
        let path = path.canonicalize().unwrap_or(path);
        self.busy = true;
        self.folder_scan_generation += 1;
        let generation = self.folder_scan_generation;
        let scan_path = path.clone();
        cx.notify();
        // The explorer lists every ordinary file. Quick open and content
        // search still restrict document content to supported formats.
        let scan = cx.background_spawn(async move { workspace::scan_file_tree(&scan_path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = scan.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if generation != this.folder_scan_generation {
                        return;
                    }
                    this.busy = false;
                    let reset_search = !matches!(load, FolderLoad::Refresh { .. });
                    match result {
                        Ok(entries) => {
                            this.sidebar.set_workspace(Some(path.clone()));
                            this.folder = Some(path.clone());
                            this.entries = entries.into();
                            this.sidebar.invalidate_rows();
                            if !matches!(load, FolderLoad::Refresh { .. })
                                && let Ok(recent) = workspace::remember_recent_workspace(&path)
                            {
                                this.recent_workspaces = recent;
                            }
                            if reset_search {
                                this.sidebar_browse_scroll = None;
                            }
                            if reset_search
                                || this.unsupported.as_ref().is_some_and(|file| {
                                    !this.entries.iter().any(|entry| entry.path == file.path)
                                })
                            {
                                this.dismiss_unsupported(window, cx);
                            }
                            this.quick.fallback_root = None;
                            this.quick.fallback_entries = Arc::default();
                            if this.quick.mode == QuickMode::Files {
                                this.refresh_quick_rows(cx);
                            }
                            if reset_search {
                                this.reset_sidebar_search_after_workspace_scan(window, cx);
                            }
                            this.reveal_sidebar_active();
                            if let FolderLoad::Refresh {
                                reveal_dir: Some(directory),
                            } = &load
                                && this.entries.iter().any(|entry| entry.path == *directory)
                            {
                                this.reveal_sidebar_path(directory, window, cx);
                            }
                            // The startup document saves the completed session
                            // when opened; avoid two overlapping session writes.
                            if !matches!(load, FolderLoad::RestoreAndOpen(_)) {
                                this.persist_session(cx);
                            }
                        }
                        Err(error) => {
                            this.show_alert(
                                tr!("扫描文件夹失败", "Could not scan the folder"),
                                workspace_scan_error(&path, &error),
                                window,
                                cx,
                            );
                        }
                    }
                    match load {
                        FolderLoad::RestoreAndOpen(path) => this.open_path(path, None, window, cx),
                        _ => this.open_next_session_tab(window, cx),
                    }
                    cx.notify();
                })
                .ok();
            });
        })
        .detach();
    }
    fn refresh_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(folder) = self.folder.clone() {
            self.load_folder(folder, FolderLoad::Refresh { reveal_dir: None }, window, cx);
        }
    }

    fn refresh_folder_revealing(
        &mut self,
        directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(folder) = self.folder.clone() {
            self.load_folder(
                folder,
                FolderLoad::Refresh {
                    reveal_dir: Some(directory),
                },
                window,
                cx,
            );
        }
    }

    fn open_tab_index_for_path(&self, path: &Path) -> Option<usize> {
        self.tabs.iter().position(|tab| {
            !tab.force_save_as
                && tab
                    .document
                    .as_ref()
                    .is_some_and(|document| document.path == path)
        })
    }

    fn preview_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let path = match editor_document_path(path) {
            Ok(path) => path,
            Err(path) => return self.show_unsupported(path, window, cx),
        };
        if let Some(request) = self.pending_preview_open.as_mut()
            && request.disposition == TabDisposition::KeepPreview
        {
            // The user already retained this in-flight preview by double
            // clicking. Remember the latest browse target without losing it.
            request.next_preview = (request.path != path).then_some(path);
            return;
        }
        if let Some(index) = self.open_tab_index_for_path(&path) {
            self.activate_tab(index, window, cx);
            return;
        }
        if self.busy || self.prompting || self.quit_requested {
            return;
        }
        if self
            .pending_preview_open
            .as_ref()
            .is_some_and(|request| request.path == path)
        {
            return;
        }
        // Replacing the task cancels its result. File-tree browsing is not
        // serialized behind an earlier read, even for a large document.
        let open_path = path.clone();
        let read = cx.background_spawn(async move { Document::open(&open_path) });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(request) = this.pending_preview_open.take() else {
                        return;
                    };
                    this.finish_file_open(
                        request.path,
                        result,
                        request.disposition,
                        None,
                        window,
                        cx,
                    );
                    if let Some(path) = request.next_preview {
                        this.preview_path(path, window, cx);
                    }
                    this.open_next_session_tab(window, cx);
                })
                .ok();
            });
        });
        self.pending_preview_open = Some(PendingPreviewOpen {
            path,
            disposition: TabDisposition::Preview,
            next_preview: None,
            _task: task,
        });
    }

    pub fn open_path(
        &mut self,
        path: PathBuf,
        jump_line: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = match editor_document_path(path) {
            Ok(path) => path,
            Err(path) => return self.show_unsupported(path, window, cx),
        };
        self.open_document_path(canonical, jump_line, window, cx);
    }

    fn open_document_path(
        &mut self,
        canonical: PathBuf,
        jump_line: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.open_tab_index_for_path(&canonical) {
            self.tabs[index].disposition = TabDisposition::Keep;
            self.activate_tab(index, window, cx);
            if let Some(line) = jump_line {
                self.jump_active_to_line(line, window, cx);
            }
            self.open_next_session_tab(window, cx);
            return;
        }
        if jump_line.is_none()
            && let Some(request) = self.pending_preview_open.as_mut()
            && request.path == canonical
        {
            // A second click can arrive before the first read completes.
            request.disposition = TabDisposition::KeepPreview;
            request.next_preview = None;
            return;
        }
        self.pending_preview_open = None;
        if self.busy {
            self.show_alert(
                tr!("暂时无法打开文件", "Cannot open a file yet"),
                tr!(
                    "上一个文件操作尚未完成，请稍后重试。",
                    "The previous file operation is still running. Try again in a moment."
                ),
                window,
                cx,
            );
            return;
        }
        self.busy = true;
        let open_path = canonical.clone();
        cx.notify();
        let read = cx.background_spawn(async move { Document::open(&open_path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.busy = false;
                    this.finish_file_open(
                        canonical,
                        result,
                        TabDisposition::Keep,
                        jump_line,
                        window,
                        cx,
                    );
                    this.open_next_session_tab(window, cx);
                    cx.notify();
                })
                .ok();
            });
        })
        .detach();
    }

    fn finish_file_open(
        &mut self,
        path: PathBuf,
        result: io::Result<(Document, String)>,
        disposition: TabDisposition,
        jump_line: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((document, text)) => {
                let Some(id) = self.new_tab_with_disposition(
                    Some(document),
                    Some(path),
                    text,
                    false,
                    disposition,
                    window,
                    cx,
                ) else {
                    return;
                };
                if let Some(line) = jump_line
                    && let Some(index) = self.tab_index(id)
                {
                    let editor = self.tabs[index].editor.clone();
                    editor.update(cx, |editor, cx| editor.jump_to_line(line, window, cx));
                }
                if disposition != TabDisposition::Preview {
                    self.persist_session(cx);
                    self.maybe_finish_probe(id, window, cx);
                }
            }
            Err(error) => {
                let detail = if error.kind() == io::ErrorKind::InvalidData {
                    trf!(
                        "无法打开 {path}：{error}",
                        "Could not open {path}: {error}",
                        path = path.display(),
                        error = error,
                    )
                } else {
                    trf!(
                        "无法读取 {path}：{error}\n\n请确认文件存在，且你有读取权限。",
                        "Could not read {path}: {error}\n\nCheck that the file exists and that you have permission to read it.",
                        path = path.display(),
                        error = error,
                    )
                };
                self.show_alert(
                    tr!("打开文件失败", "Could not open the file"),
                    detail,
                    window,
                    cx,
                );
                if self.probe.is_some() {
                    eprintln!("打开失败：{error}");
                    std::process::exit(1);
                }
            }
        }
    }

    fn save_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some(tab) = self.active_tab() else {
            return;
        };
        let id = tab.id;
        if !tab.dirty {
            return;
        }
        self.start_save(id, false, None, window, cx);
    }
    fn save_active_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some(id) = self.active_tab().map(|tab| tab.id) else {
            return;
        };
        self.start_save(id, true, None, window, cx);
    }

    fn start_save(
        &mut self,
        id: u64,
        explicit_save_as: bool,
        after: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            self.pending_image_imports.remove(&id);
            return;
        }
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if self.tabs[index].saving {
            self.tabs[index].queued_manual_save = true;
            self.tabs[index].queued_save_as |= explicit_save_as;
            self.tabs[index].close_after_save |= after == Some(id);
            return;
        }
        let tab = &self.tabs[index];
        let format = tab.save_format();
        let save_as_needed = explicit_save_as
            || tab.force_save_as
            || tab.document.is_none()
            || tab
                .document
                .as_ref()
                .is_some_and(|doc| !doc.can_save_in_place())
            || tab.external_changed
            || tab.write_blocked;
        let source_directory = tab
            .path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.folder.clone())
            .or_else(|| env::current_dir().ok())
            .unwrap_or_default();
        let suggested_name = suggested_copy_name(tab.path());
        let retained_extension = retained_extension(tab.path());
        let direct_document = if save_as_needed {
            None
        } else {
            tab.document.clone()
        };
        self.tabs[index].disposition = TabDisposition::Keep;
        self.tabs[index].saving = true;
        self.tabs[index].autosave_generation += 1;
        self.tabs[index].queued_manual_save = false;
        self.tabs[index].queued_save_as = false;
        self.tabs[index].close_after_save |= after == Some(id);
        cx.notify();

        if let Some(document) = direct_document {
            let text = self.tabs[index].persistable_text(cx);
            let revision = self.tabs[index].revision;
            self.spawn_write(id, Some(document), None, text, revision, false, window, cx);
        } else {
            let picker = cx.prompt_for_new_path(&source_directory, Some(&suggested_name));
            cx.spawn_in(window, async move |this, cx| {
                let picked = picker.await;
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| match picked {
                        Ok(Ok(Some(mut path))) => {
                            if path.extension().is_none() {
                                path.set_extension(&retained_extension);
                            }
                            let Some(index) = this.tab_index(id) else {
                                return;
                            };
                            // The picker may stay open while the user edits. Snapshot
                            // only after it closes so the save contains current text.
                            let text = this.tabs[index].persistable_text(cx);
                            let revision = this.tabs[index].revision;
                            this.spawn_write(
                                id,
                                None,
                                Some((path, format)),
                                text,
                                revision,
                                false,
                                window,
                                cx,
                            );
                        }
                        Ok(Ok(None)) => {
                            if let Some(index) = this.tab_index(id) {
                                this.tabs[index].saving = false;
                                this.tabs[index].autosave_generation += 1;
                                this.tabs[index].close_after_save = false;
                                this.cancel_close_tab_queue(id);
                            }
                            this.pending_image_imports.remove(&id);
                            this.focus_active_editor(window, cx);
                            if this
                                .tab_index(id)
                                .is_some_and(|index| this.tabs[index].dirty)
                            {
                                this.schedule_autosave(id, window, cx);
                            }
                            this.workspace_switch_save_finished(id, false, window, cx);
                            cx.notify();
                        }
                        Ok(Err(error)) => {
                            if let Some(index) = this.tab_index(id) {
                                this.tabs[index].saving = false;
                                this.tabs[index].autosave_generation += 1;
                                this.tabs[index].close_after_save = false;
                                this.cancel_close_tab_queue(id);
                            }
                            this.pending_image_imports.remove(&id);
                            this.show_alert(
                                tr!("无法选择保存位置", "Could not choose a save location"),
                                trf!(
                                    "无法打开保存对话框：{error}\n\n当前内容仍保留在编辑器中，请重试或另存为…。",
                                    "Could not open the save dialog: {error}\n\nThe current content is still open; try again or use Save As….",
                                    error = error,
                                ),
                                window,
                                cx,
                            );
                            if this
                                .tab_index(id)
                                .is_some_and(|index| this.tabs[index].dirty)
                            {
                                this.schedule_autosave(id, window, cx);
                            }
                            this.workspace_switch_save_finished(id, false, window, cx);
                            cx.notify();
                        }
                        Err(_) => {
                            if let Some(index) = this.tab_index(id) {
                                this.tabs[index].saving = false;
                                this.tabs[index].close_after_save = false;
                                this.cancel_close_tab_queue(id);
                            }
                            this.pending_image_imports.remove(&id);
                            this.schedule_autosave(id, window, cx);
                            this.workspace_switch_save_finished(id, false, window, cx);
                            cx.notify();
                        }
                    })
                    .ok();
                });
            })
            .detach();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_write(
        &mut self,
        id: u64,
        overwrite: Option<Document>,
        save_as: Option<(PathBuf, crate::document::Format)>,
        text: String,
        revision: u64,
        automatic: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Snapshot rather than take: the durable save is the only thing that
        // may authorize cleanup, so a failed or blocked write must leave the
        // candidates queued under their owning note.
        let image_cleanup = overwrite
            .as_ref()
            .and_then(|_| self.tab_index(id))
            .and_then(|index| self.image_deletion_plan(index));
        let write = cx.background_spawn(async move {
            let result = match (overwrite, save_as) {
                (Some(document), None) => match document.save_with_durability(&text) {
                    Ok(outcome) => Ok(outcome),
                    Err(error) => {
                        // `Document::save` also fails for transient read races,
                        // read-only files and unsupported formatting. Only a
                        // fresh exact disk check turns the failed write into an
                        // external-change conflict.
                        let external = matches!(
                            document.external_change(),
                            Ok(crate::document::ExternalChange::Modified
                                | crate::document::ExternalChange::Missing)
                        );
                        Err((error, external))
                    }
                },
                (None, Some((path, format))) => {
                    Document::save_as_with_durability(&path, &text, format)
                        .map_err(|error| (error, false))
                }
                _ => unreachable!("exactly one save target"),
            };
            // Only a durable outcome may authorize recycling the snapshot
            // scanned here. An uncertain save keeps all candidates pending
            // until a later durable write proves them again.
            let image_scan = match &result {
                Ok(outcome) if outcome.is_durable() => {
                    image_cleanup.map(|cleanup| cleanup.scan(&text))
                }
                _ => None,
            };
            (result, image_scan)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, image_scan) = write.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(index) = this.tab_index(id) else {
                        return;
                    };
                    this.tabs[index].saving = false;
                    let save_succeeded = result.is_ok();
                    match result {
                        Ok(outcome) => {
                            let durable = outcome.is_durable();
                            let (document, durability_error) = outcome.into_parts();
                            let (committed_revision, dirty) =
                                successful_write_state(revision, this.tabs[index].revision);
                            let unchanged = !dirty;
                            this.tabs[index].dirty = dirty;
                            this.tabs[index].committed_disk_revision = committed_revision;
                            this.tabs[index].path_hint = Some(document.path.clone());
                            this.tabs[index].external_changed = false;
                            this.tabs[index].external_prompt_disk_revision = None;
                            this.tabs[index].write_blocked = false;
                            this.tabs[index].force_save_as = false;
                            let editor = this.tabs[index].editor.clone();
                            editor.update(cx, |editor, cx| {
                                editor.set_document_path(Some(document.path.clone()), window, cx)
                            });
                            let saved_kind = DocumentKind::from_path(&document.path)
                                .unwrap_or(this.tabs[index].document_kind);
                            if this.tabs[index].document_kind != saved_kind {
                                this.tabs[index].semantics.invalidate();
                            }
                            this.tabs[index].document_kind = saved_kind;
                            this.tabs[index].document = Some(document);
                            if durable {
                                if let Some(scan) = image_scan {
                                    // Only this durable revision can authorize
                                    // recycling the snapshot it scanned.
                                    this.finish_image_deletions(
                                        index,
                                        committed_revision,
                                        scan,
                                        window,
                                        cx,
                                    );
                                } else {
                                    // Save As and other base changes drop
                                    // cleanup ownership; the previous note's
                                    // files stay.
                                    this.retain_image_deletion_base(index);
                                }
                            } else {
                                // The rename committed the new bytes, but the
                                // directory entry is not confirmed durable.
                                // Keep every candidate queued under the new
                                // owner and revoke proof so retries cannot
                                // recycle based on this uncertain snapshot.
                                this.retain_image_deletion_base(index);
                                if let Some(note) = this.tabs[index].path().map(Path::to_owned) {
                                    this.tabs[index]
                                        .image_deletions
                                        .invalidate_durable(&note);
                                }
                                if let Some(error) = durability_error {
                                    let (title, detail) = (
                                        trf!(
                                            "「{title}」已保存，但无法确认写入磁盘",
                                            "“{title}” saved, but durability couldn't be confirmed",
                                            title = this.tabs[index].title(),
                                        ),
                                        trf!(
                                            "文档内容已经写入磁盘，但无法确认目录项已安全写入。若重启后文件仍是旧版本，请重新保存：{error}",
                                            "The document content is already on disk, but Inkling couldn't confirm that the directory entry was saved safely. If a restart shows the old version, save again: {error}",
                                            error = error,
                                        ),
                                    );
                                    this.show_alert(title, detail, window, cx);
                                }
                            }
                            this.request_open_semantics(index, window, cx);
                            this.resume_pending_image_import(id, window, cx);
                            if unchanged {
                                this.persist_session(cx);
                                if !this.tabs.iter().any(|tab| tab.dirty) {
                                    this.spawn_clear_draft(window, cx);
                                } else {
                                    // Remove the just-saved tab from the next
                                    // atomic snapshot while other drafts remain.
                                    this.schedule_recovery_snapshot(window, cx);
                                }
                                if this.tabs[index].close_after_save {
                                    this.remove_tab(id, window, cx);
                                    return;
                                }
                            } else {
                                this.schedule_autosave(id, window, cx);
                            }
                            let continue_save_as = this.tabs[index].queued_save_as;
                            let continue_manual = this.tabs[index].queued_manual_save;
                            this.tabs[index].queued_save_as = false;
                            this.tabs[index].queued_manual_save = false;
                            if continue_save_as {
                                this.start_save(id, true, None, window, cx);
                            } else if this.tabs[index].dirty && (continue_manual || !automatic) {
                                this.start_save(id, false, None, window, cx);
                            }
                            this.update_title(window);
                        }
                        Err((error, external)) => {
                            this.pending_image_imports.remove(&id);
                            if external {
                                this.tabs[index].external_changed = true;
                                this.tabs[index].external_prompt_disk_revision = None;
                            }
                            this.tabs[index].write_blocked = true;
                            this.tabs[index].close_after_save = false;
                                this.cancel_close_tab_queue(id);
                            let retry_requested = this.tabs[index].queued_manual_save;
                            let save_copy_requested = this.tabs[index].queued_save_as;
                            this.tabs[index].queued_save_as = false;
                            this.tabs[index].queued_manual_save = false;
                            if retry_requested && !this.quit_requested {
                                this.start_save(id, save_copy_requested, None, window, cx);
                            } else if external {
                                // A conflict already has its own resolution UI.
                                // Inactive tabs present it when they next become
                                // active instead of replacing the current note.
                                if this.active == Some(index) {
                                    this.present_external_change(id, window, cx);
                                }
                            } else if !automatic || !this.quit_requested {
                                let (title, detail) = if automatic {
                                    (
                                        tr!("自动保存失败", "Autosave failed"),
                                        trf!(
                                            "无法自动保存「{title}」：{error}\n\n修改内容仍保留在编辑器中。请检查文件权限和磁盘空间，或另存为…。",
                                            "Could not autosave “{title}”: {error}\n\nYour edits are still open. Check file permissions and disk space, or use Save As….",
                                            title = this.tabs[index].title(),
                                            error = error,
                                        ),
                                    )
                                } else {
                                    (
                                        tr!("保存失败", "Could not save"),
                                        trf!(
                                            "无法保存「{title}」：{error}\n\n请检查文件权限、磁盘空间或保存位置，也可以另存为…。",
                                            "Could not save “{title}”: {error}\n\nCheck file permissions, disk space, or the save location; you can also use Save As….",
                                            title = this.tabs[index].title(),
                                            error = error,
                                        ),
                                    )
                                };
                                this.show_alert(title, detail, window, cx);
                            }
                            if this.tabs[index].dirty {
                                // Recovery remains armed while the file save is
                                // blocked. The user can explicitly retry or use
                                // the conflict resolution UI.
                                this.schedule_autosave(id, window, cx);
                            }
                        }
                    }
                    this.workspace_switch_save_finished(id, save_succeeded, window, cx);
                    this.update_title(window);
                    if this.quit_requested {
                        this.try_finish_quit(window, cx);
                    }
                    cx.notify();
                })
                .ok();
            });
        })
        .detach();
    }

    fn ensure_reader(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.request_open_semantics(index, window, cx);
    }

    fn install_reader(
        &mut self,
        index: usize,
        revision: RevisionKey,
        snapshot: Arc<crate::rendering::SemanticDocument>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &self.tabs[index];
        let tab_id = tab.id;
        let path = tab.path().map(Path::to_path_buf);
        let editor = tab.editor.clone();
        let cached_folded_heads = editor.read(cx).folded_heading_lines();
        let table_scroll = editor.read(cx).table_scroll_state();
        let cached_source_is_current = self.reader.as_ref().is_some_and(|host| {
            host.tab_id == tab_id
                && host.entity.read(cx).document_path() == path.as_deref()
                && host.revision == revision
        });
        if cached_source_is_current && let Some(host) = &mut self.reader {
            if host.folded_heads == cached_folded_heads {
                return;
            }
            let entity = host.entity.clone();
            entity.update(cx, |reader, cx| {
                reader.set_folds(cached_folded_heads.clone(), cx);
            });
            host.folded_heads = cached_folded_heads;
            return;
        }

        let folded_heads = cached_folded_heads;
        let font_size = self.writing.font_size;
        let content_width = self.writing.content_width;
        if let Some(host) = &mut self.reader {
            // One Reader entity serves every tab. Reusing it avoids rebuilding
            // subscriptions. On the same tab, unchanged rows also keep their
            // measured heights and rendered media.
            let entity = host.entity.clone();
            let same_document = host.tab_id == tab_id;
            entity.update(cx, |reader, cx| {
                reader.load_semantic(snapshot, path, folded_heads.clone(), same_document, cx);
                reader.set_table_scroll_state(table_scroll);
                reader.set_typography(font_size, content_width, cx);
            });
            host.tab_id = tab_id;
            host.revision = revision;
            host.folded_heads = folded_heads;
            if !same_document {
                self.restore_reader_anchor(index, cx);
            }
            return;
        }

        let entity = cx.new(|cx| {
            let mut reader = crate::reader::Reader::from_semantic(
                snapshot,
                path,
                folded_heads.clone(),
                window,
                cx,
            );
            reader.set_table_scroll_state(table_scroll);
            reader.set_typography(font_size, content_width, cx);
            reader
        });
        let events = cx.subscribe_in(
            &entity,
            window,
            move |this, reader, event: &crate::reader::ReaderEvent, window, cx| {
                if !this.reader_event_is_current(reader, cx)
                    || reader.read(cx).display_revision() != event.display_revision()
                {
                    return;
                }
                match event {
                    crate::reader::ReaderEvent::Activated {
                        source,
                        kind,
                        image_range,
                        image_media,
                        ..
                    } => match kind {
                        crate::reader::ReaderTargetKind::Anchor
                        | crate::reader::ReaderTargetKind::Footnote => {
                            let resolved = this.reveal_reader_target(
                                reader,
                                source.as_ref(),
                                *kind,
                                window,
                                cx,
                            );
                            if !resolved && *kind == crate::reader::ReaderTargetKind::Anchor {
                                this.navigate_to_destination(source.as_ref(), window, cx);
                            }
                        }
                        crate::reader::ReaderTargetKind::LocalFile => {
                            this.navigate_to_destination(source.as_ref(), window, cx);
                        }
                        crate::reader::ReaderTargetKind::ExternalUrl => {
                            this.open_external_target(source.as_ref(), window, cx);
                        }
                        crate::reader::ReaderTargetKind::Image => {
                            if let Some(media) = image_media.clone() {
                                this.open_image_preview(
                                    source.as_ref(),
                                    image_range.clone(),
                                    media,
                                    window,
                                    cx,
                                );
                            }
                        }
                    },
                    crate::reader::ReaderEvent::ToggleTask {
                        source_line,
                        offset,
                        checked,
                        line,
                        ..
                    } => {
                        this.toggle_reader_task(
                            reader,
                            *source_line,
                            *offset,
                            *checked,
                            line.as_ref(),
                            window,
                            cx,
                        );
                    }
                    crate::reader::ReaderEvent::ToggleHeading {
                        display_revision,
                        source_line,
                        folded,
                    } => {
                        this.request_explicit_fold(
                            FoldTarget::Painted {
                                line: *source_line,
                                was_folded: *folded,
                                display: *display_revision,
                            },
                            window,
                            cx,
                        );
                    }
                }
            },
        );
        self.reader = Some(ReaderHost {
            tab_id,
            revision,
            folded_heads,
            entity,
            _events: events,
        });
        self.restore_reader_anchor(index, cx);
    }

    /// Reveal a same-document Reader target. If its semantic row is inside a
    /// folded section, move the source caret there first so the shared editor
    /// fold map expands, then rebuild and jump the Reader to the now visible row.
    fn reveal_reader_target(
        &mut self,
        reader: &Entity<crate::reader::Reader>,
        source: &str,
        kind: crate::reader::ReaderTargetKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(
            kind,
            crate::reader::ReaderTargetKind::Anchor | crate::reader::ReaderTargetKind::Footnote
        ) {
            return false;
        }
        let jumped = reader.update(cx, |reader, cx| reader.jump_to_anchor(source, cx));
        if jumped {
            if let Some(line) = reader.read(cx).anchor_line(source) {
                self.jump_active_to_line(line + 1, window, cx);
            }
            return true;
        }
        let Some(line) = reader.read(cx).anchor_line(source) else {
            return false;
        };
        self.jump_active_to_line(line + 1, window, cx);
        reader.update(cx, |reader, cx| reader.jump_to_anchor(source, cx))
    }

    fn reader_event_is_current(&self, reader: &Entity<crate::reader::Reader>, cx: &App) -> bool {
        let Some(host) = &self.reader else {
            return false;
        };
        if host.entity.entity_id() != reader.entity_id() {
            return false;
        }
        let Some(index) = self.active else {
            return false;
        };
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        tab.id == host.tab_id
            && tab.mode(cx) == Mode::Reading
            && tab.matches_semantic(host.revision, cx)
    }

    /// Apply a Reading checkbox click through the shared exact-source undo
    /// stack. The event carries both its old byte offset and the complete line
    /// it was rendered from; a changed line or tab is rejected as stale.
    fn toggle_reader_task(
        &mut self,
        reader: &Entity<crate::reader::Reader>,
        _source_line: usize,
        offset: usize,
        checked: bool,
        expected_line: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.reader_event_is_current(reader, cx) {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let text = self.tabs[index].text(cx);
        let Some((range, replacement)) = validated_task_edit(&text, offset, checked, expected_line)
        else {
            return;
        };
        let editor = self.tabs[index].editor.clone();
        editor.update(cx, |editor, cx| {
            editor.replace_bytes_preserving_selection(range, replacement, window, cx)
        });
        cx.notify();
    }

    fn open_external_target(&mut self, target: &str, window: &mut Window, cx: &mut Context<Self>) {
        match normalized_external_url(target) {
            Ok(url) => cx.open_url(&url),
            Err(error) => self.show_alert(
                tr!("无法打开外部链接", "Could not open the external link"),
                format!("{error}"),
                window,
                cx,
            ),
        }
    }

    fn jump_active_to_line(&mut self, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.table_view.is_some()
            && self.finish_table_editor(window, cx) == TableFinish::Rejected
        {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let editor = self.tabs[index].editor.clone();
        // The editor tracks the source caret and opens any containing fold.
        // The Reader target belongs to the exact committed revision.
        editor.update(cx, |editor, cx| editor.jump_to_line(line, window, cx));
        if self.tabs[index].mode(cx) == Mode::Reading
            && let Some(lease) = self.tabs[index].semantic_lease(cx)
        {
            self.tabs[index].reader_pending_jump = Some((lease.key, line.saturating_sub(1)));
            self.ensure_reader(index, window, cx);
        }
    }

    fn capture_active_reader_anchor(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.active {
            self.capture_reader_anchor(index, cx);
        }
    }

    fn capture_reader_anchor(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<crate::reader::ReaderViewportAnchor> {
        let tab = self.tabs.get(index)?;
        let tab_id = tab.id;
        if tab.mode(cx) != Mode::Reading {
            return None;
        }
        let host = self
            .reader
            .as_ref()
            .filter(|host| host.tab_id == tab_id && tab.matches_semantic(host.revision, cx))?;
        let entity = host.entity.clone();
        let anchor = entity.update(cx, |reader, _| reader.viewport_anchor());
        if anchor.is_some() {
            self.tabs[index].reader_anchor = anchor;
        }
        anchor
    }

    fn restore_reader_anchor(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let tab_id = tab.id;
        let anchor = tab.reader_anchor;
        let Some(anchor) = anchor else {
            return;
        };
        let Some(host) = self
            .reader
            .as_ref()
            .filter(|host| host.tab_id == tab_id && tab.matches_semantic(host.revision, cx))
        else {
            return;
        };
        let entity = host.entity.clone();
        entity.update(cx, |reader, cx| {
            reader.scroll_to_anchor(anchor, cx);
        });
    }

    fn set_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_rich = None;
        self.pending_fold = None;
        if self.unsupported_active() {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let Some(editor) = self.tabs.get(index).map(|tab| tab.editor.clone()) else {
            return;
        };
        let table_finish = self.finish_table_editor(window, cx);
        if table_finish == TableFinish::Rejected {
            return;
        }
        if mode == Mode::Rich && editor.read(cx).needs_index_for_rich_entry(cx) {
            let Some(lease) = self.tabs[index].semantic_lease(cx) else {
                return;
            };
            match editor.update(cx, |editor, cx| {
                editor.prepare_committed_rich(lease.root(), cx)
            }) {
                RichPreparation::Ready => {}
                RichPreparation::Pending => {
                    self.rich_request = self.rich_request.wrapping_add(1);
                    let request = self.rich_request;
                    self.pending_rich = Some(NativeIntentIdentity {
                        request,
                        key: lease.key,
                        editor_revision: editor.read(cx).source_revision(),
                        path: self.tabs[index].path().map(Path::to_path_buf),
                        from: editor.read(cx).mode(),
                        selection: editor.read(cx).mode_entry_selection(),
                        focus: window.focused(cx),
                    });
                    lease.start(cx.background_executor());
                    cx.spawn_in(window, async move |this, cx| {
                        lease.wait_for_rich_index().await;
                        _ = cx.update(|window, cx| {
                            this.update(cx, |this, cx| {
                                this.finish_pending_rich(request, &lease, window, cx);
                            })
                            .ok();
                        });
                    })
                    .detach();
                    return;
                }
                RichPreparation::Unavailable => {
                    self.report_rich_unavailable(window, cx);
                    return;
                }
            }
        }
        self.apply_mode(index, mode, window, cx);
    }

    fn finish_pending_rich(
        &mut self,
        request: u64,
        lease: &SemanticLease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .pending_rich
            .as_ref()
            .is_some_and(|pending| pending.request == request && pending.key == lease.key)
        {
            return;
        }
        let pending = self.pending_rich.take().expect("matched Rich request");
        if self.unsupported_active()
            || self.table_view.is_some()
            || window.focused(cx) != pending.focus
        {
            return;
        }
        let Some(index) = self.active.filter(|&index| {
            let tab = &self.tabs[index];
            let editor = tab.editor.read(cx);
            tab.id == pending.key.tab_id
                && tab.path() == pending.path.as_deref()
                && editor.source_revision() == pending.editor_revision
                && editor.mode() == pending.from
                && !editor.is_composing(cx)
                && editor.mode_entry_selection() == pending.selection
        }) else {
            return;
        };
        let probe = self.tabs[index].semantic_probe(cx);
        if !self.tabs[index]
            .semantics
            .acknowledge_editor_revision(pending.key, probe)
        {
            return;
        }
        let editor = self.tabs[index].editor.clone();
        match editor.update(cx, |editor, cx| {
            editor.prepare_committed_rich(lease.root(), cx)
        }) {
            RichPreparation::Ready => self.apply_mode(index, Mode::Rich, window, cx),
            RichPreparation::Unavailable | RichPreparation::Pending => {
                // The lease has reached its Native terminal state. Do not
                // reparse to disguise a missing projection or keep waiting.
                self.report_rich_unavailable(window, cx);
            }
        }
    }

    fn report_rich_unavailable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_alert(
            tr!("无法切换到实时预览", "Could not switch to Live Preview"),
            tr!(
                "实时预览暂时不可用，仍保留当前视图。",
                "Live Preview is unavailable right now. The current view stays open."
            ),
            window,
            cx,
        );
    }

    fn apply_mode(
        &mut self,
        index: usize,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.tabs[index].editor.clone();
        let previous = editor.read(cx).mode();
        if self.find.open && previous != mode {
            self.clear_find_marks(cx);
        }
        let reader_anchor = (previous == Mode::Reading)
            .then(|| {
                self.capture_reader_anchor(index, cx)
                    .or(self.tabs[index].reader_anchor)
            })
            .flatten();
        let editor_anchor = (previous != Mode::Reading && mode == Mode::Reading)
            .then(|| editor.update(cx, |editor, cx| editor.viewport_anchor(cx)))
            .map(to_reader_anchor);
        set_editor_mode_preserving_selection(&editor, mode, window, cx);
        let actual = editor.read(cx).mode();
        if actual == Mode::Reading {
            self.find.replace_open = false;
            self.ensure_reader(index, window, cx);
            if let Some(anchor) = editor_anchor {
                // The Source/Rich surface was authoritative for this switch.
                self.tabs[index].reader_anchor = Some(anchor);
            }
            if editor_anchor.is_some() || previous != Mode::Reading {
                self.restore_reader_anchor(index, cx);
            }
            self.focus_active_editor(window, cx);
        } else if previous == Mode::Reading {
            self.tabs[index].reader_pending_jump = None;
            if let Some(anchor) = reader_anchor {
                editor.update(cx, |editor, cx| {
                    editor.restore_viewport_anchor(to_editor_anchor(anchor), cx)
                });
            }
        }
        if actual != previous {
            self.image_drop_generation = self.image_drop_generation.wrapping_add(1);
            self.update_find_status(cx);
        }
        cx.notify();
    }
    fn toggle_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let next = match tab.mode(cx) {
            Mode::Source => Mode::Rich,
            _ => Mode::Source,
        };
        self.set_mode(next, window, cx);
    }

    pub fn start_probe(
        &mut self,
        path: PathBuf,
        source: bool,
        exercise: bool,
        keep_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = match editor_document_path(path) {
            Ok(path) => path,
            Err(path) => {
                eprintln!(
                    "{}",
                    trf!(
                        "不支持的文档格式：{path}",
                        "Unsupported document format: {path}",
                        path = path.display(),
                    )
                );
                std::process::exit(1);
            }
        };
        self.probe = Some(Probe {
            path: path.clone(),
            source,
            exercise,
            keep_open,
            started: Instant::now(),
        });
        self.open_startup_file(path, window, cx);
    }
    fn maybe_finish_probe(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(probe_ref) = &self.probe else {
            return;
        };
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if self.tabs[index].path() != Some(probe_ref.path.as_path()) {
            return;
        }
        let probe = self.probe.take().unwrap();
        let editor = self.tabs[index].editor.clone();
        let text = self.tabs[index].text(cx);
        if probe.source {
            editor.update(cx, |editor, cx| editor.set_mode(Mode::Source, window, cx));
        }
        let exact = editor.read(cx).text(cx) == text;
        window.defer(cx, move |window, cx| {
            eprintln!("stage: native layout started");
            window.draw(cx).clear(cx);
            // Keep the runner's `open_ms=` line compatible and measure the
            // first completed draw before mode switching or any exercise.
            let open_ms = probe.started.elapsed().as_secs_f64() * 1000.;
            let mut modes_exact = true;
            if probe.exercise {
                let choose = if probe.source {
                    Mode::Rich
                } else {
                    Mode::Source
                };
                editor.update(cx, |editor, cx| editor.set_mode(choose, window, cx));
                window.draw(cx).clear(cx);
                modes_exact = editor.read(cx).mode() == choose && editor.read(cx).text(cx) == text;
                let back = if probe.source {
                    Mode::Source
                } else {
                    Mode::Rich
                };
                editor.update(cx, |editor, cx| editor.set_mode(back, window, cx));
                window.draw(cx).clear(cx);
                modes_exact &= editor.read(cx).mode() == back && editor.read(cx).text(cx) == text;
                editor.update(cx, |editor, cx| editor.jump_to_line(20, window, cx));
                window.draw(cx).clear(cx);
            }
            println!("open_ms={open_ms:.1} exact_roundtrip={exact} mode_roundtrip={modes_exact}");
            if !probe.keep_open {
                cx.quit();
            }
        });
    }

    fn show_sidebar_toggle(&mut self, cx: &mut Context<Self>) {
        if self.focus_mode {
            self.toggle_focus_mode(cx);
            self.sidebar_visible = true;
        } else {
            self.sidebar_visible = !self.sidebar_visible;
        }
        self.persist_session(cx);
        cx.notify();
    }
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_sidebar_search(window, cx);
    }

    fn open_next_session_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        while let Some(path) = self.session_restore_queue.pop_front() {
            if let Ok(path) = editor_document_path(path)
                && path.is_file()
            {
                self.open_document_path(path, None, window, cx);
                return;
            }
        }
        self.finish_session_restore(window, cx);
    }

    /// Restores the saved active tab once every queued document is open.
    fn finish_session_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.session_restore_active.take() else {
            return;
        };
        let Some(index) = self.open_tab_index_for_path(&path) else {
            return;
        };
        if self.active != Some(index) {
            self.activate_tab(index, window, cx);
        }
    }

    /// Orders the document paths written for the next session restore.
    /// Preview tabs and forced Save As tabs are skipped because they are not
    /// ordinary open documents. Tab order is preserved.
    fn session_persist_order(
        tabs: impl IntoIterator<Item = (Option<PathBuf>, bool, bool)>,
    ) -> Vec<PathBuf> {
        tabs.into_iter()
            .filter(|(_, force_save_as, preview)| !force_save_as && !preview)
            .filter_map(|(path, _, _)| path)
            .collect()
    }

    fn persist_session(&self, cx: &mut Context<Self>) {
        if !self.session_restore_queue.is_empty() || self.session_restore_active.is_some() {
            return;
        }
        if self.workspace_preferences.restore_startup == RestoreStartup::None {
            return;
        }
        let folder = self.folder.clone();
        let focus_mode = self.focus_mode;
        let typewriter_mode = self.typewriter_mode;
        let sidebar_visible = self.sidebar_visible;
        let sidebar_width = self.sidebar_width;
        let restore_tabs =
            self.workspace_preferences.restore_startup == RestoreStartup::WorkspaceAndTabs;
        let paths = if restore_tabs {
            Self::session_persist_order(self.tabs.iter().map(|tab| {
                (
                    tab.path().map(Path::to_path_buf),
                    tab.force_save_as,
                    tab.is_preview(),
                )
            }))
        } else {
            Vec::new()
        };
        let active = restore_tabs
            .then(|| {
                self.active_tab()
                    .filter(|tab| !tab.force_save_as && !tab.is_preview())
                    .and_then(|tab| tab.document.as_ref())
                    .map(|document| document.path.clone())
            })
            .flatten();
        let generation = self.session_io.begin();
        let io = self.session_io.clone();
        let write = cx.background_spawn(async move {
            let _guard = io.lock();
            if !io.is_current(generation) {
                return Ok(());
            }
            let mut session = workspace::read_session()?.unwrap_or_default();
            session.workspace = folder;
            session.focus_mode = focus_mode;
            session.typewriter_mode = typewriter_mode;
            session.sidebar_visible = sidebar_visible;
            session.sidebar_width = sidebar_width;
            workspace::update_session_files(&mut session, &paths, active.as_deref());
            workspace::write_session(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = write.await;
            _ = this.update(cx, |this, cx| {
                if !this.session_io.is_current(generation) {
                    return;
                }
                match result {
                    Ok(()) => this.session_write_alerted = false,
                    Err(error) if !this.session_write_alerted => {
                        this.session_write_alerted = true;
                        this.queue_alert(
                            tr!("会话未保存", "Session not saved"),
                            trf!(
                                "下次启动可能无法恢复当前工作区或标签页：{error}",
                                "The current workspace or tabs may not be restored on the next launch: {error}",
                                error = error,
                            ),
                            cx,
                        );
                    }
                    Err(_) => {}
                }
            });
        })
        .detach();
    }

    fn open_quick_open(&mut self, mode: QuickMode, window: &mut Window, cx: &mut Context<Self>) {
        if !self.quick.visible {
            self.quick_return_focus = self.quick_return_focus.take().or_else(|| {
                if self.palette_visible {
                    self.palette_return_focus
                        .take()
                        .or_else(|| window.focused(cx))
                } else {
                    window.focused(cx)
                }
            });
        }
        self.palette_visible = false;
        self.preferences_visible = false;
        self.quick.visible = true;
        self.quick.mode = mode;
        self.quick.selection = 0;
        self.quick.scroll.set_offset(point(px(0.), px(0.)));
        self.quick.loading = false;
        self.quick.ranking = None;
        self.quick.live_message = None;
        self.quick.announcement_gate = AnnouncementGate::default();
        self.quick.announcement_generation = self.quick.announcement_generation.wrapping_add(1);
        self.quick.announcement_task = None;
        let mode_message: SharedString = match mode {
            QuickMode::Files => tr!("快速打开", "Quick Open").into(),
            QuickMode::Recent => tr!("最近文件", "Recent Files").into(),
        };
        self.announce_quick(AnnouncementKind::Mode, mode_message, cx);
        self.quick.generation = self.quick.generation.wrapping_add(1);
        let generation = self.quick.generation;
        let fallback_root = (mode == QuickMode::Files && self.folder.is_none())
            .then(|| {
                self.active_tab()
                    .and_then(|tab| tab.path())
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
            })
            .flatten();
        if mode == QuickMode::Files && self.quick.fallback_root != fallback_root {
            self.quick.fallback_root = fallback_root.clone();
            self.quick.fallback_entries = Arc::default();
        } else if mode == QuickMode::Recent {
            self.quick.recent_paths.clear();
        }
        let label = match mode {
            QuickMode::Files => tr!(
                "搜索文件；在 Markdown 文档中输入 # 可查找标题",
                "Search files; in a Markdown document, type # to find headings"
            ),
            QuickMode::Recent => tr!("搜索最近打开的文件", "Search recent files"),
        };
        self.quick_input.update(cx, |input, cx| {
            input.set_labels(label, label, cx);
            let width = match mode {
                QuickMode::Files => input.content.clone(),
                _ => String::new(),
            };
            input.set_content(&width, cx);
            input.focus(window, cx);
        });
        self.request_quick_anchor_outline(window, cx);
        self.refresh_quick_rows(cx);
        if mode == QuickMode::Files && self.folder.is_none() {
            if let Some(root) = fallback_root {
                self.quick.loading = true;
                let scan = cx.background_spawn(async move { workspace::scan(&root) });
                cx.spawn_in(window, async move |this, cx| {
                    let result = scan.await;
                    _ = cx.update(|_window, cx| {
                        this.update(cx, |this, cx| {
                            if this.quick.generation != generation
                                || !this.quick.visible
                                || this.quick.mode != QuickMode::Files
                            {
                                return;
                            }
                            this.quick.loading = false;
                            this.quick.fallback_entries = result.unwrap_or_default().into();
                            this.refresh_quick_rows(cx);
                        })
                        .ok();
                    });
                })
                .detach();
            }
        } else if mode == QuickMode::Recent {
            self.quick.loading = true;
            let folder = self.folder.clone();
            let load = cx.background_spawn(async move {
                let session = workspace::read_session().ok().flatten().unwrap_or_default();
                workspace::available_recent_files(&session, folder.as_deref(), 100)
            });
            cx.spawn_in(window, async move |this, cx| {
                let paths = load.await;
                _ = cx.update(|_window, cx| {
                    this.update(cx, |this, cx| {
                        if this.quick.generation != generation || !this.quick.visible {
                            return;
                        }
                        this.quick.recent_paths = paths;
                        this.quick.loading = false;
                        this.refresh_quick_rows(cx);
                    })
                    .ok();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn close_quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.quick.visible {
            return;
        }
        self.quick.visible = false;
        self.quick.loading = false;
        self.quick.ranking = None;
        self.quick.live_message = None;
        self.quick.announcement_gate = AnnouncementGate::default();
        self.quick.announcement_generation = self.quick.announcement_generation.wrapping_add(1);
        self.quick.announcement_task = None;
        self.quick.generation = self.quick.generation.wrapping_add(1);
        self.quick_input.update(cx, |input, cx| input.clear(cx));
        if let Some(focus) = self.quick_return_focus.take() {
            focus.focus(window, cx);
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn request_quick_anchor_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick.visible
            && self.quick.mode == QuickMode::Files
            && self
                .quick_input
                .read(cx)
                .content
                .trim_start()
                .starts_with('#')
            && let Some(index) = self.active
        {
            self.request_open_semantics(index, window, cx);
        }
    }

    fn refresh_quick_rows(&mut self, cx: &mut Context<Self>) {
        if !self.quick.visible {
            return;
        }
        self.quick.ranking = None;
        self.quick.search_generation = self.quick.search_generation.wrapping_add(1);
        let query = self.quick_input.read(cx).content.trim().to_owned();
        let mut rows = Vec::new();
        self.quick.anchor_revision = None;
        self.quick.anchor_loading = false;
        if self.quick.mode == QuickMode::Files
            && let Some(anchor_query) = query.strip_prefix('#')
        {
            let anchor_revision = self
                .active_tab()
                .and_then(|tab| tab.current_outline_revision(cx));
            self.quick.anchor_revision = anchor_revision;
            self.quick.anchor_loading = self
                .active_tab()
                .is_some_and(|tab| tab.outline_is_pending(cx));
            let anchor_rows = self
                .active_tab()
                .filter(|_| anchor_revision.is_some())
                .map(|tab| {
                    tab.outline
                        .iter()
                        .filter(|heading| fuzzy_contains(anchor_query, &heading.text))
                        .take(QUICK_RESULT_LIMIT)
                        .map(|heading| QuickRow {
                            label: heading.text.clone(),
                            detail: trf!(
                                "#{id} · 第 {line} 行",
                                "#{id} · Line {line}",
                                id = heading.anchor,
                                line = heading.line,
                            ),
                            path: None,
                            line: Some(heading.line),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            rows.extend(anchor_rows);
        } else {
            match self.quick.mode {
                QuickMode::Files => {
                    let in_workspace = self.folder.is_some();
                    let entries = if in_workspace {
                        self.entries.clone()
                    } else {
                        self.quick.fallback_entries.clone()
                    };
                    if entries.len() <= 256 {
                        rows = quick_file_rows(&entries, &query, in_workspace);
                    } else {
                        let generation = self.quick.search_generation;
                        let executor = cx.background_executor().clone();
                        self.quick.ranking = Some(cx.spawn(async move |this, cx| {
                            if !query.is_empty() {
                                executor.timer(Duration::from_millis(50)).await;
                            }
                            let rows = executor
                                .spawn(
                                    async move { quick_file_rows(&entries, &query, in_workspace) },
                                )
                                .await;
                            let _ = this.update(cx, |this, cx| {
                                if this.quick.visible && this.quick.search_generation == generation
                                {
                                    this.quick.ranking = None;
                                    this.set_quick_rows(rows, cx);
                                }
                            });
                        }));
                        // Pressing Enter must not open a result from an older query.
                        self.set_quick_rows(Vec::new(), cx);
                        return;
                    }
                }
                QuickMode::Recent => {
                    rows.extend(
                        self.quick
                            .recent_paths
                            .iter()
                            .filter(|path| {
                                query.is_empty() || fuzzy_contains(&query, &display_path(path))
                            })
                            .take(QUICK_RESULT_LIMIT)
                            .map(|path| QuickRow {
                                label: path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| display_path(path)),
                                detail: path
                                    .parent()
                                    .map(display_path)
                                    .unwrap_or_else(|| tr!("最近", "Recent").into()),
                                path: Some(path.clone()),
                                line: None,
                            }),
                    );
                }
            }
        }
        self.set_quick_rows(rows, cx);
    }

    fn set_quick_rows(&mut self, rows: Vec<QuickRow>, cx: &mut Context<Self>) {
        self.quick.rows = rows;
        self.quick.selection = self
            .quick
            .selection
            .min(self.quick.rows.len().saturating_sub(1));
        if !self.quick.rows.is_empty() {
            self.quick.scroll.scroll_to_item(self.quick.selection);
        }
        let query = self.quick_input.read(cx).content.clone();
        let kind = quick_live_kind(&self.quick, &query);
        let message = quick_live_announcement(&self.quick, &query);
        self.announce_quick(kind, message, cx);
        cx.notify();
    }

    fn move_quick_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.quick.rows.is_empty() {
            self.quick.selection = 0;
        } else {
            let count = self.quick.rows.len() as isize;
            self.quick.selection =
                (self.quick.selection as isize + delta).rem_euclid(count) as usize;
            self.quick.scroll.scroll_to_item(self.quick.selection);
        }
        let query = self.quick_input.read(cx).content.clone();
        if !self.quick.rows.is_empty() {
            let message = quick_live_announcement(&self.quick, &query);
            self.announce_quick(AnnouncementKind::Location, message, cx);
        }
        cx.notify();
    }

    fn run_quick_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.quick.rows.get(self.quick.selection).cloned() else {
            return;
        };
        if row.path.is_none() && row.line.is_some() {
            let current = self
                .active_tab()
                .and_then(|tab| tab.current_outline_revision(cx));
            if current.is_none() || current != self.quick.anchor_revision {
                if let Some(index) = self.active {
                    self.request_open_semantics(index, window, cx);
                }
                self.refresh_quick_rows(cx);
                return;
            }
        }
        self.close_quick_open(window, cx);
        if let Some(path) = row.path {
            self.open_path(path, row.line, window, cx);
        } else if let Some(line) = row.line {
            self.jump_active_to_line(line, window, cx);
        }
    }

    /// Applies an already-visible writing setting and reports a durable-write
    /// failure without rolling the UI back. The change remains useful for this
    /// session, but the user must know it may be lost after restart.
    fn persist_writing_preferences_with_feedback(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefs = self.writing.clone();
        let dir = self.state_dir.clone();
        let generation = self.writing_io.begin();
        let io = self.writing_io.clone();
        cx.spawn_in(window, async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    let _guard = io.lock();
                    if !io.is_current(generation) {
                        return Ok(());
                    }
                    preferences::save(dir.as_deref(), &prefs)
                })
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if !this.writing_io.is_current(generation) {
                        return;
                    }
                    if let Err(error) = saved {
                        this.show_alert(
                            tr!("设置未保存", "Settings not saved"),
                            trf!("本次修改已生效，但无法写入配置文件，重启后可能丢失：{error}", "This change is active, but it could not be written to the settings file and may be lost after restart: {error}", error = error),
                            window,
                            cx,
                        );
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn persist_workspace_preferences_with_feedback(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefs = self.workspace_preferences;
        let generation = self.workspace_preferences_io.begin();
        let io = self.workspace_preferences_io.clone();
        let session_generation =
            (prefs.restore_startup == RestoreStartup::None).then(|| self.session_io.begin());
        let session_io = self.session_io.clone();
        cx.spawn_in(window, async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    let _guard = io.lock();
                    if !io.is_current(generation) {
                        return Ok::<(), std::io::Error>(());
                    }
                    workspace::write_preferences(&prefs)?;
                    if let Some(session_generation) = session_generation {
                        let _session_guard = session_io.lock();
                        if !session_io.is_current(session_generation) {
                            return Ok(());
                        }
                        workspace::clear_session()?;
                    }
                    Ok(())
                })
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if !this.workspace_preferences_io.is_current(generation) {
                        return;
                    }
                    if let Err(error) = saved {
                        this.show_alert(
                            tr!("启动恢复设置未保存", "Startup restoration setting not saved"),
                            trf!("本次修改已生效，但无法写入配置文件，重启后的启动方式可能不符合预期：{error}", "This change is active, but it could not be written to the settings file; startup behavior after restart may differ: {error}", error = error),
                            window,
                            cx,
                        );
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn apply_writing_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let size = self.writing.font_size;
        let width = self.writing.content_width;
        for tab in &self.tabs {
            let editor = tab.editor.clone();
            editor.update(cx, |editor, cx| editor.set_typography(size, width, cx));
        }
        if let Some(host) = &self.reader {
            let entity = host.entity.clone();
            entity.update(cx, |reader, cx| reader.set_typography(size, width, cx));
        }
        self.persist_writing_preferences_with_feedback(window, cx);
        window.refresh();
        cx.notify();
    }

    fn change_typography_size(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.writing.font_size;
        self.writing = self.writing.clone().with_size_delta(delta);
        if (self.writing.font_size - before).abs() < f32::EPSILON {
            return;
        }
        self.apply_writing_preferences(window, cx);
    }

    fn change_typography_width(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.writing.content_width;
        self.writing = self.writing.clone().with_width_delta(delta);
        if (self.writing.content_width - before).abs() < f32::EPSILON {
            return;
        }
        self.apply_writing_preferences(window, cx);
    }

    fn cycle_writing_font(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.writing.font = self.writing.font.next();
        self.apply_writing_preferences(window, cx);
    }

    fn toggle_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preferences_visible {
            self.close_preferences(window, cx);
            return;
        }
        self.preferences_return_focus = window.focused(cx);
        self.preferences_placement.reset();
        self.preferences_scroll.set_offset(Point::default());
        self.preferences_shortcuts_visible = false;
        self.preferences_visible = true;
        self.quick.visible = false;
        self.palette_visible = false;
        self.image_editor = None;
        self.image_preview = None;
        window.focus(&self.preferences_focus, cx);
        cx.notify();
    }

    /// Cycle Tab/Shift-Tab within the settings dialog. The dialog is modal, so
    /// focus must not walk into the document, sidebar, or header behind it.
    fn trap_preferences_focus(
        &self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let order = self.preferences_tab_order.borrow();
        if order.is_empty() {
            return false;
        }
        let current = window.focused(cx);
        let index = current
            .as_ref()
            .and_then(|focused| order.iter().position(|stop| &stop.handle == focused));
        let next = match index {
            Some(index) if backwards => (index + order.len() - 1) % order.len(),
            Some(index) => (index + 1) % order.len(),
            None if backwards => order.len() - 1,
            None => 0,
        };
        let stop = &order[next];
        window.focus(&stop.handle, cx);
        if !self.preferences_shortcuts_visible
            && let Some(bounds) = stop.bounds.get()
        {
            let scroll = &self.preferences_scroll;
            let viewport = scroll.bounds();
            let delta = if bounds.top() < viewport.top() {
                viewport.top() - bounds.top()
            } else if bounds.bottom() > viewport.bottom() {
                viewport.bottom() - bounds.bottom()
            } else {
                px(0.)
            };
            if delta != px(0.) {
                let offset = scroll.offset();
                scroll.set_offset(point(
                    offset.x,
                    (offset.y + delta).clamp(-scroll.max_offset().y, px(0.)),
                ));
                window.refresh();
            }
        }
        true
    }

    fn close_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.preferences_visible {
            return;
        }
        self.preferences_visible = false;
        if let Some(focus) = self.preferences_return_focus.take() {
            window.focus(&focus, cx);
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn capture_navigation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Arc<SemanticLease>, NavigationIntent)> {
        if self.unsupported_active() {
            return None;
        }
        let tab = self.tabs.get_mut(self.active?)?;
        if tab.is_composing(cx) {
            return None;
        }
        let lease = tab.semantic_lease(cx)?;
        let intent = NavigationIntent {
            key: lease.key,
            path: tab.path().map(Path::to_path_buf),
            mode: tab.mode(cx),
            selection: tab.editor.read(cx).navigation_selection(cx),
            focus: window.focused(cx),
        };
        Some((lease, intent))
    }

    fn navigation_is_current(
        &self,
        intent: &NavigationIntent,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.unsupported_active()
            || self.table_view.is_some()
            || window.focused(cx) != intent.focus
        {
            return false;
        }
        self.active_tab().is_some_and(|tab| {
            tab.id == intent.key.tab_id
                && tab.path() == intent.path.as_deref()
                && tab.mode(cx) == intent.mode
                && !tab.is_composing(cx)
                && tab.matches_semantic(intent.key, cx)
                && tab.editor.read(cx).navigation_selection(cx) == intent.selection
        })
    }

    fn follow_link_at_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() || self.active_tab().is_some_and(|tab| tab.is_plain_text()) {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some((lease, intent)) = self.capture_navigation(window, cx) else {
            return;
        };
        if let Some(snapshot) = lease.ready() {
            self.follow_semantic_link(&snapshot, intent.selection.start, window, cx);
            return;
        }
        lease.start(cx.background_executor());
        cx.spawn_in(window, async move |this, cx| {
            let snapshot = lease.wait().await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if this.navigation_is_current(&intent, window, cx) {
                        this.follow_semantic_link(&snapshot, intent.selection.start, window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn follow_semantic_link(
        &mut self,
        snapshot: &crate::rendering::SemanticDocument,
        offset: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let offset = snapshot
            .source
            .floor_char_boundary(offset.min(snapshot.source.len()));
        let Some(item) = snapshot.references.target_at(offset) else {
            return;
        };
        if item.kind == ItemKind::Image {
            if let Some(target) = navigation::image_at_source_offset(
                &snapshot.source,
                item.range.start,
                &item.destination,
            ) && target.range.start == item.range.start
            {
                self.open_image_editor(target, window, cx);
            }
            return;
        }
        if item.destination.trim_start().starts_with('#') {
            self.navigate_to_anchor(
                &item.destination,
                self.active_tab()
                    .and_then(Tab::path)
                    .map(Path::to_path_buf)
                    .as_deref(),
                snapshot,
                window,
                cx,
            );
        } else {
            self.navigate_to_destination(&item.destination, window, cx);
        }
    }

    fn navigate_to_destination(
        &mut self,
        destination: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let path = self
            .active_tab()
            .and_then(|tab| tab.path())
            .map(Path::to_path_buf);
        if destination.trim_start().starts_with('#') {
            self.navigate_to_current_anchor(destination, path, window, cx);
            return;
        }
        match navigation::resolve_link(path.as_deref(), destination, &[]) {
            Navigation::SameDocument { line, anchor: _ } => {
                self.jump_active_to_line(line, window, cx);
            }
            Navigation::LocalFile { path, line, anchor } => {
                if let Some(line) = line {
                    self.open_path(path, Some(line), window, cx);
                    return;
                }
                let Some(anchor) = anchor else {
                    self.open_path(path, None, window, cx);
                    return;
                };
                let Ok(read_path) = editor_document_path(path.clone()) else {
                    self.show_unsupported(path, window, cx);
                    return;
                };
                if let Some(index) = self.open_tab_index_for_path(&read_path) {
                    self.navigate_to_open_note_anchor(index, read_path, anchor, window, cx);
                    return;
                }
                let Some((_, intent)) = self.capture_navigation(window, cx) else {
                    return;
                };
                let read_anchor = anchor.clone();
                let path_on_disk = read_path.clone();
                let read = cx.background_spawn(async move {
                    if DocumentKind::from_path(&path_on_disk)
                        .is_some_and(DocumentKind::is_plain_text)
                    {
                        return Ok(None);
                    }
                    let (_, text) = Document::open(&path_on_disk)?;
                    let snapshot = crate::rendering::SemanticDocument::new(text);
                    Ok::<_, io::Error>(find_semantic_heading(&snapshot, &read_anchor))
                });
                cx.spawn_in(window, async move |this, cx| {
                    let result = read.await;
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            if !this.navigation_is_current(&intent, window, cx) {
                                return;
                            }
                            if let Some(index) = this.open_tab_index_for_path(&read_path) {
                                this.navigate_to_open_note_anchor(
                                    index, read_path, anchor, window, cx,
                                );
                                return;
                            }
                            match result {
                                Ok(Some(line)) => this.open_path(path, Some(line), window, cx),
                                Ok(None) => {
                                    this.show_missing_note_anchor(&path, &anchor, window, cx)
                                }
                                Err(error) => this.show_alert(
                                    tr!("无法打开本地链接", "Could not open the local link"),
                                    format!("{error}"),
                                    window,
                                    cx,
                                ),
                            }
                        })
                        .ok();
                    });
                })
                .detach();
            }
            Navigation::External(url) => self.open_external_target(&url, window, cx),
            Navigation::Unsupported(reason) => self.show_alert(
                tr!("无法打开链接", "Could not open the link"),
                reason,
                window,
                cx,
            ),
        }
    }

    fn navigate_to_open_note_anchor(
        &mut self,
        target_index: usize,
        path: PathBuf,
        anchor: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, intent)) = self.capture_navigation(window, cx) else {
            return;
        };
        let Some(lease) = self.tabs[target_index].semantic_lease(cx) else {
            self.show_missing_note_anchor(&path, &anchor, window, cx);
            return;
        };
        if let Some(snapshot) = lease.ready() {
            self.open_semantic_note_anchor(path, &anchor, &snapshot, window, cx);
            return;
        }
        let key = lease.key;
        lease.start(cx.background_executor());
        cx.spawn_in(window, async move |this, cx| {
            let snapshot = lease.wait().await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(target_index) = this.tab_index(key.tab_id) else {
                        return;
                    };
                    let target = &this.tabs[target_index];
                    if target.path() == Some(path.as_path())
                        && target.matches_semantic(key, cx)
                        && this.navigation_is_current(&intent, window, cx)
                    {
                        this.open_semantic_note_anchor(path, &anchor, &snapshot, window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn open_semantic_note_anchor(
        &mut self,
        path: PathBuf,
        anchor: &str,
        snapshot: &crate::rendering::SemanticDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(line) = find_semantic_heading(snapshot, anchor) {
            self.open_path(path, Some(line), window, cx);
        } else {
            self.show_missing_note_anchor(&path, anchor, window, cx);
        }
    }

    fn show_missing_note_anchor(
        &mut self,
        path: &Path,
        anchor: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_alert(
            tr!("无法打开本地链接", "Could not open the local link"),
            trf!(
                "在“{path}”中找不到标题 #{anchor}。",
                "Couldn’t find heading #{anchor} in “{path}”.",
                path = path.display(),
                anchor = anchor
            ),
            window,
            cx,
        );
    }

    fn navigate_to_current_anchor(
        &mut self,
        destination: &str,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((lease, intent)) = self.capture_navigation(window, cx) else {
            return;
        };
        if let Some(snapshot) = lease.ready() {
            self.navigate_to_anchor(destination, path.as_deref(), &snapshot, window, cx);
            return;
        }
        let destination = destination.to_owned();
        lease.start(cx.background_executor());
        cx.spawn_in(window, async move |this, cx| {
            let snapshot = lease.wait().await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if this.navigation_is_current(&intent, window, cx) {
                        this.navigate_to_anchor(
                            &destination,
                            path.as_deref(),
                            &snapshot,
                            window,
                            cx,
                        );
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn navigate_to_anchor(
        &mut self,
        destination: &str,
        path: Option<&Path>,
        snapshot: &crate::rendering::SemanticDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match navigation::resolve_link_with(path, destination, |fragment| {
            find_semantic_heading(snapshot, fragment)
        }) {
            Navigation::SameDocument { line, .. } => self.jump_active_to_line(line, window, cx),
            Navigation::Unsupported(reason) => self.show_alert(
                tr!("无法打开链接", "Could not open link"),
                reason,
                window,
                cx,
            ),
            _ => {}
        }
    }

    fn toggle_heading_fold_at_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else { return };
        let line = tab.editor.read(cx).source_selection_start_line(cx);
        self.request_explicit_fold(FoldTarget::AtCaret(line), window, cx);
    }

    fn set_all_heading_folds(&mut self, folded: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else { return };
        let line = tab.editor.read(cx).source_selection_start_line(cx);
        self.request_explicit_fold(FoldTarget::All { folded, line }, window, cx);
    }

    fn request_explicit_fold(
        &mut self,
        target: FoldTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unsupported_active() || self.table_view.is_some() {
            return;
        }
        let Some(index) = self.active else { return };
        let editor = self.tabs[index].editor.clone();
        if editor.read(cx).is_composing(cx) {
            // A visibility command must not turn preedit into saved text.
            return;
        }
        if let FoldTarget::Painted {
            line, was_folded, ..
        } = target
            && editor.read(cx).heading_folded(line) != was_folded
        {
            return;
        }
        let Some(lease) = self.tabs[index].semantic_lease(cx) else {
            return;
        };
        self.pending_fold = None;
        match editor.update(cx, |editor, cx| {
            editor.prepare_explicit_fold(lease.root(), cx)
        }) {
            RichPreparation::Ready => self.apply_explicit_fold(index, target, window, cx),
            RichPreparation::Pending => {
                self.fold_request = self.fold_request.wrapping_add(1);
                let request = self.fold_request;
                self.pending_fold = Some(PendingFold {
                    identity: NativeIntentIdentity {
                        request,
                        key: lease.key,
                        editor_revision: editor.read(cx).source_revision(),
                        path: self.tabs[index].path().map(Path::to_path_buf),
                        from: editor.read(cx).mode(),
                        selection: editor.read(cx).explicit_fold_selection(cx),
                        focus: window.focused(cx),
                    },
                    target,
                });
                lease.start(cx.background_executor());
                cx.spawn_in(window, async move |this, cx| {
                    lease.wait_for_rich_index().await;
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.finish_pending_fold(request, &lease, window, cx);
                        })
                        .ok();
                    });
                })
                .detach();
            }
            RichPreparation::Unavailable => self.report_fold_unavailable(window, cx),
        }
    }

    fn finish_pending_fold(
        &mut self,
        request: u64,
        lease: &SemanticLease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pending_fold.as_ref().is_some_and(|pending| {
            pending.identity.request == request && pending.identity.key == lease.key
        }) {
            return;
        }
        let PendingFold { identity, target } =
            self.pending_fold.take().expect("matched fold request");
        if self.unsupported_active()
            || self.table_view.is_some()
            || window.focused(cx) != identity.focus
        {
            return;
        }
        let Some(index) = self.active.filter(|&index| {
            let tab = &self.tabs[index];
            let editor = tab.editor.read(cx);
            tab.id == identity.key.tab_id
                && tab.path() == identity.path.as_deref()
                && editor.source_revision() == identity.editor_revision
                && editor.mode() == identity.from
                && !editor.is_composing(cx)
                && editor.explicit_fold_selection(cx) == identity.selection
        }) else {
            return;
        };
        if let FoldTarget::Painted {
            display,
            line,
            was_folded,
        } = target
            && (!self.reader.as_ref().is_some_and(|host| {
                host.tab_id == identity.key.tab_id
                    && host.revision == identity.key
                    && host.entity.read(cx).display_revision() == display
            }) || self.tabs[index].editor.read(cx).heading_folded(line) != was_folded)
        {
            return;
        }
        let probe = self.tabs[index].semantic_probe(cx);
        if !self.tabs[index]
            .semantics
            .acknowledge_editor_revision(identity.key, probe)
        {
            return;
        }
        let editor = self.tabs[index].editor.clone();
        match editor.update(cx, |editor, cx| {
            editor.prepare_explicit_fold(lease.root(), cx)
        }) {
            RichPreparation::Ready => self.apply_explicit_fold(index, target, window, cx),
            RichPreparation::Pending | RichPreparation::Unavailable => {
                self.report_fold_unavailable(window, cx)
            }
        }
    }

    fn report_fold_unavailable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_alert(
            tr!("无法折叠章节", "Could not fold section"),
            tr!(
                "当前版本没有可用的章节结构。",
                "The heading structure is unavailable for this revision."
            ),
            window,
            cx,
        );
    }

    fn apply_explicit_fold(
        &mut self,
        index: usize,
        target: FoldTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.tabs[index].editor.clone();
        let reading = self.tabs[index].mode(cx) == Mode::Reading;
        let (changed, reading_line) = editor.update(cx, |editor, cx| match target {
            FoldTarget::AtCaret(caret) => {
                let Some(line) = editor.explicit_fold_heading_at(caret) else {
                    return (false, None);
                };
                let folded = !editor.heading_folded(line);
                let changed = editor.set_prepared_heading_fold(line, folded, window, cx);
                if changed && reading {
                    editor.seat_reading_fold_caret(line, window, cx);
                }
                (changed, Some(line))
            }
            FoldTarget::All { folded, line } => (
                editor.set_all_prepared_heading_folds(folded, window, cx),
                Some(line),
            ),
            FoldTarget::Painted {
                line, was_folded, ..
            } => (
                editor.set_prepared_heading_fold(line, !was_folded, window, cx),
                None,
            ),
        });
        if reading && (changed || matches!(target, FoldTarget::All { .. })) {
            if let Some(line) = reading_line {
                // This is a viewport operation, not link navigation: do not
                // unfold any heading or raw HTML disclosure on the way.
                self.tabs[index].reader_pending_jump = None;
                self.tabs[index].reader_anchor =
                    Some(crate::reader::ReaderViewportAnchor::new(line, 0.));
            }
            self.ensure_reader(index, window, cx);
            if reading_line.is_some() {
                self.restore_reader_anchor(index, cx);
            }
        }
        cx.notify();
    }

    fn open_image_editor(
        &mut self,
        target: ImageTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_tab().map(|tab| tab.id) else {
            return;
        };
        let expected = self
            .active_tab()
            .map(|tab| tab.text(cx))
            .unwrap_or_default()
            .get(target.range.clone())
            .unwrap_or_default()
            .to_owned();
        let alt = target.alt.clone();
        let width = target
            .width
            .map(|width| width.to_string())
            .unwrap_or_default();
        self.image_editor = Some(ImageEditorState {
            tab_id: id,
            expected,
            target,
            invalid_width: false,
            placement: FloatingPanel::default(),
        });
        self.image_preview = None;
        self.image_alt_input.update(cx, |input, cx| {
            input.set_content(&alt, cx);
            input.focus(window, cx);
        });
        self.image_width_input
            .update(cx, |input, cx| input.set_content(&width, cx));
        self.quick.visible = false;
        self.preferences_visible = false;
        cx.notify();
    }

    fn current_image_preview(&self, cx: &App) -> Option<&ImagePreviewState> {
        let preview = self.image_preview.as_ref()?;
        let tab = self.active_tab()?;
        (tab.id == preview.lease.key.tab_id
            && tab.path() == preview.path.as_deref()
            && tab.matches_semantic(preview.lease.key, cx))
        .then_some(preview)
    }

    fn open_image_preview(
        &mut self,
        source: &str,
        source_range: Option<Range<usize>>,
        media: MediaBitmap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.active else { return };
        let tab = &mut self.tabs[index];
        if tab.is_composing(cx) {
            return;
        }
        let Some(lease) = tab.semantic_lease(cx) else {
            return;
        };
        let path = tab.path().map(Path::to_path_buf);
        let source_range = source_range
            .filter(|span| !span.is_empty() && lease.source.get(span.clone()).is_some());
        self.image_preview_request = self.image_preview_request.wrapping_add(1);
        let request = self.image_preview_request;
        let mut preview = ImagePreviewState {
            lease: lease.clone(),
            request,
            path,
            gallery: None,
            pinned: Some((
                0,
                ImagePreviewItem {
                    source: source.to_owned(),
                    range: source_range,
                },
            )),
            index: 0,
            target: None,
            media: Some(media),
            load_error: false,
            retry_when_available: false,
        };
        preview.refresh_target();
        self.image_editor = None;
        self.image_preview = Some(preview);
        self.quick.visible = false;
        self.preferences_visible = false;
        window.focus(&self.image_preview_focus, cx);
        cx.notify();

        if let Some(gallery) = lease.gallery() {
            self.publish_image_gallery(request, gallery, cx);
        } else {
            lease.start(cx.background_executor());
            cx.spawn_in(window, async move |this, cx| {
                lease.wait().await;
                if let Some(gallery) = lease.gallery() {
                    _ = cx.update(|_, cx| {
                        this.update(cx, |this, cx| {
                            this.publish_image_gallery(request, gallery, cx)
                        })
                        .ok();
                    });
                }
            })
            .detach();
        }
    }

    fn publish_image_gallery(
        &mut self,
        request: u64,
        gallery: Arc<[crate::editor::DocumentImage]>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .current_image_preview(cx)
            .is_some_and(|preview| preview.request == request)
        {
            return;
        }
        let preview = self.image_preview.as_mut().expect("current preview");
        preview.apply_gallery(gallery);
        preview.refresh_target();
        cx.notify();
    }

    fn edit_preview_image_properties(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self
            .current_image_preview(cx)
            .and_then(|preview| preview.target.clone())
        else {
            return;
        };
        self.open_image_editor(target, window, cx);
    }

    fn step_image_preview(&mut self, delta: isize, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = self.current_image_preview(cx) else {
            return;
        };
        let next = if delta < 0 {
            preview.previous_index()
        } else {
            preview.next_index()
        };
        let Some(next) = next else { return };
        let keep_bitmap =
            preview.media.is_some() && preview.occurrence(next).source == preview.current().source;
        let preview = self.image_preview.as_mut().expect("current preview");
        preview.index = next;
        preview.load_error = false;
        preview.retry_when_available = false;
        preview.refresh_target();
        if !keep_bitmap {
            preview.media = None;
            self.poll_gallery_bitmap(true, cx);
        }
        cx.notify();
    }

    fn poll_gallery_bitmap(&mut self, request: bool, cx: &mut Context<Self>) {
        let Some(preview) = self
            .current_image_preview(cx)
            .filter(|preview| preview.media.is_none())
        else {
            return;
        };
        let Some(tab) = self.active_tab() else { return };
        // Notifications are just wakeups. Read the cache for the current
        // occurrence and path; an old callback cannot install its payload.
        let status = tab.media.gallery_image_status(
            preview.current().source,
            preview.path.as_deref(),
            request,
        );
        let preview = self.image_preview.as_mut().expect("current preview");
        preview.retry_when_available =
            matches!(status, crate::media::GalleryImageStatus::RetryWhenAvailable);
        match status {
            crate::media::GalleryImageStatus::Loading
            | crate::media::GalleryImageStatus::RetryWhenAvailable => {}
            crate::media::GalleryImageStatus::Ready(media) => {
                preview.media = Some(media);
                preview.load_error = false;
                cx.notify();
            }
            crate::media::GalleryImageStatus::Failed => {
                preview.load_error = true;
                cx.notify();
            }
        }
    }

    fn close_image_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image_preview.take().is_some() {
            self.focus_active_editor(window, cx);
            cx.notify();
        }
    }

    fn edit_image_at_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let text = self.tabs[index].text(cx);
        let editor = self.tabs[index].editor.clone();
        let offset = editor_source_selection(&editor, window, cx)
            .start
            .min(text.len());
        if let Some(target) = navigation::image_around(&text, offset) {
            self.open_image_editor(target, window, cx);
        }
    }

    fn apply_image_properties(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut editor_state) = self.image_editor.take() else {
            return;
        };
        let Some(index) = self.tab_index(editor_state.tab_id) else {
            return;
        };
        let text = self.tabs[index].text(cx);
        if text.get(editor_state.target.range.clone()) != Some(editor_state.expected.as_str()) {
            self.focus_active_editor(window, cx);
            self.show_alert(
                tr!("图片属性未更新", "Image properties not updated"),
                tr!("图片的 Markdown 已在别处修改；为避免覆盖新内容，本次属性修改未写入。", "The image Markdown was changed elsewhere; this property update was not written to avoid overwriting newer content."),
                window,
                cx,
            );
            return;
        }
        let alt = self.image_alt_input.read(cx).content.clone();
        let width_text = self.image_width_input.read(cx).content.trim().to_owned();
        let width = if width_text.is_empty() {
            None
        } else {
            match width_text.parse::<u32>() {
                Ok(width) if (16..=4096).contains(&width) => Some(width),
                _ => {
                    editor_state.invalid_width = true;
                    self.image_editor = Some(editor_state);
                    self.image_width_input.update(cx, |input, cx| {
                        input.focus(window, cx);
                    });
                    cx.notify();
                    return;
                }
            }
        };
        let replacement = editor_state.target.replace(&alt, width);
        let range = editor_state.target.range.clone();
        let editor = self.tabs[index].editor.clone();
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(range, &replacement, window, cx)
        });
        self.update_active_outline(window, cx);
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn close_image_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image_editor.take().is_some() {
            self.focus_active_editor(window, cx);
            cx.notify();
        }
    }

    fn handle_file_drop(
        &mut self,
        paths: ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_image_drop_marker(None, cx);
        if self.busy {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let paths = paths.paths().to_vec();
        if paths.is_empty() {
            return;
        }
        if paths.len() == 1 && paths[0].is_dir() {
            self.open_folder(paths[0].clone(), window, cx);
            return;
        }
        if paths.iter().any(|path| path.is_dir()) {
            self.show_alert(
                tr!("无法拖入内容", "Could not accept the dropped content"),
                tr!(
                    "无法同时拖入文件夹和文件，请分开拖入。",
                    "Drop a folder or files separately; dropping both at once is not supported."
                ),
                window,
                cx,
            );
            return;
        }
        let (documents, images): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .partition(|path| workspace::is_supported_document(path));
        if !documents.is_empty() && !images.is_empty() {
            self.show_alert(
                tr!("无法拖入内容", "Could not accept the dropped content"),
                tr!("请分开拖入笔记与图片，以免把图片插到错误文档。", "Drop notes and images separately so images are not inserted into the wrong document."),
                window,
                cx,
            );
            return;
        }
        if let Some(path) = documents.first().cloned() {
            self.session_restore_queue
                .extend(documents.into_iter().skip(1));
            self.open_path(path, None, window, cx);
            return;
        }
        let images = images
            .into_iter()
            .filter(|path| is_image_path(path))
            .collect::<Vec<_>>();
        if images.is_empty() {
            self.show_alert(
                tr!("无法拖入内容", "Could not accept the dropped content"),
                tr!(
                    "拖入内容中没有支持的笔记、纯文本或本地图片。",
                    "The dropped content contains no supported notes, plain text, or local images."
                ),
                window,
                cx,
            );
            return;
        }
        if self.active_tab().is_none() {
            self.show_alert(
                tr!("无法导入图片", "Could not import the image"),
                tr!(
                    "请先新建并保存一篇笔记，再拖入图片。",
                    "Create and save a note before dropping an image."
                ),
                window,
                cx,
            );
            return;
        }
        self.request_external_image_drop(images, window.mouse_position(), window, cx);
    }

    fn update_image_drop_marker(
        &mut self,
        marker: Option<(u64, u64, Bounds<Pixels>)>,
        cx: &mut Context<Self>,
    ) {
        if self.image_drop_marker != marker {
            self.image_drop_marker = marker;
            cx.notify();
        }
    }

    fn request_external_image_drop(
        &mut self,
        sources: Vec<PathBuf>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.active else { return };
        let tab = &self.tabs[index];
        let mode = tab.mode(cx);
        if mode == Mode::Reading {
            self.show_alert(
                tr!("阅读模式为只读", "Reading view is read-only"),
                tr!(
                    "请切换到源码或实时预览后，再拖入图片。",
                    "Switch to Source or Live Preview, then drop the images again."
                ),
                window,
                cx,
            );
            return;
        }
        if tab.is_plain_text() || self.unsupported_active() {
            self.report_external_drop_retry(window, cx);
            return;
        }

        let editor = tab.editor.clone();
        let Some(hit) = editor.update(cx, |editor, cx| editor.external_image_hit(position, cx))
        else {
            self.report_external_drop_retry(window, cx);
            return;
        };
        let Some(lease) = self.tabs[index].semantic_lease(cx) else {
            self.report_external_drop_retry(window, cx);
            return;
        };
        self.image_drop_generation = self.image_drop_generation.wrapping_add(1);
        let tab = &self.tabs[index];
        let pending = PendingExternalImageDrop {
            tab_id: tab.id,
            path: tab.path().map(Path::to_path_buf),
            mode,
            editor_revision: editor.read(cx).source_revision(),
            generation: self.image_drop_generation,
            hit,
            sources,
        };
        match editor.update(cx, |editor, cx| {
            editor.prepare_external_drop(lease.root(), cx)
        }) {
            RichPreparation::Ready => self.finish_external_image_drop(pending, &lease, window, cx),
            RichPreparation::Unavailable => self.report_external_drop_retry(window, cx),
            RichPreparation::Pending => {
                lease.start(cx.background_executor());
                cx.spawn_in(window, async move |this, cx| {
                    lease.wait_for_rich_index().await;
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.finish_external_image_drop(pending, &lease, window, cx);
                        })
                        .ok();
                    });
                })
                .detach();
            }
        }
    }

    fn finish_external_image_drop(
        &mut self,
        pending: PendingExternalImageDrop,
        lease: &SemanticLease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.active.filter(|&index| {
            let tab = &self.tabs[index];
            tab.id == pending.tab_id
                && tab.path() == pending.path.as_deref()
                && tab.mode(cx) == pending.mode
                && tab.editor.read(cx).source_revision() == pending.editor_revision
                && !tab.is_composing(cx)
        });
        let Some(index) = index.filter(|_| {
            self.image_drop_generation == pending.generation
                && !self.unsupported_active()
                && self.table_view.is_none()
        }) else {
            self.report_external_drop_retry(window, cx);
            return;
        };
        let probe = self.tabs[index].semantic_probe(cx);
        if !self.tabs[index]
            .semantics
            .acknowledge_editor_revision(lease.key, probe)
        {
            self.report_external_drop_retry(window, cx);
            return;
        }

        let editor = self.tabs[index].editor.clone();
        let offset = editor.update(cx, |editor, cx| {
            if !matches!(
                editor.prepare_external_drop(lease.root(), cx),
                RichPreparation::Ready
            ) {
                return None;
            }
            editor.finish_external_drop(pending.hit, cx)
        });
        let Some(offset) = offset.filter(|&offset| lease.source.is_char_boundary(offset)) else {
            self.report_external_drop_retry(window, cx);
            return;
        };

        self.import_images_at(
            pending.sources,
            ImageInsertion {
                tab_id: pending.tab_id,
                range: offset..offset,
                revision: self.tabs[index].revision,
                fallback_to_current: false,
                drop_editor_revision: Some(pending.editor_revision),
            },
            window,
            cx,
        );
    }

    fn report_external_drop_retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_alert(
            tr!("图片未插入", "Images were not inserted"),
            tr!(
                "无法确认原来的拖放位置，请重新拖入图片。",
                "The original drop location could not be confirmed. Drop the images again."
            ),
            window,
            cx,
        );
    }

    fn import_images(
        &mut self,
        sources: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx) {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some(insertion) = self.capture_image_insertion(window, cx) else {
            return;
        };
        self.import_images_at(sources, insertion, window, cx);
    }

    fn import_images_at(
        &mut self,
        paths: Vec<PathBuf>,
        insertion: ImageInsertion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let sources = paths.into_iter().map(PastedImageSource::File).collect();
        self.import_image_sources_at(sources, insertion, window, cx);
    }

    fn import_pasted_images(
        &mut self,
        sources: Vec<PastedImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx)
            || self.finish_table_editor(window, cx) == TableFinish::Rejected
        {
            return;
        }
        let Some(insertion) = self.capture_image_insertion(window, cx) else {
            return;
        };
        self.import_image_sources_at(sources, insertion, window, cx);
    }

    fn import_image_sources_at(
        &mut self,
        sources: Vec<PastedImageSource>,
        insertion: ImageInsertion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        let Some(index) = self.tab_index(insertion.tab_id) else {
            return;
        };
        let tab = &self.tabs[index];
        if tab.document_kind().is_plain_text() {
            return;
        }
        let Some(document_path) = self
            .tabs
            .get(index)
            .and_then(|tab| tab.path())
            .map(Path::to_path_buf)
            .filter(|_| !self.tabs[index].force_save_as)
        else {
            self.pending_image_imports
                .insert(insertion.tab_id, PendingImageImport { insertion, sources });
            if !self.tabs[index].saving {
                self.start_save(self.tabs[index].id, false, None, window, cx);
            }
            return;
        };
        self.start_image_import(document_path, insertion, sources, window, cx);
    }

    fn start_image_import(
        &mut self,
        document_path: PathBuf,
        insertion: ImageInsertion,
        sources: Vec<PastedImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.image_imports_inflight = self.image_imports_inflight.saturating_add(1);
        let drop_path = insertion
            .drop_editor_revision
            .map(|_| document_path.clone());
        let import = cx.background_spawn(async move {
            let mut links = Vec::with_capacity(sources.len());
            for source in sources {
                let imported = match source {
                    PastedImageSource::File(source) => {
                        crate::assets::import_file(&document_path, &source)?
                    }
                    PastedImageSource::Bytes { bytes, extension } => {
                        crate::assets::import_bytes(&document_path, &bytes, &extension)?
                    }
                };
                links.push(imported);
            }
            Ok::<_, io::Error>(links)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = import.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| match result {
                    Ok(links) => {
                        this.image_imports_inflight = this.image_imports_inflight.saturating_sub(1);
                        let count = links.len();
                        if let Err(error) =
                            this.insert_image_snippets(&insertion, drop_path.as_deref(), &links, window, cx)
                        {
                            this.show_alert(
                                tr!("图片链接未插入", "Image link not inserted"),
                                if count == 1 {
                                    trf!(
                                        "已导入 1 张图片，但未能插入图片链接：{error}",
                                        "Imported 1 image, but the image link could not be inserted: {error}",
                                        error = error,
                                    )
                                } else {
                                    trf!(
                                        "已导入 {count} 张图片，但未能插入图片链接：{error}",
                                        "Imported {count} images, but the image link could not be inserted: {error}",
                                        count = count,
                                        error = error,
                                    )
                                },
                                window,
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        this.image_imports_inflight = this.image_imports_inflight.saturating_sub(1);
                        this.show_alert(tr!("无法导入图片", "Could not import the image"), format!("{error}"), window, cx);
                    }
                })
                .ok();
                let owner = this.clone();
                window.defer(cx, move |window, cx| {
                    let _ = owner.update(cx, |this, cx| {
                        // Imports can reuse a pending asset or settle the
                        // workspace switch; recheck before advancing.
                        this.retry_image_deletions(window, cx);
                        this.advance_workspace_switch(window, cx);
                    });
                });
            });
        })
        .detach();
    }

    fn resume_pending_image_import(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_image_imports.remove(&id) else {
            return;
        };
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let Some(path) = self.tabs[index].path().map(Path::to_path_buf) else {
            return;
        };
        if self.tabs[index].document_kind().is_plain_text() {
            self.show_alert(
                tr!("无法导入图片", "Could not import the image"),
                tr!(
                    "图片只能插入 Markdown 笔记。",
                    "Images can only be inserted into Markdown notes."
                ),
                window,
                cx,
            );
            return;
        }
        self.start_image_import(path, pending.insertion, pending.sources, window, cx);
    }

    fn insert_image_snippets(
        &mut self,
        insertion: &ImageInsertion,
        drop_path: Option<&Path>,
        links: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<SharedString, String> {
        let index = self
            .tab_index(insertion.tab_id)
            .ok_or_else(|| tr!("目标标签页已关闭，图片已导入，但无法插入链接", "The target tab was closed; the image was imported but its link could not be inserted").to_owned())?;
        let tab = &self.tabs[index];
        if drop_path.is_some_and(|path| tab.path() != Some(path)) {
            return Err(tr!(
                "笔记路径已变化，请重新拖入图片。",
                "The note path changed. Drop the images again."
            )
            .into());
        }
        let text = tab.text(cx);
        let editor = tab.editor.clone();
        let current = insertion
            .fallback_to_current
            .then(|| {
                (self.active == Some(index)).then(|| editor_source_selection(&editor, window, cx))
            })
            .flatten();
        let range = image_insertion_range(
            &text,
            &insertion.range,
            current,
            if let Some(revision) = insertion.drop_editor_revision {
                editor.read(cx).source_revision() == revision && !tab.is_composing(cx)
            } else {
                tab.revision == insertion.revision
            },
        )?;
        let snippet = image_insertion_replacement(&text, &range, links);
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(range, &snippet, window, cx)
        });
        self.request_open_semantics(index, window, cx);
        cx.notify();
        Ok(self.tabs[index].title())
    }

    fn capture_image_insertion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ImageInsertion> {
        let index = self.active?;
        let editor = self.tabs.get(index)?.editor.clone();
        let text = self.tabs[index].text(cx);
        let mut range = editor_source_selection(&editor, window, cx);
        range.start = floor_boundary(&text, range.start.min(text.len()));
        range.end = floor_boundary(&text, range.end.clamp(range.start, text.len()));
        Some(ImageInsertion {
            tab_id: self.tabs[index].id,
            range,
            revision: self.tabs[index].revision,
            fallback_to_current: true,
            drop_editor_revision: None,
        })
    }

    fn start_external_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.external_polling_started {
            return;
        }
        self.external_polling_started = true;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let Some((documents, image_tab, images)) = cx
                    .update(|_window, cx| {
                        this.read_with(cx, |this, app| {
                            let documents = this
                                .tabs
                                .iter()
                                .filter(|tab| !tab.saving)
                                .filter_map(|tab| {
                                    let snapshot = ExternalTabSnapshot::from_tab(tab)?;
                                    let document = tab.document.clone()?;
                                    Some((snapshot, document))
                                })
                                .collect::<Vec<_>>();
                            // Both surfaces use one poll of already requested
                            // local images. Inactive tabs are checked again
                            // when active, including untitled notes.
                            let mut images = HashSet::new();
                            let image_tab = this.active_tab().map(|tab| {
                                tab.media.collect_local_images(tab.path(), &mut images);
                                if let Some(reader) =
                                    this.reader.as_ref().filter(|host| host.tab_id == tab.id)
                                {
                                    reader.entity.read(app).collect_local_images(&mut images);
                                }
                                tab.id
                            });
                            (documents, image_tab, images)
                        })
                        .ok()
                    })
                    .ok()
                    .flatten()
                else {
                    break;
                };
                if documents.is_empty() && images.is_empty() {
                    continue;
                }
                let (results, image_versions) = cx
                    .background_spawn(async move {
                        let results = documents
                            .into_iter()
                            .filter_map(|(snapshot, document)| {
                                let change = document.poll_external_change();
                                match change {
                                    Ok(crate::document::ExternalChange::Unchanged) => None,
                                    _ => Some((snapshot, change)),
                                }
                            })
                            .collect::<Vec<_>>();
                        (results, crate::media::poll_local_images(images))
                    })
                    .await;
                if results.is_empty() && image_versions.is_empty() {
                    continue;
                }
                let still_running = cx
                    .update(|window, cx| {
                        this.update(cx, |this, cx| {
                            if !image_versions.is_empty()
                                && let Some(tab) =
                                    this.active_tab().filter(|tab| Some(tab.id) == image_tab)
                            {
                                tab.media.apply_local_image_versions(&image_versions);
                                if let Some(reader) =
                                    this.reader.as_ref().filter(|host| host.tab_id == tab.id)
                                {
                                    reader.entity.update(cx, |reader, cx| {
                                        reader.apply_local_image_versions(&image_versions, cx);
                                    });
                                }
                            }
                            let has_document_changes = !results.is_empty();
                            let mut changed_any = false;
                            for (snapshot, change) in results {
                                let Some(index) = this.tab_index(snapshot.id) else {
                                    continue;
                                };
                                let tab = &this.tabs[index];
                                if tab.saving
                                    || this
                                        .table_host
                                        .as_ref()
                                        .is_some_and(|host| host.tab_id == tab.id)
                                    || tab.external_changed
                                    || tab.path() != Some(snapshot.path.as_path())
                                    || tab.revision != snapshot.revision
                                    || tab.dirty != snapshot.dirty
                                    || tab.committed_disk_revision
                                        != snapshot.committed_disk_revision
                                {
                                    continue;
                                }
                                let was_dirty = tab.dirty;
                                changed_any = true;
                                this.tabs[index].external_changed = true;
                                this.tabs[index].external_prompt_disk_revision = None;
                                match change {
                                    Ok(crate::document::ExternalChange::Modified) if !was_dirty => {
                                        // Keep the external flag set while the snapshot is
                                        // re-read. `start_external_reload` carries the exact
                                        // identity through its own post-I/O guard.
                                        this.start_external_reload(snapshot, false, window, cx);
                                    }
                                    Ok(crate::document::ExternalChange::Modified)
                                    | Ok(crate::document::ExternalChange::Missing)
                                    | Err(_) => {}
                                    Ok(crate::document::ExternalChange::Unchanged) => {
                                        unreachable!(
                                            "unchanged results are filtered in the background"
                                        )
                                    }
                                }
                            }
                            if has_document_changes
                                && let Some(id) = this.active_tab().map(|tab| tab.id)
                            {
                                // A previous prompt or pending table cell may have
                                // deferred this already-detected conflict.
                                this.present_external_change(id, window, cx);
                            }
                            if changed_any {
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !still_running {
                    break;
                }
            }
        })
        .detach();
    }

    /// Present a known external change for an active tab. Polling and tab
    /// activation only call this for the active tab; background tabs retain
    /// their state until deliberately entered.
    fn present_external_change(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if self.active != Some(index) {
            return;
        }
        let Some(snapshot) = ExternalTabSnapshot::from_tab(&self.tabs[index]) else {
            return;
        };
        let tab = &self.tabs[index];
        if !tab.external_changed
            || tab.saving
            || self
                .table_host
                .as_ref()
                .is_some_and(|host| host.tab_id == id)
            || self.prompting
            || tab.external_prompt_disk_revision == Some(snapshot.committed_disk_revision)
        {
            return;
        }
        let Some(document) = tab.document.clone() else {
            return;
        };
        let change = cx.background_spawn(async move { document.external_change() });
        cx.spawn_in(window, async move |this, cx| {
            let change = change.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(index) = this.tab_index(snapshot.id) else {
                        return;
                    };
                    let tab = &this.tabs[index];
                    if this.active != Some(index)
                        || !tab.external_changed
                        || tab.saving
                        || this.prompting
                        || tab.path() != Some(snapshot.path.as_path())
                        || tab.committed_disk_revision != snapshot.committed_disk_revision
                        || tab.external_prompt_disk_revision
                            == Some(snapshot.committed_disk_revision)
                    {
                        return;
                    }
                    match change {
                        Ok(crate::document::ExternalChange::Unchanged) => {
                            this.tabs[index].external_changed = false;
                            this.tabs[index].external_prompt_disk_revision = None;
                            this.tabs[index].write_blocked = false;
                            cx.notify();
                        }
                        Ok(crate::document::ExternalChange::Modified) => {
                            let Some(current) =
                                ExternalTabSnapshot::from_tab(&this.tabs[index])
                            else {
                                return;
                            };
                            if current.dirty {
                                this.prompt_external_change(current, window, cx);
                            } else {
                                this.start_external_reload(current, false, window, cx);
                            }
                        }
                        Ok(crate::document::ExternalChange::Missing) => {
                            let title =
                                trf!("“{title}”已被移动或删除", "“{title}” was moved or deleted", title = this.tabs[index].title());
                            let detail = tr!("文件可能已被移动或删除。标签页中的内容已保留，可使用“另存为…”保存。", "The file may have been moved or deleted. The tab content is preserved; use Save As… to save it.");
                            this.tabs[index].external_prompt_disk_revision =
                                Some(snapshot.committed_disk_revision);
                            this.show_alert(title, detail, window, cx);
                        }
                        Err(error) => {
                            let title = trf!(
                                "无法读取“{title}”的最新内容",
                                "Could not read the latest version of “{title}”",
                                title = this.tabs[index].title(),
                            );
                            let detail = trf!(
                                "文件发生变化但当前无法读取：{error}。当前标签页中的内容已保留，磁盘上的文件不会被覆盖。",
                                "The file changed but cannot be read right now: {error}. The tab content is preserved and the file on disk will not be overwritten.",
                                error = error,
                            );
                            this.tabs[index].external_prompt_disk_revision =
                                Some(snapshot.committed_disk_revision);
                            this.show_alert(title, detail, window, cx);
                        }
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn prompt_external_change(
        &mut self,
        snapshot: ExternalTabSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(snapshot.id) else {
            return;
        };
        let tab = &self.tabs[index];
        if self.active != Some(index)
            || !tab.external_changed
            || tab.saving
            || self.prompting
            || tab.path() != Some(snapshot.path.as_path())
            || tab.revision != snapshot.revision
            || tab.dirty != snapshot.dirty
            || tab.committed_disk_revision != snapshot.committed_disk_revision
        {
            return;
        }
        let title = trf!(
            "「{title}」已在其他程序中修改",
            "“{title}” was changed by another application",
            title = tab.title()
        );
        let detail = tr!(
            "请选择如何处理。默认保留当前编辑；“另存为…”不会覆盖磁盘上的文件；“重新加载”会丢弃尚未保存的本地编辑，且无法撤销。",
            "Choose what to do. Keeping the current edits is the default; Save As… does not overwrite the file on disk; Reload discards unsaved local edits and cannot be undone."
        );
        self.tabs[index].external_prompt_disk_revision = Some(snapshot.committed_disk_revision);
        self.prompting = true;
        let prompt = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(detail),
            &[
                PromptButton::ok(tr!("保留当前编辑", "Keep Editing")),
                PromptButton::new(tr!("重新加载", "Reload")),
                PromptButton::new(tr!("另存为…", "Save As…")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = prompt.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.prompting = false;
                    this.schedule_alert_pump(window, cx);
                    let Some(index) = this.tab_index(snapshot.id) else {
                        return;
                    };
                    let tab = &this.tabs[index];
                    if this.active != Some(index)
                        || !tab.external_changed
                        || tab.saving
                        || tab.path() != Some(snapshot.path.as_path())
                        || tab.committed_disk_revision != snapshot.committed_disk_revision
                    {
                        return;
                    }
                    let reload_identity_matches =
                        tab.revision == snapshot.revision && tab.dirty == snapshot.dirty;
                    match answer {
                        Ok(2) => this.start_save(snapshot.id, true, None, window, cx),
                        Ok(1) => {
                            let started = reload_identity_matches
                                && this.start_external_reload(snapshot.clone(), true, window, cx);
                            if !started
                                && let Some(index) = this.tab_index(snapshot.id)
                                && this.tabs[index].external_prompt_disk_revision
                                    == Some(snapshot.committed_disk_revision)
                            {
                                // An edit arrived after the prompt opened. Keep it
                                // and require another deliberate entry before asking
                                // for permission to discard anything again.
                                this.tabs[index].external_prompt_disk_revision = None;
                            }
                        }
                        _ => {
                            // The first button is both the platform default and an
                            // explicit no-op: local text and the external file stay
                            // untouched. A new edit or deliberate re-entry can
                            // present the unresolved conflict again.
                            this.focus_active_editor(window, cx);
                        }
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    /// Re-read and apply the disk snapshot only if every captured identity field
    /// is still current when the background read completes. Clean automatic
    /// reloads may finish in the background; an explicit reload must remain on
    /// the active tab and is the only path allowed to discard dirty text.
    fn start_external_reload(
        &mut self,
        snapshot: ExternalTabSnapshot,
        discard_dirty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.tab_index(snapshot.id) else {
            return false;
        };
        let tab = &self.tabs[index];
        if tab.saving
            || self
                .table_host
                .as_ref()
                .is_some_and(|host| host.tab_id == snapshot.id)
            || !tab.external_changed
            || tab.path() != Some(snapshot.path.as_path())
            || tab.revision != snapshot.revision
            || tab.dirty != snapshot.dirty
            || tab.committed_disk_revision != snapshot.committed_disk_revision
            || (tab.dirty && !discard_dirty)
            || (discard_dirty && self.active != Some(index))
        {
            return false;
        }
        let Some(document) = tab.document.clone() else {
            return false;
        };
        let was_dirty = tab.dirty;
        self.tabs[index].external_reload_generation =
            self.tabs[index].external_reload_generation.wrapping_add(1);
        self.tabs[index].external_prompt_disk_revision = Some(snapshot.committed_disk_revision);
        let generation = self.tabs[index].external_reload_generation;
        let reload = cx.background_spawn(async move { document.reload() });
        cx.spawn_in(window, async move |this, cx| {
            let result = reload.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let Some(index) = this.tab_index(snapshot.id) else {
                        return;
                    };
                    if this.tabs[index].external_reload_generation != generation {
                        return;
                    }
                    let tab = &this.tabs[index];
                    let identity_is_current = tab.external_changed
                        && !tab.saving
                        && !this.table_host.as_ref().is_some_and(|host| host.tab_id == snapshot.id)
                        && tab.path() == Some(snapshot.path.as_path())
                        && tab.revision == snapshot.revision
                        && tab.dirty == snapshot.dirty
                        && tab.committed_disk_revision == snapshot.committed_disk_revision
                        && (!discard_dirty || this.active == Some(index));
                    if !identity_is_current {
                        this.tabs[index].external_prompt_disk_revision = None;
                        if this.active == Some(index) && !this.prompting {
                            this.present_external_change(snapshot.id, window, cx);
                        }
                        return;
                    }
                    match result {
                        Ok((document, text)) => {
                            let warn_mixed = document.mixed_line_endings
                                && this.tabs[index].document.as_ref().is_some_and(|old| !old.mixed_line_endings);
                            let reading = this.active == Some(index)
                                && this.tabs[index].mode(cx) == Mode::Reading;
                            if reading {
                                this.capture_reader_anchor(index, cx);
                            }
                            let editor = this.tabs[index].editor.clone();
                            let viewport =
                                editor.update(cx, |editor, cx| editor.viewport_anchor(cx));
                            let reload_mode = editor.read(cx).mode();
                            let path = document.path.clone();
                            editor.update(cx, |editor, cx| {
                                editor.set_document_path(Some(path.clone()), window, cx);
                                editor.load_for_mode(text.clone(), reload_mode, window, cx);
                                editor.restore_viewport_anchor(viewport, cx);
                            });
                            this.tabs[index].document = Some(document);
                            this.tabs[index].path_hint = Some(path.clone());
                            this.tabs[index].dirty = false;
                            this.tabs[index].committed_disk_revision = snapshot.revision;
                            this.tabs[index].external_changed = false;
                            this.tabs[index].external_prompt_disk_revision = None;
                            this.tabs[index].write_blocked = false;
                            this.tabs[index].recovery_revision = None;
                            this.tabs[index].semantics.invalidate();
                            this.tabs[index].outline_revision = None;
                            this.tabs[index].outline_pending = None;
                            this.tabs[index].outline.clear();
                            this.request_open_semantics(index, window, cx);
                            if was_dirty {
                                this.tabs[index].autosave_generation =
                                    this.tabs[index].autosave_generation.wrapping_add(1);
                            }
                            if reading {
                                this.ensure_reader(index, window, cx);
                                this.restore_reader_anchor(index, cx);
                            }
                            if was_dirty {
                                if !this.tabs.iter().any(|tab| tab.dirty) {
                                    this.spawn_clear_draft(window, cx);
                                } else {
                                    this.schedule_recovery_snapshot(window, cx);
                                }
                                this.persist_session(cx);
                            }
                            if warn_mixed {
                                this.warn_about_mixed_line_endings(window, cx);
                            }
                            this.update_title(window);
                            cx.notify();
                        }
                        Err(error) => {
                            // A missing, unreadable, or invalid replacement must not
                            // clear the in-memory buffer. Classify the failure here
                            // instead of starting another reload: a merely modified
                            // byte stream can still fail UTF-8 decoding, and retrying
                            // it through `external_change` would loop.
                            let missing = error.kind() == io::ErrorKind::NotFound;
                            if this.active == Some(index) && !this.prompting {
                                this.tabs[index].external_prompt_disk_revision =
                                    Some(snapshot.committed_disk_revision);
                                let title = if missing {
                                    trf!("「{title}」已不在磁盘上", "“{title}” is no longer on disk", title = this.tabs[index].title())
                                } else {
                                    trf!(
                                        "无法读取「{title}」的磁盘版本",
                                        "Could not read the disk version of “{title}”",
                                        title = this.tabs[index].title(),
                                    )
                                };
                                let detail = if missing {
                                    tr!("原文件可能被移动或删除。当前标签页中的内容已保留，可以使用「另存为…」保存。", "The original file may have been moved or deleted. The tab content is preserved; use Save As… to save it.").to_owned()
                                } else {
                                    trf!(
                                        "文件发生变化但当前无法重新载入：{error}。当前标签页中的内容已保留，磁盘上的文件不会被覆盖。",
                                        "The file changed but cannot be reloaded: {error}. The tab content is preserved and the file on disk will not be overwritten.",
                                        error = error,
                                    )
                                };
                                this.show_alert(title, detail, window, cx);
                            } else {
                                // No warning was shown for a background tab or
                                // while another dialog owned the window. Leave the
                                // one-shot marker unset so deliberate re-entry can
                                // present the failure.
                                this.tabs[index].external_prompt_disk_revision = None;
                            }
                        }
                    }
                })
                .ok();
            });
        })
        .detach();
        true
    }

    /// Explicit re-entry point retained for an existing action or menu. It
    /// clears one-shot prompt suppression and lets the active tab's current
    /// disk state decide whether to reload, warn, or ask for a safe resolution.
    fn reopen_external_conflict(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active else {
            return;
        };
        let id = self.tabs[index].id;
        self.tabs[index].external_prompt_disk_revision = None;
        self.present_external_change(id, window, cx);
    }

    fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette_visible {
            self.close_command_palette(window, cx);
            return;
        }
        self.palette_return_focus = if self.quick.visible {
            self.quick_return_focus
                .take()
                .or_else(|| window.focused(cx))
        } else {
            window.focused(cx)
        };
        self.quick.visible = false;
        self.preferences_visible = false;
        self.image_editor = None;
        self.image_preview = None;
        self.palette_visible = true;
        self.palette_selection = 0;
        self.palette_scroll.set_offset(point(px(0.), px(0.)));
        self.search_input.update(cx, |input, cx| {
            input.clear(cx);
            input.set_labels(
                tr!("输入命令…", "Type a command…"),
                tr!("搜索命令", "Search commands"),
                cx,
            );
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette_visible {
            return;
        }
        self.palette_visible = false;
        self.search_input.update(cx, |input, cx| input.clear(cx));
        if let Some(focus) = self.palette_return_focus.take() {
            focus.focus(window, cx);
        } else if self.sidebar.search_open() {
            let input = self.sidebar_search_input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.focus_active_editor(window, cx);
        }
        cx.notify();
    }

    fn palette_commands(&self, query: &str, cx: &App) -> Vec<Command> {
        let markdown = self.active_tab().is_some_and(|tab| !tab.is_plain_text());
        let in_table = self.table_view.is_some() || self.active_cursor_in_table(cx);
        commands::filtered_for_context(
            query,
            commands::CommandContext::new(markdown, in_table, self.folder.is_some())
                .with_multiple_tabs(self.tabs.len() > 1),
        )
    }

    fn active_cursor_in_table(&self, cx: &App) -> bool {
        let Some(tab) = self.active_tab().filter(|tab| !tab.is_plain_text()) else {
            return false;
        };
        let text = tab.text(cx);
        let offset = tab
            .editor
            .read(cx)
            .selection_range(cx)
            .start
            .min(text.len());
        crate::tables::find_table(&text, offset).is_ok()
    }

    fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).content.clone();
        let count = self.palette_commands(&query, cx).len();
        if count == 0 {
            self.palette_selection = 0;
        } else {
            let current = self.palette_selection.min(count - 1) as isize;
            self.palette_selection = (current + delta).rem_euclid(count as isize) as usize;
            self.palette_scroll.scroll_to_item(self.palette_selection);
        }
        cx.notify();
    }

    fn run_palette_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).content.clone();
        let commands = self.palette_commands(&query, cx);
        let Some(command) = commands.get(self.palette_selection).copied() else {
            return;
        };
        if matches!(command, Command::QuickOpen | Command::OpenRecent) {
            self.quick_return_focus = self.palette_return_focus.take();
        }
        self.palette_visible = false;
        self.search_input.update(cx, |input, cx| {
            input.clear(cx);
            input.set_labels(
                tr!("输入命令…", "Type a command…"),
                tr!("命令面板搜索", "Command palette search"),
                cx,
            );
        });
        self.run_command(command, window, cx);
    }

    fn run_command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::NewNote => self.new_note(window, cx),
            Command::NewFileInWorkspace => self.new_file_in_workspace(window, cx),
            Command::NewFolder => self.new_folder_in_workspace(window, cx),
            Command::OpenFile => self.pick_open_file(window, cx),
            Command::OpenFolder => self.pick_open_folder(window, cx),
            Command::Save => self.save_active(window, cx),
            Command::SaveAs => self.save_active_as(window, cx),
            Command::CloseTab => self.close_active(window, cx),
            Command::QuitApp => self.request_quit(window, cx),
            Command::NextTab => self.cycle_tab(false, window, cx),
            Command::PreviousTab => self.cycle_tab(true, window, cx),
            Command::CommandPalette => self.toggle_command_palette(window, cx),
            Command::QuickOpen => self.open_quick_open(QuickMode::Files, window, cx),
            Command::OpenRecent => self.open_quick_open(QuickMode::Recent, window, cx),
            Command::FollowLink => self.follow_link_at_cursor(window, cx),
            Command::Undo => self.undo_active(window, cx),
            Command::Redo => self.redo_active(window, cx),
            Command::Find => self.open_find(false, window, cx),
            Command::Replace => self.open_find(true, window, cx),
            Command::ExportHtml => {
                self.export_document(crate::rendering::ExportFormat::Html, window, cx)
            }
            Command::ExportPdf => {
                self.export_document(crate::rendering::ExportFormat::Pdf, window, cx)
            }
            Command::Print => self.print_document(window, cx),
            Command::Bold => self.wrap_selection("**", "**", tr!("粗体", "Bold"), window, cx),
            Command::Italic => self.wrap_selection("*", "*", tr!("斜体", "Italic"), window, cx),
            Command::Strikethrough => {
                self.wrap_selection("~~", "~~", tr!("删除线", "Strikethrough"), window, cx)
            }
            Command::InlineCode => self.wrap_selection("`", "`", tr!("代码", "Code"), window, cx),
            Command::Link => self.insert_link(window, cx),
            Command::Heading1 => self.prefix_selection("# ", window, cx),
            Command::Heading2 => self.prefix_selection("## ", window, cx),
            Command::Heading3 => self.prefix_selection("### ", window, cx),
            Command::Quote => self.prefix_selection("> ", window, cx),
            Command::BulletList => self.prefix_selection("- ", window, cx),
            Command::NumberedList => self.prefix_selection("1. ", window, cx),
            Command::TaskList => self.prefix_selection("- [ ] ", window, cx),
            Command::InsertTable => self.insert_table(window, cx),
            Command::EditTable => self.open_table_editor(window, cx),
            Command::TableInsertRow => {
                self.apply_table(crate::tables::TableOp::InsertRow, window, cx)
            }
            Command::TableDeleteRow => {
                self.apply_table(crate::tables::TableOp::DeleteRow, window, cx)
            }
            Command::TableInsertColumn => {
                self.apply_table(crate::tables::TableOp::InsertColumn, window, cx)
            }
            Command::TableDeleteColumn => {
                self.apply_table(crate::tables::TableOp::DeleteColumn, window, cx)
            }
            Command::TableAlignLeft => {
                self.apply_table(crate::tables::TableOp::AlignLeft, window, cx)
            }
            Command::TableAlignCenter => {
                self.apply_table(crate::tables::TableOp::AlignCenter, window, cx)
            }
            Command::TableAlignRight => {
                self.apply_table(crate::tables::TableOp::AlignRight, window, cx)
            }
            Command::InsertImage => self.pick_insert_image(window, cx),
            Command::PasteImage => self.paste_image(window, cx),
            Command::EditImage => self.edit_image_at_cursor(window, cx),
            Command::ToggleHeadingFold => self.toggle_heading_fold_at_cursor(window, cx),
            Command::FoldAllHeadings => self.set_all_heading_folds(true, window, cx),
            Command::UnfoldAllHeadings => self.set_all_heading_folds(false, window, cx),
            Command::RenameCurrent => self.rename_current(window, cx),
            Command::MoveCurrent => self.move_current(window, cx),
            Command::TrashCurrent => self.trash_current(window, cx),
            Command::ThemeSystem => self.set_theme(ThemePreference::System, window, cx),
            Command::ThemeLight => self.set_theme(ThemePreference::Light, window, cx),
            Command::ThemeDark => self.set_theme(ThemePreference::Dark, window, cx),
            Command::ToggleFocus => self.toggle_focus_mode(cx),
            Command::ToggleTypewriter => self.toggle_typewriter_mode(window, cx),
            Command::ToggleBookmark => self.toggle_bookmark(window, cx),
            Command::NextBookmark => self.next_bookmark(false, window, cx),
            Command::PreviousBookmark => self.next_bookmark(true, window, cx),
            Command::ToggleSidebar => self.show_sidebar_toggle(cx),
            Command::ToggleSource => self.toggle_source(window, cx),
            Command::SearchFiles => self.focus_search(window, cx),
            Command::ToggleOutline => self.toggle_outline_control(window, cx),
            Command::RefreshWorkspace => self.refresh_folder(window, cx),
            Command::SourceMode => self.set_mode(Mode::Source, window, cx),
            Command::RichMode => self.set_mode(Mode::Rich, window, cx),
            Command::ReadingMode => self.set_mode(Mode::Reading, window, cx),
            Command::Preferences => self.toggle_preferences(window, cx),
            Command::FontCycle => self.cycle_writing_font(window, cx),
            Command::FontLarger => self.change_typography_size(1., window, cx),
            Command::FontSmaller => self.change_typography_size(-1., window, cx),
            Command::WidthWider => self.change_typography_width(80., window, cx),
            Command::WidthNarrower => self.change_typography_width(-80., window, cx),
        }
    }

    fn export_document(
        &mut self,
        kind: crate::rendering::ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_output_markdown(window, cx) {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some(index) = self.active else { return };
        let Some(lease) = self.tabs[index].semantic_lease(cx) else {
            return;
        };
        // Capture the document before the destination picker can outlive its tab.
        let source = self.tabs[index].path().map(Path::to_path_buf);
        lease.start(cx.background_executor());
        let base = source
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.folder.clone())
            .or_else(|| env::current_dir().ok())
            .unwrap_or_default();
        let stem = source
            .as_deref()
            .and_then(Path::file_stem)
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("未命名", "Untitled").into());
        let extension = match kind {
            crate::rendering::ExportFormat::Html => "html",
            crate::rendering::ExportFormat::Pdf => "pdf",
        };
        let suggested = format!("{stem}.{extension}");
        let picker = cx.prompt_for_new_path(&base, Some(&suggested));
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            let path = match picked {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.show_alert(
                                tr!("无法选择导出位置", "Could not choose the export location"),
                                format!("{error}"),
                                window,
                                cx,
                            )
                        })
                        .ok();
                    });
                    return;
                }
            };
            let snapshot = lease.wait().await;
            let export = cx.background_spawn(async move {
                crate::rendering::export_semantic(&snapshot, source.as_deref(), &path, kind)
            });
            let result = export.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if let Err(error) = result {
                        this.show_alert(
                            tr!("导出失败", "Export failed"),
                            format!("{error}"),
                            window,
                            cx,
                        );
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn print_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_output_markdown(window, cx) {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some(index) = self.active else { return };
        let Some(lease) = self.tabs[index].semantic_lease(cx) else {
            return;
        };
        let source = self.tabs[index].path().map(Path::to_path_buf);
        lease.start(cx.background_executor());
        cx.spawn_in(window, async move |this, cx| {
            let snapshot = lease.wait().await;
            let print = cx.background_spawn(async move {
                crate::rendering::print_semantic(&snapshot, source.as_deref())
            });
            let result = print.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if let Err(error) = result {
                        this.show_alert(
                            tr!("打印失败", "Printing failed"),
                            format!("{error}"),
                            window,
                            cx,
                        );
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn can_output_markdown(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.unsupported_active() {
            return false;
        }
        let Some(tab) = self.active_tab() else {
            return false;
        };
        if tab.is_plain_text() {
            self.show_alert(
                tr!(
                    "此操作仅支持 Markdown",
                    "This action requires a Markdown document"
                ),
                tr!(
                    "纯文本文档不支持导出或打印。",
                    "Plain text documents can't be exported or printed."
                ),
                window,
                cx,
            );
            return false;
        }
        true
    }

    /// Tests drive the same scope guard as production without touching the
    /// real defaults store. Diagnostic windows therefore make no platform
    /// calls; ordinary windows reach the injected positive-control writer.
    #[cfg(test)]
    fn write_platform_language_preference(
        &self,
        preference: language::LanguagePreference,
    ) -> io::Result<()> {
        if !self.language_scope.allows_platform_writes() {
            return Ok(());
        }
        if let Some(writer) = self.language_platform_writer.as_ref() {
            return writer(preference);
        }
        Ok(())
    }

    fn show_language_save_error(
        &mut self,
        error: io::Error,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_alert(
            tr!(
                "无法更改界面语言",
                "Couldn't change the interface language"
            ),
            trf!(
                "界面语言未更改。无法保存语言设置：{error}",
                "The interface language wasn't changed. Couldn't save the language setting: {error}",
                error = error,
            ),
            window,
            cx,
        );
        cx.notify();
    }

    fn set_language_preference(
        &mut self,
        preference: language::LanguagePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if preference == self.language_preference {
            return;
        }

        // Ordinary macOS windows keep the app-domain `AppleLanguages` override
        // in sync with the in-app choice through the rollback transaction.
        // Scratch diagnostics bypass platform ownership entirely and write only
        // their private `language.v1`.
        #[cfg(all(target_os = "macos", not(test)))]
        let save_outcome = if self.language_scope.allows_platform_writes() {
            match macos_language::change_preference(preference, || {
                language::save(self.state_dir.as_deref(), preference)
            }) {
                Ok(outcome) => outcome,
                Err(failure) => {
                    if let Some(rollback) = failure.rollback_error() {
                        eprintln!("failed to roll back macOS language override: {rollback}");
                    }
                    match failure {
                        macos_language::ChangeFailure::Snapshot(error)
                        | macos_language::ChangeFailure::OsWrite { error, .. } => {
                            self.show_alert(
                                tr!(
                                    "无法更改界面语言",
                                    "Couldn't change the interface language"
                                ),
                                trf!(
                                    "界面语言未更改。无法写入 macOS 语言偏好：{error}",
                                    "The interface language wasn't changed. Couldn't write the macOS language preference: {error}",
                                    error = error,
                                ),
                                window,
                                cx,
                            );
                        }
                        macos_language::ChangeFailure::StateSave { error, .. } => {
                            self.show_language_save_error(error, window, cx);
                            return;
                        }
                    }
                    return;
                }
            }
        } else {
            match language::save(self.state_dir.as_deref(), preference) {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.show_language_save_error(error, window, cx);
                    return;
                }
            }
        };

        #[cfg(test)]
        let previous = self.language_preference;
        #[cfg(test)]
        let save_outcome = match self.write_platform_language_preference(preference) {
            Ok(()) => match language::save(self.state_dir.as_deref(), preference) {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.show_language_save_error(error, window, cx);
                    return;
                }
            },
            Err(error) => {
                if let Err(rollback) = self.write_platform_language_preference(previous) {
                    eprintln!("failed to roll back platform language override: {rollback}");
                }
                self.show_alert(
                    tr!(
                        "无法更改界面语言",
                        "Couldn't change the interface language"
                    ),
                    trf!(
                        "界面语言未更改。无法写入平台语言偏好：{error}",
                        "The interface language wasn't changed. Couldn't write the platform language preference: {error}",
                        error = error,
                    ),
                    window,
                    cx,
                );
                return;
            }
        };

        #[cfg(all(not(target_os = "macos"), not(test)))]
        let save_outcome = match language::save(self.state_dir.as_deref(), preference) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.show_language_save_error(error, window, cx);
                return;
            }
        };

        match save_outcome {
            language::SaveOutcome::Durable => {}
            language::SaveOutcome::CommittedButUncertain(error) => {
                // `language.v1` was atomically replaced. The failure happened
                // while syncing the parent directory, so keep both the new
                // preference and the override that was written before the file
                // commit. Rolling back would contradict the bytes a restart
                // already reads.
                self.language_preference = preference;
                self.show_alert(
                    tr!(
                        "界面语言已保存，但无法确认写入磁盘",
                        "Interface language saved, but durability couldn't be confirmed"
                    ),
                    trf!(
                        "下一次启动应使用新语言。无法确认设置已安全写入磁盘，若重启后仍是旧语言，请重新选择：{error}",
                        "The next launch should use the new language. Inkling couldn't confirm that the setting reached disk safely; choose it again if a restart still shows the old language: {error}",
                        error = error,
                    ),
                    window,
                    cx,
                );
                cx.notify();
                return;
            }
        }

        self.language_preference = preference;
        cx.notify();
    }

    fn set_theme(&mut self, theme: ThemePreference, window: &mut Window, cx: &mut Context<Self>) {
        self.theme = theme;
        let appearance = apply_theme_preference(theme, cx);
        self.set_effective_appearance(appearance, cx);
        window.refresh();
        self.persist_appearance(theme.label(), window, cx);
        cx.notify();
    }

    fn set_contrast(
        &mut self,
        contrast: ContrastPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.contrast = contrast;
        let high_contrast = contrast.is_high() || system_requests_high_contrast();
        self.high_contrast_ui = high_contrast;
        HIGH_CONTRAST_UI.store(high_contrast, Ordering::Relaxed);
        crate::editor::theme::set_effective_high_contrast(high_contrast);
        self.invalidate_theme_views(cx);
        window.refresh();
        self.persist_appearance(contrast.label(), window, cx);
        cx.notify();
    }

    fn set_motion(
        &mut self,
        motion: MotionPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.motion = motion;
        cx.set_reduce_motion(motion.reduces_motion());
        self.apply_effective_typewriter(window, cx);
        window.refresh();
        self.persist_appearance(motion.label(), window, cx);
        cx.notify();
    }

    fn appearance_settings(&self) -> AppearanceSettings {
        AppearanceSettings {
            theme: self.theme,
            contrast: self.contrast,
            motion: self.motion,
        }
    }

    fn persist_appearance(
        &mut self,
        description: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.appearance_settings();
        let generation = self.theme_io.begin();
        let io = self.theme_io.clone();
        let state_dir = self.state_dir.clone();
        cx.spawn_in(window, async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    let _guard = io.lock();
                    if !io.is_current(generation) {
                        return Ok(());
                    }
                    appearance::save(state_dir.as_deref(), settings)
                })
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    // Rapid preference cycling may leave an earlier save
                    // finishing late. Only the latest choice owns the alert.
                    if !this.theme_io.is_current(generation) {
                        return;
                    }
                    if let Err(error) = saved {
                        this.show_alert(
                            tr!("外观设置未保存", "Appearance setting not saved"),
                            trf!(
                                "外观已设为{description}，但保存设置失败：{error}",
                                "Appearance set to {description}, but the setting could not be saved: {error}",
                                description = description,
                                error = error,
                            ),
                            window,
                            cx,
                        );
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    /// Typewriter mode is a motion effect. The saved preference survives a
    /// reduced-motion period, but the editor only centers the caret while
    /// motion is allowed.
    fn effective_typewriter(&self, cx: &App) -> bool {
        self.typewriter_mode && !cx.reduce_motion()
    }

    fn apply_effective_typewriter(&self, window: &mut Window, cx: &mut Context<Self>) {
        let enabled = self.effective_typewriter(cx);
        for tab in &self.tabs {
            let editor = tab.editor.clone();
            editor.update(cx, |editor, cx| editor.set_typewriter(enabled, window, cx));
        }
    }

    #[cfg(target_os = "macos")]
    fn refresh_system_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.theme != ThemePreference::System {
            return;
        }
        let Some(appearance) = system_appearance::apply_system_appearance() else {
            return;
        };
        self.set_effective_appearance(appearance, cx);
        window.refresh();
    }

    fn set_effective_appearance(&mut self, appearance: WindowAppearance, cx: &mut Context<Self>) {
        let dark = resolved_dark(self.theme, appearance);
        let high_contrast = self.contrast.is_high() || system_requests_high_contrast();
        self.set_effective_theme_preferences(dark, high_contrast, cx);
    }

    fn set_effective_theme_preferences(
        &mut self,
        dark: bool,
        high_contrast: bool,
        cx: &mut Context<Self>,
    ) {
        if self.dark_ui == dark && self.high_contrast_ui == high_contrast {
            return;
        }
        if let Some(tab) = self.active_tab() {
            let editor = tab.editor.clone();
            editor.update(cx, |editor, cx| {
                editor.preserve_viewport_for_appearance_change(cx)
            });
        }
        self.dark_ui = dark;
        self.high_contrast_ui = high_contrast;
        DARK_UI.store(dark, Ordering::Relaxed);
        HIGH_CONTRAST_UI.store(high_contrast, Ordering::Relaxed);
        crate::editor::theme::set_effective_dark(dark);
        crate::editor::theme::set_effective_high_contrast(high_contrast);
        cx.notify();
        self.invalidate_theme_views(cx);
    }

    /// Root repainting updates the shell immediately. Embedded editors,
    /// readers, and tables render through child entities, so notify them when
    /// the resolved appearance changes.
    fn invalidate_theme_views(&self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            tab.editor.update(cx, |_, cx| cx.notify());
        }
        if let Some(reader) = &self.reader {
            reader.entity.update(cx, |_, cx| cx.notify());
        }
        if let Some(table) = &self.table_view {
            table.update(cx, |_, cx| cx.notify());
        }
    }

    fn toggle_focus_mode(&mut self, cx: &mut Context<Self>) {
        self.focus_mode = !self.focus_mode;
        self.persist_session(cx);
        cx.notify();
    }

    fn toggle_typewriter_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.typewriter_mode = !self.typewriter_mode;
        if let Some(tab) = self.active_tab() {
            let editor = tab.editor.clone();
            let enabled = self.effective_typewriter(cx);
            editor.update(cx, |editor, cx| editor.set_typewriter(enabled, window, cx));
            if !self.preferences_visible {
                self.focus_active_editor(window, cx);
            }
        }
        self.persist_session(cx);
        cx.notify();
    }

    fn selection_bytes(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(usize, usize, String)> {
        if self.unsupported_active() {
            return None;
        }
        let text = self.tabs.get(index)?.text(cx);
        let editor = self.tabs[index].editor.clone();
        let mut range = editor_source_selection(&editor, window, cx);
        range.start = range.start.min(text.len());
        range.end = range.end.clamp(range.start, text.len());
        Some((range.start, range.end, text))
    }

    fn markdown_features_available(&self, cx: &App) -> bool {
        !self.unsupported_active()
            && self
                .active_tab()
                .is_some_and(|tab| !tab.is_plain_text() && tab.mode(cx) != Mode::Reading)
    }

    fn update_active_outline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active else { return };
        self.request_open_semantics(index, window, cx);
    }

    fn undo_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let editor = self.tabs[index].editor.clone();
        let reading = self.tabs[index].mode(cx) == Mode::Reading;
        if reading && !editor.read(cx).can_undo() {
            return;
        }
        let reader_anchor = reading
            .then(|| self.capture_reader_anchor(index, cx))
            .flatten();
        if reading {
            // Reading is a presentation surface. Seed the shared editor viewport
            // from the Reader, run the transaction on the exact source, then
            // return to Reading with the same source-line anchor.
            if let Some(anchor) = reader_anchor {
                editor.update(cx, |editor, cx| {
                    editor.restore_viewport_anchor(to_editor_anchor(anchor), cx)
                });
            }
            set_editor_mode_preserving_selection(&editor, Mode::Source, window, cx);
        }
        let changed = editor.update(cx, |editor, cx| editor.undo_command(window, cx));
        if reading {
            set_editor_mode_preserving_selection(&editor, Mode::Reading, window, cx);
        }
        if changed {
            self.update_active_outline(window, cx);
            if reading {
                self.ensure_reader(index, window, cx);
            }
        }
        cx.notify();
    }

    fn redo_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let editor = self.tabs[index].editor.clone();
        let reading = self.tabs[index].mode(cx) == Mode::Reading;
        if reading && !editor.read(cx).can_redo() {
            return;
        }
        let reader_anchor = reading
            .then(|| self.capture_reader_anchor(index, cx))
            .flatten();
        if reading {
            if let Some(anchor) = reader_anchor {
                editor.update(cx, |editor, cx| {
                    editor.restore_viewport_anchor(to_editor_anchor(anchor), cx)
                });
            }
            set_editor_mode_preserving_selection(&editor, Mode::Source, window, cx);
        }
        let changed = editor.update(cx, |editor, cx| editor.redo_command(window, cx));
        if reading {
            set_editor_mode_preserving_selection(&editor, Mode::Reading, window, cx);
        }
        if changed {
            self.update_active_outline(window, cx);
            if reading {
                self.ensure_reader(index, window, cx);
            }
        }
        cx.notify();
    }

    fn wrap_selection(
        &mut self,
        prefix: &str,
        suffix: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = placeholder;
        if !self.markdown_features_available(cx) {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let format = match (prefix, suffix) {
            ("**", "**") => Some(InlineFormat::Bold),
            ("*", "*") => Some(InlineFormat::Italic),
            ("`", "`") => Some(InlineFormat::Code),
            ("~~", "~~") => Some(InlineFormat::Strike),
            _ => None,
        };
        let editor = tab.editor.clone();
        editor.update(cx, |editor, cx| {
            if let Some(format) = format {
                editor.toggle_inline_format(format, window, cx);
            }
        });
        self.update_active_outline(window, cx);
        cx.notify();
    }

    fn prefix_selection(
        &mut self,
        prefix: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let editor = self.tabs[index].editor.clone();
        let text = self.tabs[index].text(cx);
        let mut selection = editor_source_selection(&editor, window, cx);
        selection.start = selection.start.min(text.len());
        selection.end = selection.end.clamp(selection.start, text.len());
        let start = selection.start;
        let end = selection.end;
        let block_start = text[..start].rfind('\n').map_or(0, |offset| offset + 1);
        let block_end = text[end..]
            .find('\n')
            .map_or(text.len(), |offset| end + offset);
        let block = &text[block_start..block_end];
        let replacement = block
            .split('\n')
            .map(|line| format!("{prefix}{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(block_start..block_end, &replacement, window, cx)
        });
        self.update_active_outline(window, cx);
        cx.notify();
    }

    fn insert_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let editor = self.tabs[index].editor.clone();
        let text = self.tabs[index].text(cx);
        let mut selection = editor_source_selection(&editor, window, cx);
        selection.start = selection.start.min(text.len());
        selection.end = selection.end.clamp(selection.start, text.len());
        let label = if selection.is_empty() {
            tr!("链接文字", "Link text").to_owned()
        } else {
            text[selection.clone()].to_owned()
        };
        let replacement = format!("[{label}](https://)");
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(selection, &replacement, window, cx)
        });
        self.update_active_outline(window, cx);
        cx.notify();
    }

    fn insert_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let Some(tab) = self.active_tab() else {
            return;
        };
        if tab.mode(cx) == Mode::Reading {
            return;
        }
        let editor = tab.editor.clone();
        editor.update(cx, |editor, cx| {
            editor.insert_table(1, 2, window, cx);
        });
        self.update_active_outline(window, cx);
        cx.notify();
    }

    fn open_table_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.markdown_features_available(cx) {
            return;
        }
        if self.table_view.is_some() {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let text = self.tabs[index].text(cx);
        let editor = self.tabs[index].editor.clone();
        let offset = editor_source_selection(&editor, window, cx)
            .start
            .min(text.len());
        // The inline Native Rich surface knows which logical cell the caret is
        // in. Short rows pad virtual cells that share one source byte, so this
        // hint is what keeps the panel on the cell the user actually chose.
        let cell_hint = editor.read(cx).active_inline_table_cell_hint();
        match crate::tables::TableView::create_entity(window, cx, &text, offset, cell_hint) {
            Ok(table) => {
                let active_id = self.tabs[index].id;
                let generation = self.table_generation.wrapping_add(1);
                self.table_generation = generation;
                let base_offset = table.read(cx).base_offset();
                let expected_source = table.read(cx).source().to_owned();
                self.table_host = Some(TableHost {
                    generation,
                    tab_id: active_id,
                    base_offset,
                    expected_source,
                });
                self._table_events = Some(cx.subscribe_in(
                    &table,
                    window,
                    move |this, _table, event: &crate::tables::TableEvent, window, cx| {
                        let current_table = this.table_host.as_ref().is_some_and(|host| {
                            host.generation == generation && host.tab_id == active_id
                        });
                        if !current_table {
                            // Effects from a table surface that has already been
                            // dismissed must never affect a newly opened surface.
                            return;
                        }
                        match event {
                            crate::tables::TableEvent::Patch(patch) => {
                                if let Err(error) = this.apply_table_patch(
                                    generation,
                                    active_id,
                                    patch,
                                    window,
                                    cx,
                                ) {
                                    this.clear_table_editor();
                                    this.focus_active_editor(window, cx);
                                    this.show_alert(
                                        tr!("表格内容已在别处修改", "The table was changed elsewhere"),
                                        trf!(
                                            "表格内容已在别处修改，表格编辑器已关闭，本次修改未保存：{error}",
                                            "The table was changed elsewhere. The table editor is closed and this change was not saved: {error}",
                                            error = error,
                                        ),
                                        window,
                                        cx,
                                    );
                                }
                            }
                            crate::tables::TableEvent::Dismiss => {
                                this.clear_table_editor();
                                this.focus_active_editor(window, cx);
                            }
                        }
                    },
                ));
                table.update(cx, |_, cx| cx.notify());
                self.table_view = Some(table);
                cx.notify();
            }
            Err(_) => self.show_alert(
                tr!("无法编辑表格", "Could not edit the table"),
                tr!(
                    "请将光标放在表格内，再打开表格编辑器。",
                    "Place the cursor inside a table, then open the table editor."
                ),
                window,
                cx,
            ),
        }
    }

    fn apply_table_patch(
        &mut self,
        generation: u64,
        tab_id: u64,
        patch: &crate::tables::TablePatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (base_offset, expected_source) = self
            .table_host
            .as_ref()
            .filter(|host| host.generation == generation && host.tab_id == tab_id)
            .map(|host| (host.base_offset, host.expected_source.clone()))
            .ok_or_else(|| {
                tr!(
                    "表格编辑器已失效，请重新打开表格",
                    "The table editor is no longer valid. Reopen the table."
                )
                .to_owned()
            })?;
        let index = self.tab_index(tab_id).ok_or_else(|| {
            tr!(
                "表格所属标签页已经关闭",
                "The tab containing the table was closed"
            )
            .to_owned()
        })?;
        if self.active != Some(index) {
            return Err(tr!(
                "表格所属标签页已不再是当前标签页",
                "The tab containing the table is no longer the active tab"
            )
            .into());
        }
        let text = self.tabs[index].text(cx);
        let updated = checked_table_patch(&text, base_offset, &expected_source, patch)?;
        let editor = self.tabs[index].editor.clone();
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(patch.range.clone(), &patch.replacement, window, cx)
        });
        let actual = self.tabs[index].text(cx);
        if actual != updated {
            return Err(tr!(
                "表格修改未能写入，请重试",
                "The table change could not be written. Try again."
            )
            .into());
        }
        let tab_id = self.tabs[index].id;
        self.anticipate_table_changed(tab_id);
        self.mark_tab_changed(index, window, cx);
        let layout = crate::tables::find_table(&actual, base_offset).map_err(|error| {
            trf!(
                "应用表格修改后无法解析：{error}",
                "Could not parse the table after applying the edit: {error}",
                error = error
            )
        })?;
        if let Some(host) = self
            .table_host
            .as_mut()
            .filter(|host| host.generation == generation && host.tab_id == tab_id)
        {
            host.expected_source = actual[layout.range].to_owned();
        }
        self.update_active_outline(window, cx);
        cx.notify();
        Ok(())
    }

    fn sync_table_source(
        &mut self,
        generation: u64,
        tab_id: u64,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (base_offset, expected_source) = self
            .table_host
            .as_ref()
            .filter(|host| host.generation == generation && host.tab_id == tab_id)
            .map(|host| (host.base_offset, host.expected_source.clone()))
            .ok_or_else(|| {
                tr!(
                    "表格编辑器已失效，请重新打开表格",
                    "The table editor is no longer valid. Reopen the table."
                )
                .to_owned()
            })?;
        let index = self.tab_index(tab_id).ok_or_else(|| {
            tr!(
                "表格所属标签页已经关闭",
                "The tab containing the table was closed"
            )
            .to_owned()
        })?;
        if self.active != Some(index) {
            return Err(tr!(
                "表格所属标签页已不再是当前标签页",
                "The tab containing the table is no longer the active tab"
            )
            .into());
        }
        let text = self.tabs[index].text(cx);
        let layout = crate::tables::find_table(&text, base_offset).map_err(|error| {
            trf!(
                "当前文档无法定位原表格：{error}",
                "Could not locate the original table in this document: {error}",
                error = error
            )
        })?;
        if layout.range.start != base_offset || text[layout.range.clone()] != expected_source {
            return Err(tr!(
                "表格内容已在表格编辑器之外改变",
                "The table changed outside the table editor"
            )
            .into());
        }
        let local = crate::tables::find_table(source, 0).map_err(|error| {
            trf!(
                "无法读取当前表格：{error}",
                "Could not read the current table: {error}",
                error = error
            )
        })?;
        if local.range.start != 0 || local.range.end != source.len() {
            return Err(tr!(
                "当前表格内容不完整，请重新打开表格编辑器",
                "The current table is incomplete. Reopen the table editor."
            )
            .into());
        }
        if source == expected_source {
            return Ok(());
        }
        let editor = self.tabs[index].editor.clone();
        let range = layout.range;
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(range, source, window, cx)
        });
        let actual = self.tabs[index].text(cx);
        let after = crate::tables::find_table(&actual, base_offset).map_err(|error| {
            trf!(
                "同步完整表格后无法解析：{error}",
                "Could not parse the full table after syncing: {error}",
                error = error
            )
        })?;
        if actual[after.range] != *source {
            return Err(tr!(
                "表格修改未能写入，请重试",
                "The table change could not be written. Try again."
            )
            .into());
        }
        let tab_id = self.tabs[index].id;
        self.anticipate_table_changed(tab_id);
        self.mark_tab_changed(index, window, cx);
        if let Some(host) = self
            .table_host
            .as_mut()
            .filter(|host| host.generation == generation && host.tab_id == tab_id)
        {
            host.expected_source = source.to_owned();
        }
        self.update_active_outline(window, cx);
        cx.notify();
        Ok(())
    }

    fn clear_table_editor(&mut self) {
        self.table_view = None;
        self._table_events = None;
        self.table_host = None;
        self.table_generation = self.table_generation.wrapping_add(1);
    }

    fn finish_table_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> TableFinish {
        let Some(table) = self.table_view.clone() else {
            self._table_events = None;
            self.table_host = None;
            return TableFinish::None;
        };
        let Some((generation, tab_id)) = self
            .table_host
            .as_ref()
            .map(|host| (host.generation, host.tab_id))
        else {
            self.clear_table_editor();
            return TableFinish::None;
        };

        // `cx.emit` schedules effects. Consume the closing cell directly and
        // apply it before dropping the subscription or switching the host.
        let patch_result = table.update(cx, |table, cx| table.take_commit_patch(cx));
        let source = table.read(cx).source().to_owned();
        let result = match patch_result {
            Err(error) => Err(error),
            Ok(patch) => {
                let exact = match patch {
                    Some(patch) => self.apply_table_patch(generation, tab_id, &patch, window, cx),
                    None => Ok(()),
                };
                match exact {
                    Ok(()) => self.sync_table_source(generation, tab_id, &source, window, cx),
                    Err(patch_error) => self
                        .sync_table_source(generation, tab_id, &source, window, cx)
                        .map_err(|sync_error| {
                            trf!("保存表格失败：{patch_error}；同步整张表格也失败：{sync_error}", "Could not save the table: {patch_error}; syncing the full table also failed: {sync_error}", patch_error = patch_error, sync_error = sync_error)
                        }),
                }
            }
        };
        match result {
            Ok(()) => {
                self.clear_table_editor();
                self.focus_active_editor(window, cx);
                if let Some(id) = self.active_tab().filter(|tab| tab.dirty).map(|tab| tab.id) {
                    self.schedule_autosave(id, window, cx);
                }
                cx.notify();
                TableFinish::Committed
            }
            Err(error) => {
                table.update(cx, |_, cx| cx.notify());
                self.show_alert(
                    tr!("表格修改未保存", "Table change not saved"),
                    trf!(
                        "{error}。表格仍保持打开，请处理冲突后重试。",
                        "{error} The table is still open; resolve the conflict and try again.",
                        error = error
                    ),
                    window,
                    cx,
                );
                TableFinish::Rejected
            }
        }
    }

    fn close_table_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.finish_table_editor(window, cx);
        cx.notify();
    }

    fn apply_table(
        &mut self,
        op: crate::tables::TableOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_table_at(op, None, window, cx);
    }

    fn apply_table_at(
        &mut self,
        op: crate::tables::TableOp,
        offset: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        let text = self.tabs[index].text(cx);
        let editor = self.tabs[index].editor.clone();
        let offset = offset
            .unwrap_or_else(|| editor_source_selection(&editor, window, cx).start)
            .min(text.len());
        match crate::tables::apply(&text, offset, op) {
            Ok((range, replacement)) => {
                editor.update(cx, |editor, cx| {
                    editor.replace_bytes(range, &replacement, window, cx)
                });
                self.update_active_outline(window, cx);
                cx.notify();
            }
            Err(error) => self.show_alert(
                tr!("表格操作失败", "Table operation failed"),
                format!("{error}"),
                window,
                cx,
            ),
        }
    }

    fn find_reader(&self, cx: &App) -> Option<Entity<crate::reader::Reader>> {
        let tab = self
            .active_tab()
            .filter(|tab| tab.mode(cx) == Mode::Reading)?;
        let host = self
            .reader
            .as_ref()
            .filter(|host| host.tab_id == tab.id && tab.matches_semantic(host.revision, cx))?;
        Some(host.entity.clone())
    }

    fn open_find(&mut self, replace_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        let Some(index) = self.active else { return };
        let reading = self.tabs[index].mode(cx) == Mode::Reading;
        if reading {
            self.ensure_reader(index, window, cx);
        }
        self.quick.visible = false;
        self.quick.ranking = None;
        self.preferences_visible = false;
        self.palette_visible = false;
        self.find.open = true;
        self.find.replace_open = replace_open && !reading;
        let input = if self.find.replace_open {
            &self.replace_input
        } else {
            &self.find_input
        };
        input.update(cx, |input, cx| input.focus(window, cx));
        self.update_find_status(cx);
        cx.notify();
    }

    fn clear_find_marks(&mut self, cx: &mut Context<Self>) {
        self.find.count_task = None;
        self.find.count_generation = self.find.count_generation.wrapping_add(1);
        if let Some(editor) = self.active_tab().map(|tab| tab.editor.clone()) {
            editor.update(cx, |editor, cx| editor.clear_find(cx));
        }
        if let Some(host) = &self.reader {
            host.entity.update(cx, |reader, cx| reader.clear_find(cx));
        }
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_find_marks(cx);
        self.find = FindState::default();
        self.replace_input.update(cx, |input, cx| input.clear(cx));
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    fn update_find_status(&mut self, cx: &mut Context<Self>) {
        if !self.find.open {
            return;
        }
        self.find.count_task = None;
        self.find.count_generation = self.find.count_generation.wrapping_add(1);
        let query = self.find_input.read(cx).content.clone();
        if !query.is_empty()
            && self
                .active_tab()
                .is_some_and(|tab| tab.editor.read(cx).source_len() > 256 * 1024)
        {
            self.clear_find_marks(cx);
            let generation = self.find.count_generation;
            let executor = cx.background_executor().clone();
            self.find.status = Some(tr!("正在查找…", "Finding…").into());
            let finding = self.find.status.clone().expect("finding status");
            self.announce_find(AnnouncementKind::Loading, finding, cx);
            self.find.count_task = Some(cx.spawn(async move |this, cx| {
                executor.timer(Duration::from_millis(60)).await;
                let _ = this.update(cx, |this, cx| {
                    if this.find.open && this.find.count_generation == generation {
                        this.find.count_task = None;
                        this.show_find_count(&query, cx);
                    }
                });
            }));
            cx.notify();
        } else {
            self.show_find_count(&query, cx);
        }
    }

    fn show_find_count(&mut self, query: &str, cx: &mut Context<Self>) {
        if !query.is_empty() && self.show_pending_reading_find(cx) {
            return;
        }
        let count = if let Some(reader) = self.find_reader(cx) {
            reader.update(cx, |reader, cx| reader.update_find_query(query, cx))
        } else if let Some(tab) = self
            .active_tab()
            .filter(|tab| tab.mode(cx) != Mode::Reading)
        {
            let editor = tab.editor.clone();
            editor.update(cx, |editor, cx| editor.update_find_query(query, cx))
        } else {
            0
        };
        let (kind, status): (AnnouncementKind, SharedString) = if query.is_empty() {
            (
                AnnouncementKind::Mode,
                tr!("输入要查找的内容", "Enter the text to find").into(),
            )
        } else if count == 0 {
            (
                AnnouncementKind::Empty,
                trf!("未找到“{query}”", "No matches for “{query}”", query = query).into(),
            )
        } else {
            (
                AnnouncementKind::Results,
                trn!(
                    "{count} 处匹配",
                    "{count} 处匹配",
                    "{count} match",
                    "{count} matches",
                    count = count,
                )
                .into(),
            )
        };
        self.find.status = Some(status.clone());
        self.announce_find(kind, status, cx);
        cx.notify();
    }

    fn show_pending_reading_find(&mut self, cx: &mut Context<Self>) -> bool {
        if self
            .active_tab()
            .is_some_and(|tab| tab.mode(cx) == Mode::Reading)
            && self.find_reader(cx).is_none()
        {
            self.find.status = Some(tr!("正在查找…", "Finding…").into());
            let status = self.find.status.clone().expect("finding status");
            self.announce_find(AnnouncementKind::Loading, status, cx);
            cx.notify();
            return true;
        }
        false
    }

    fn announce_find(
        &mut self,
        kind: AnnouncementKind,
        message: SharedString,
        cx: &mut Context<Self>,
    ) {
        let now = self.find.announcement_now();
        match self.find.announcement_gate.plan(kind, &message, now) {
            None => {}
            Some(AnnouncementPlan::Deliver) => {
                self.find.announcement_generation =
                    self.find.announcement_generation.wrapping_add(1);
                self.find.announcement_task = None;
                self.find
                    .announcement_gate
                    .commit(kind, message.clone(), now);
                self.find.live_status = Some(message);
                cx.notify();
            }
            Some(AnnouncementPlan::Coalesce(delay)) => {
                self.find.announcement_generation =
                    self.find.announcement_generation.wrapping_add(1);
                let generation = self.find.announcement_generation;
                let delivery = now + delay;
                self.find.announcement_task = None;
                let executor = cx.background_executor().clone();
                self.find.announcement_task = Some(cx.spawn(async move |this, cx| {
                    executor.timer(delay).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.find.open && this.find.announcement_generation == generation {
                            this.find.announcement_task = None;
                            this.find
                                .announcement_gate
                                .commit(kind, message.clone(), delivery);
                            this.find.live_status = Some(message);
                            cx.notify();
                        }
                    });
                }));
            }
        }
    }

    fn announce_quick(
        &mut self,
        kind: AnnouncementKind,
        message: SharedString,
        cx: &mut Context<Self>,
    ) {
        let now = self.quick.announcement_now();
        match self.quick.announcement_gate.plan(kind, &message, now) {
            None => {}
            Some(AnnouncementPlan::Deliver) => {
                self.quick.announcement_generation =
                    self.quick.announcement_generation.wrapping_add(1);
                self.quick.announcement_task = None;
                self.quick
                    .announcement_gate
                    .commit(kind, message.clone(), now);
                self.quick.live_message = Some(message);
                cx.notify();
            }
            Some(AnnouncementPlan::Coalesce(delay)) => {
                self.quick.announcement_generation =
                    self.quick.announcement_generation.wrapping_add(1);
                let generation = self.quick.announcement_generation;
                let delivery = now + delay;
                self.quick.announcement_task = None;
                let executor = cx.background_executor().clone();
                self.quick.announcement_task = Some(cx.spawn(async move |this, cx| {
                    executor.timer(delay).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.quick.visible && this.quick.announcement_generation == generation {
                            this.quick.announcement_task = None;
                            this.quick
                                .announcement_gate
                                .commit(kind, message.clone(), delivery);
                            this.quick.live_message = Some(message);
                            cx.notify();
                        }
                    });
                }));
            }
        }
    }

    fn find_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step_find(FindDirection::Next, window, cx);
    }

    fn find_previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step_find(FindDirection::Previous, window, cx);
    }

    fn step_find(&mut self, direction: FindDirection, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.find_input.read(cx).content.clone();
        if !self.find.open || query.is_empty() {
            return;
        }
        if self.show_pending_reading_find(cx) {
            return;
        }
        self.find.count_task = None;
        self.find.count_generation = self.find.count_generation.wrapping_add(1);
        let line = if let Some(reader) = self.find_reader(cx) {
            reader.update(cx, |reader, cx| {
                reader.find_in_direction(&query, direction, cx)
            })
        } else if let Some(tab) = self
            .active_tab()
            .filter(|tab| tab.mode(cx) != Mode::Reading)
        {
            let editor = tab.editor.clone();
            editor.update(cx, |editor, cx| {
                editor.find_in_direction(&query, direction, window, cx)
            })
        } else {
            None
        };
        let (kind, status): (AnnouncementKind, SharedString) = if let Some(line) = line {
            (
                AnnouncementKind::Location,
                trf!("已定位到第 {line} 行", "Moved to line {line}", line = line).into(),
            )
        } else {
            (
                AnnouncementKind::Empty,
                trf!("未找到“{query}”", "No matches for “{query}”", query = query).into(),
            )
        };
        self.find.status = Some(status.clone());
        self.announce_find(kind, status, cx);
        cx.notify();
    }

    fn replace_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.find_input.read(cx).content.clone();
        let replacement = self.replace_input.read(cx).content.clone();
        if query.is_empty() {
            return;
        }
        self.find.count_task = None;
        self.find.count_generation = self.find.count_generation.wrapping_add(1);
        let Some(tab) = self
            .active_tab()
            .filter(|tab| tab.mode(cx) != Mode::Reading)
        else {
            return;
        };
        let editor = tab.editor.clone();
        let count = editor.update(cx, |editor, cx| {
            editor.replace_match(&query, &replacement, false, window, cx)
        });
        let status: SharedString = if count == 0 {
            trf!(
                "“{query}”没有匹配",
                "No matches for “{query}”",
                query = query
            )
            .into()
        } else {
            if count == 1 {
                trf!(
                    "已替换 1 处，可撤销",
                    "Replaced 1 occurrence; undo is available"
                )
            } else {
                trf!(
                    "已替换 {count} 处，可撤销",
                    "Replaced {count} occurrences; undo is available",
                    count = count
                )
            }
            .into()
        };
        self.find.status = Some(status.clone());
        self.announce_find(AnnouncementKind::Mode, status, cx);
        cx.notify();
    }

    fn replace_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.find_input.read(cx).content.clone();
        let replacement = self.replace_input.read(cx).content.clone();
        if query.is_empty() {
            return;
        }
        self.find.count_task = None;
        self.find.count_generation = self.find.count_generation.wrapping_add(1);
        let Some(tab) = self
            .active_tab()
            .filter(|tab| tab.mode(cx) != Mode::Reading)
        else {
            return;
        };
        let editor = tab.editor.clone();
        let count = editor.update(cx, |editor, cx| {
            editor.replace_match(&query, &replacement, true, window, cx)
        });
        let status: SharedString = if count == 0 {
            trf!(
                "“{query}”没有匹配",
                "No matches for “{query}”",
                query = query
            )
            .into()
        } else {
            if count == 1 {
                trf!(
                    "已替换 1 处，可一次撤销",
                    "Replaced 1 occurrence; all changes can be undone together"
                )
            } else {
                trf!(
                    "已替换 {count} 处，可一次撤销",
                    "Replaced {count} occurrences; all changes can be undone together",
                    count = count
                )
            }
            .into()
        };
        self.find.status = Some(status.clone());
        self.announce_find(AnnouncementKind::Mode, status, cx);
        cx.notify();
    }

    fn pick_insert_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.markdown_features_available(cx) {
            return;
        }
        if self.active.is_none() {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr!("插入本地图片", "Insert a local image").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if let Ok(Ok(Some(paths))) = picked {
                        this.import_images(paths, window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn paste_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let crate::editor::ClipboardPaste::Images(sources) =
            crate::editor::classify_clipboard_paste(item)
        else {
            return;
        };
        self.import_pasted_images(sources, window, cx);
    }

    fn toggle_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active else {
            return;
        };
        let Some((start, _, text)) = self.selection_bytes(index, window, cx) else {
            return;
        };
        let line = text[..start].bytes().filter(|byte| *byte == b'\n').count() + 1;
        if !self.tabs[index].bookmarks.remove(&line) {
            self.tabs[index].bookmarks.insert(line);
        }
        cx.notify();
    }

    fn next_bookmark(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active else {
            return;
        };
        let Some((start, _, text)) = self.selection_bytes(index, window, cx) else {
            return;
        };
        let current = text[..start].bytes().filter(|byte| *byte == b'\n').count() + 1;
        let target = if backwards {
            self.tabs[index]
                .bookmarks
                .range(..current)
                .next_back()
                .copied()
                .or_else(|| self.tabs[index].bookmarks.iter().next_back().copied())
        } else {
            self.tabs[index]
                .bookmarks
                .range(current + 1..)
                .next()
                .copied()
                .or_else(|| self.tabs[index].bookmarks.iter().next().copied())
        };
        if let Some(line) = target {
            self.jump_active_to_line(line, window, cx);
        }
    }

    fn new_file_in_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.folder.clone() else {
            self.show_alert(
                tr!("无法新建文件", "Could not create the file"),
                tr!(
                    "请先打开工作区，再新建文件。",
                    "Open a workspace before creating a file."
                ),
                window,
                cx,
            );
            return;
        };
        let picker = cx.prompt_for_new_path(&root, Some(tr!("新笔记.md", "New Note.md")));
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            let selected = match picked {
                Ok(Ok(Some(path))) => Some(path),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(error)) => {
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.show_alert(
                                tr!(
                                    "无法选择新文件位置",
                                    "Could not choose the new file location"
                                ),
                                format!("{error}"),
                                window,
                                cx,
                            )
                        })
                        .ok();
                    });
                    None
                }
            };
            let Some(mut path) = selected else {
                return;
            };
            if path.extension().is_none() {
                path.set_extension("md");
            }
            let Ok(relative) = path.strip_prefix(&root) else {
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| {
                        this.show_alert(
                            tr!("无法新建文件", "Could not create the file"),
                            tr!(
                                "新文件必须位于当前工作区内。",
                                "The new file must be inside the current workspace."
                            ),
                            window,
                            cx,
                        )
                    })
                    .ok();
                });
                return;
            };
            let relative = relative.to_path_buf();
            let create_root = root.clone();
            let result = cx
                .background_spawn(async move { workspace::create_note(&create_root, &relative) })
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| match result {
                    Ok(path) => this.open_path(path, None, window, cx),
                    Err(error) => this.show_alert(
                        tr!("新建文件失败", "Could not create the file"),
                        format!("{error}"),
                        window,
                        cx,
                    ),
                })
                .ok();
            });
        })
        .detach();
    }

    fn new_folder_in_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.folder.clone() else {
            self.show_alert(
                tr!("无法新建文件夹", "Could not create the folder"),
                tr!(
                    "请先打开文件夹，再在工作区新建文件夹。",
                    "Open a workspace before creating a folder."
                ),
                window,
                cx,
            );
            return;
        };
        let picker = cx.prompt_for_new_path(&root, Some(tr!("新建文件夹", "New Folder")));
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            let selected = match picked {
                Ok(Ok(Some(path))) => Some(path),
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(error)) => {
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.show_alert(
                                tr!("无法选择文件夹位置", "Could not choose the folder location"),
                                format!("{error}"),
                                window,
                                cx,
                            )
                        })
                        .ok();
                    });
                    None
                }
            };
            let Some(path) = selected else {
                return;
            };
            let Ok(relative) = path.strip_prefix(&root) else {
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| {
                        this.show_alert(
                            tr!("无法新建文件夹", "Could not create the folder"),
                            tr!(
                                "新文件夹必须位于当前工作区内。",
                                "The new folder must be inside the current workspace."
                            ),
                            window,
                            cx,
                        )
                    })
                    .ok();
                });
                return;
            };
            let relative = relative.to_path_buf();
            let create_root = root.clone();
            let result = cx
                .background_spawn(async move { workspace::create_folder(&create_root, &relative) })
                .await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| match result {
                    Ok(path) if this.folder.as_deref() == Some(&root) => {
                        this.refresh_folder_revealing(path, window, cx);
                    }
                    Ok(_) => {}
                    Err(error) => this.show_alert(
                        tr!("新建文件夹失败", "Could not create the folder"),
                        format!("{error}"),
                        window,
                        cx,
                    ),
                })
                .ok();
            });
        })
        .detach();
    }

    fn rename_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        if self.tabs[index].document.is_none() || self.tabs[index].force_save_as {
            self.save_active_as(window, cx);
            return;
        }
        let Some(path) = self.tabs[index].path().map(Path::to_path_buf) else {
            self.save_active_as(window, cx);
            return;
        };
        let tab_id = self.tabs[index].id;
        let parent = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let suggested = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("笔记.md", "Note.md").into());
        let retained_extension = retained_extension(Some(&path));
        let picker = cx.prompt_for_new_path(&parent, Some(&suggested));
        let workspace_root = self.folder.clone();
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            let mut destination = match picked {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.show_alert(
                                tr!("无法选择新名称", "Could not choose a new name"),
                                format!("{error}"),
                                window,
                                cx,
                            )
                        })
                        .ok();
                    });
                    return;
                }
            };
            if destination == path {
                return;
            }
            if destination.extension().is_none() {
                destination.set_extension(&retained_extension);
            }
            if !rename_stays_in_parent(&path, &destination) {
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| {
                        this.show_alert(
                            tr!("重命名不能更换文件夹", "Rename cannot change folders"),
                            tr!(
                                "重命名只修改文件名。要更换文件夹，请使用“移动当前文件…”。",
                                "Rename only changes the file name. Use Move Current File… to change folders."
                            ),
                            window,
                            cx,
                        );
                    })
                    .ok();
                });
                return;
            }
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.move_open_document(
                        tab_id,
                        &path,
                        &destination,
                        workspace_root.as_deref(),
                        window,
                        cx,
                    );
                })
                .ok();
            });
        })
        .detach();
    }

    fn move_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        let Some(index) = self.active else {
            return;
        };
        if self.tabs[index].document.is_none() || self.tabs[index].force_save_as {
            self.show_alert(
                tr!("无法移动文件", "Could not move the file"),
                tr!(
                    "未保存的恢复副本不能移动原文件；请先“另存为…”。",
                    "An unsaved recovery copy cannot move the original file. Use Save As… first."
                ),
                window,
                cx,
            );
            return;
        }
        let Some(path) = self.tabs[index].path().map(Path::to_path_buf) else {
            return;
        };
        let Some(root) = self.folder.clone() else {
            self.show_alert(
                tr!("无法移动文件", "Could not move the file"),
                tr!(
                    "请先打开工作区，再移动文件。",
                    "Open a workspace before moving a file."
                ),
                window,
                cx,
            );
            return;
        };
        let tab_id = self.tabs[index].id;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("笔记.md", "Note.md").into());
        let retained_extension = retained_extension(Some(&path));
        let picker = cx.prompt_for_new_path(&root, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            let mut destination = match picked {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.show_alert(
                                tr!("无法选择移动位置", "Could not choose the move destination"),
                                format!("{error}"),
                                window,
                                cx,
                            )
                        })
                        .ok();
                    });
                    return;
                }
            };
            if destination.extension().is_none() {
                destination.set_extension(&retained_extension);
            }
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if !path.starts_with(&root) || !destination.starts_with(&root) {
                        this.show_alert(
                            tr!("无法移动文件", "Could not move the file"),
                            tr!("源文件和目标位置都必须在当前工作区内。", "The source and destination must both be inside the current workspace."),
                            window,
                            cx,
                        );
                        return;
                    }
                    this.move_open_document(tab_id, &path, &destination, Some(&root), window, cx);
                })
                .ok();
            });
        })
        .detach();
    }

    fn move_open_document(
        &mut self,
        tab_id: u64,
        source: &Path,
        destination: &Path,
        workspace_root: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source == destination || self.folder.as_deref() != workspace_root {
            return;
        }
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        if self.tabs[index]
            .document
            .as_ref()
            .map(|document| document.path.as_path())
            != Some(source)
        {
            return;
        }
        if let Some(root) =
            workspace_root.filter(|root| source.starts_with(root) && destination.starts_with(root))
        {
            self.move_sidebar_entry(root, source, destination, window, cx);
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        if self.tabs[index].saving {
            self.show_alert(
                tr!("文件仍在保存", "Still saving"),
                tr!(
                    "请等保存完成后再移动或重命名。",
                    "Wait for the save to finish before moving or renaming."
                ),
                window,
                cx,
            );
            return;
        }
        // Stay on the UI thread between the saving check and path update. A
        // delayed autosave can only start after the tab points at its new path.
        let destination = match rename_open_file(source, destination) {
            Ok(path) => path,
            Err(error) => {
                self.show_alert(
                    tr!("无法移动或重命名", "Couldn't move or rename"),
                    error.to_string(),
                    window,
                    cx,
                );
                return;
            }
        };
        let tab = &mut self.tabs[index];
        if let Some(document) = &mut tab.document {
            document.path = destination.clone();
        }
        if let Some(kind) = DocumentKind::from_path(&destination) {
            if tab.document_kind != kind {
                tab.semantics.invalidate();
            }
            tab.document_kind = kind;
        }
        tab.external_reload_generation += 1;
        tab.path_hint = Some(destination.clone());
        tab.editor.update(cx, |editor, cx| {
            editor.set_document_path(Some(destination.clone()), window, cx)
        });
        tab.outline_generation += 1;
        self.request_open_semantics(index, window, cx);
        self.update_title(window);
        self.schedule_recovery_snapshot(window, cx);
        self.persist_session(cx);
        self.warn_after_note_move(source, &destination, window, cx);
        self.refresh_folder(window, cx);
        cx.notify();
    }

    fn warn_after_note_move(
        &mut self,
        source: &Path,
        destination: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((image_folder, changed_parent)) = note_move_image_folder(source, destination)
        else {
            return;
        };
        let detail = if changed_parent {
            trf!(
                "相对链接可能已失效。图片仍在原来的文件夹：\n{path}\n\n请检查从新位置打开的图片和本地链接。",
                "Relative links may no longer work. Images are still in their original folder:\n{path}\n\nCheck images and local links from the new location.",
                path = image_folder.display(),
            )
        } else {
            trf!(
                "已有图片仍使用原来的文件夹：\n{path}\n\n之后插入的图片会保存在与新文件名对应的文件夹中。",
                "Existing images still use their original folder:\n{path}\n\nNew images will be saved in a folder that matches the new file name.",
                path = image_folder.display(),
            )
        };
        self.show_alert(
            tr!("图片仍在原位置", "Images stayed in the original folder"),
            detail,
            window,
            cx,
        );
    }

    fn trash_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsupported_active() {
            return;
        }
        let Some(tab) = self.active_tab() else {
            return;
        };
        if tab.document.is_none() || tab.force_save_as {
            self.show_alert(
                trf!("无法移到{destination}", "Could not move to {destination}", destination = workspace::recycle_destination()),
                trf!(
                    "未保存的恢复副本没有对应的原文件，无法移到{destination}。",
                    "The unsaved recovery copy has no corresponding original file and cannot be moved to the {destination}.",
                    destination = workspace::recycle_destination(),
                ),
                window,
                cx,
            );
            return;
        }
        let Some(path) = tab.path().map(Path::to_path_buf) else {
            return;
        };
        let Some(root) = self.folder.clone() else {
            self.show_alert(
                trf!(
                    "无法移到{destination}",
                    "Could not move to {destination}",
                    destination = workspace::recycle_destination()
                ),
                tr!(
                    "请先打开文件所在的工作区。",
                    "Open the workspace containing this file first."
                ),
                window,
                cx,
            );
            return;
        };
        self.trash_sidebar_entry(root, path, window, cx);
    }

    fn render_find_bar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.find.open {
            return div().into_any_element();
        }
        let replacing = self.find.replace_open
            && self
                .active_tab()
                .is_some_and(|tab| tab.mode(cx) != Mode::Reading);
        // The visible status is never rate-limited. Only the polite live-region
        // text may lag behind rapid query changes.
        let status = self
            .find
            .status
            .clone()
            .unwrap_or_else(|| tr!("输入查找文字", "Enter search text").into());
        let live_status = find_live_announcement(&self.find);
        let field = |id: &'static str, input: Entity<SearchInput>| {
            div()
                .debug_selector(|| id.to_owned())
                .flex_1()
                .flex_basis(px(120.))
                .min_w_0()
                .child(input)
        };
        let close_label = SharedString::from(if replacing {
            tr!("关闭查找和替换", "Close Find and Replace")
        } else {
            tr!("关闭查找", "Close Find")
        });
        div()
            .id("document-find-bar")
            .debug_selector(|| "document-find-bar".to_owned())
            .role(Role::Toolbar)
            .aria_label(tr!("文档查找和替换", "Find and replace in document"))
            .flex()
            .flex_wrap()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap_1()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .flex_1()
                    .flex_basis(px(if replacing { 310. } else { 145. }))
                    .max_w(px(if replacing { 424. } else { 210. }))
                    .min_w_0()
                    .child(field("document-find-field", self.find_input.clone()))
                    .when(replacing, |group| {
                        group.child(field("document-replace-field", self.replace_input.clone()))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .flex_1()
                    .flex_basis(px(if replacing { 250. } else { 160. }))
                    .min_w_0()
                    .child(
                        small_button(
                            "find-previous",
                            tr!("上一个", "Previous"),
                            cx.listener(|this, _, window, cx| this.find_previous(window, cx)),
                        )
                        .debug_selector(|| "find-previous".to_owned())
                        .flex_none(),
                    )
                    .child(
                        small_button(
                            "find-next",
                            tr!("下一个", "Next"),
                            cx.listener(|this, _, window, cx| this.find_next(window, cx)),
                        )
                        .debug_selector(|| "find-next".to_owned())
                        .flex_none(),
                    )
                    .when(replacing, |group| {
                        group
                            .child(
                                small_button(
                                    "replace-one",
                                    tr!("替换", "Replace"),
                                    cx.listener(|this, _, window, cx| {
                                        this.replace_current(window, cx)
                                    }),
                                )
                                .debug_selector(|| "replace-one".to_owned())
                                .flex_none(),
                            )
                            .child(
                                small_button(
                                    "replace-all",
                                    tr!("全部替换", "Replace All"),
                                    cx.listener(|this, _, window, cx| this.replace_all(window, cx)),
                                )
                                .debug_selector(|| "replace-all".to_owned())
                                .flex_none(),
                            )
                    })
                    .child(
                        self.close_button("find-close", close_label, None, cx, Self::close_find)
                            .debug_selector(|| "find-close".to_owned()),
                    )
                    .child(
                        div()
                            .id("document-find-status")
                            .role(Role::Status)
                            .aria_label(status.clone())
                            .debug_selector(|| "document-find-status".to_owned())
                            .flex_1()
                            .flex_basis(px(84.))
                            .min_w_0()
                            .text_color(rgb(ui_muted()))
                            .truncate()
                            .child(status.clone()),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(A11yLiveRegion::new("document-find-live", live_status)),
            )
            .into_any_element()
    }

    fn render_quick_open(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.quick.visible {
            return div().into_any_element();
        }
        let title = match self.quick.mode {
            QuickMode::Files => tr!("快速打开", "Quick Open"),
            QuickMode::Recent => tr!("最近文件", "Recent Files"),
        };
        let query = self.quick_input.read(cx).content.clone();
        let progress = quick_progress(&self.quick, &query);
        let rows = self
            .quick
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let selected = index == self.quick.selection;
                div()
                    .id(SharedString::from(format!("quick-row-{index}")))
                    .debug_selector(move || format!("quick-row-{index}"))
                    .role(Role::Button)
                    .aria_selected(selected)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .h(px(38.))
                    .px_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .bg(rgb(if selected { ui_selection() } else { ui_bg() }))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.quick.selection = index;
                        this.run_quick_selection(window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(ui_ink()))
                            .child(row.label.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(relative(0.4))
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(row.detail.clone()),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let empty = rows.is_empty();
        let announcement = self
            .quick
            .live_message
            .clone()
            .unwrap_or_else(|| quick_live_announcement(&self.quick, &query));
        let top = 58.;
        search_overlay(div().id("quick-open-overlay").absolute().inset_0(), top)
            .child(
                search_overlay_panel("quick-open-panel", window, top, 660., 520.)
                    .role(Role::Group)
                    .track_focus(&self.quick_focus)
                    .focusable()
                    .child(div().flex_none().child(self.quick_input.clone()))
                    .child(
                        div()
                            .px_1()
                            .py_0p5()
                            .flex()
                            .flex_none()
                            .items_center()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(div().flex_1().child(trf!(
                                "{title} · ↑↓ 选择 · Enter 打开 · Esc 关闭",
                                "{title} · ↑↓ Select · Enter Open · Esc Close",
                                title = title
                            )))
                            .when_some(progress.filter(|_| !empty), |bar, label| bar.child(label)),
                    )
                    .child(
                        div()
                            .id("quick-results")
                            .role(Role::List)
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.quick.scroll)
                            .children(rows),
                    )
                    .when(empty, |panel| {
                        panel.child(div().px_3().py_7().text_color(rgb(ui_muted())).child(
                            if let Some(label) = progress {
                                label
                            } else if self.quick.mode == QuickMode::Files
                                && query.trim_start().starts_with('#')
                            {
                                tr!(
                                    "当前文档中没有匹配的标题",
                                    "No matching headings in this document"
                                )
                            } else {
                                tr!(
                                    "没有匹配的 Markdown 或纯文本文件",
                                    "No matching Markdown or plain text files"
                                )
                            },
                        ))
                    }),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(A11yLiveRegion::new("quick-open-live", announcement)),
            )
            .into_any_element()
    }

    fn render_image_preview(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(preview) = self.current_image_preview(cx) else {
            return div().into_any_element();
        };
        let source = preview.current().source.to_owned();
        let target = preview.target.is_some();
        let has_previous = preview.previous_index().is_some();
        let has_next = preview.next_index().is_some();
        let count = (preview.len() > 1).then(|| {
            trf!(
                "第 {index} / {total} 张",
                "Image {index} of {total}",
                index = preview.index + 1,
                total = preview.len()
            )
        });
        let image = preview.media.as_ref().map(|media| {
            (
                image_preview::fitted_image_size(window.viewport_size(), media.width, media.height),
                media.image.clone(),
            )
        });
        let has_image = image.is_some();
        div()
            .id("image-preview-overlay")
            .role(Role::Dialog)
            .aria_label(tr!("图片预览", "Image Preview"))
            .track_focus(&self.image_preview_focus)
            .focusable()
            .tab_stop(true)
            .key_context("ImagePreview")
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                this.close_image_preview(window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousImage, window, cx| {
                this.step_image_preview(-1, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &NextImage, window, cx| {
                    this.step_image_preview(1, window, cx)
                }),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .flex()
            .flex_col()
            .bg(rgb(ui_bg()))
            .child(
                div()
                    .id("image-preview-toolbar")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(image_preview::TOOLBAR_HEIGHT))
                    .px_3()
                    .when(cfg!(target_os = "macos"), |bar| {
                        bar.pl(px(MACOS_TITLEBAR_SIDE_INSET))
                    })
                    .border_b_1()
                    .border_color(rgb(ui_border()))
                    .child(
                        header::titlebar_drag_area(
                            div()
                                .id("image-preview-title-drag-area")
                                .debug_selector(|| "image-preview-title-drag-area".to_owned())
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .items_center()
                                .gap_2(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .child(source),
                        )
                        .when_some(count, |area, count| {
                            area.child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.))
                                    .text_color(rgb(ui_muted()))
                                    .child(count),
                            )
                        }),
                    )
                    .when(target, |bar| {
                        bar.child(
                            small_button(
                                "image-preview-properties",
                                tr!("图片属性", "Image Properties"),
                                cx.listener(|this, _, window, cx| {
                                    this.edit_preview_image_properties(window, cx)
                                }),
                            )
                            .debug_selector(|| "image-preview-properties".to_owned()),
                        )
                    })
                    .child(
                        self.close_button(
                            "image-preview-close",
                            tr!("关闭图片预览", "Close Image Preview").into(),
                            None,
                            cx,
                            Self::close_image_preview,
                        )
                        .debug_selector(|| "image-preview-close".to_owned()),
                    ),
            )
            .child(
                div()
                    .id("image-preview-content")
                    .debug_selector(|| "image-preview-content".to_owned())
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .p(px(image_preview::CONTENT_PADDING))
                    .justify_center()
                    .items_center()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_image_preview(window, cx)),
                    )
                    .when_some(image, |stage, (image_size, image)| {
                        stage.child(
                            img(ImageSource::Render(image))
                                .debug_selector(|| "image-preview-image".to_owned())
                                .w(image_size.width)
                                .h(image_size.height)
                                .flex_none()
                                .object_fit(ObjectFit::Contain),
                        )
                    })
                    .when(!has_image, |stage| {
                        stage.child(
                            div()
                                .debug_selector(|| "image-preview-status".to_owned())
                                .max_w(px(260.))
                                .py_7()
                                .px_3()
                                .text_center()
                                .text_size(px(12.))
                                .text_color(rgb(ui_muted()))
                                .child(if preview.load_error {
                                    tr!("图片加载失败，请确认图片文件仍然存在。", "The image failed to load. Check that the image file still exists.")
                                } else {
                                    tr!("正在加载图片…", "Loading image…")
                                }),
                        )
                    })
                    .when(has_previous, |stage| {
                        stage.child(image_preview::nav_button(
                            true,
                            cx.listener(|this, _, window, cx| {
                                this.step_image_preview(-1, window, cx);
                                cx.stop_propagation();
                            }),
                        ))
                    })
                    .when(has_next, |stage| {
                        stage.child(image_preview::nav_button(
                            false,
                            cx.listener(|this, _, window, cx| {
                                this.step_image_preview(1, window, cx);
                                cx.stop_propagation();
                            }),
                        ))
                    }),
            )
            .into_any_element()
    }

    fn render_image_editor(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(image) = self.image_editor.as_ref() else {
            return div().into_any_element();
        };
        div()
            .id("image-editor-overlay")
            .role(Role::Dialog)
            .aria_label(tr!("图片属性", "Image Properties"))
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .items_center()
            .p_4()
            .bg(ui_scrim())
            .occlude()
            .child(
                image.placement.wrap(
                    div()
                        .id("image-editor-panel")
                        .debug_selector(|| "image-editor-panel".to_owned())
                        .w_full()
                        .max_w(px(560.))
                        .max_h(relative(1.))
                        .min_w_0()
                        .overflow_hidden()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_bg()))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .debug_selector(|| "image-editor-header".to_owned())
                                .flex()
                                .flex_none()
                                .items_center()
                                .px_3()
                                .child(
                                    image.placement.handle(
                                        div()
                                            .id("image-editor-drag-handle")
                                            .debug_selector(|| {
                                                "image-editor-drag-handle".to_owned()
                                            })
                                            .flex_1()
                                            .py_2()
                                            .text_size(px(14.))
                                            .child(tr!("图片属性", "Image Properties")),
                                    ),
                                )
                                .child(small_button(
                                    "image-close",
                                    tr!("取消", "Cancel"),
                                    cx.listener(|this, _, window, cx| {
                                        this.close_image_editor(window, cx)
                                    }),
                                )),
                        )
                        .child(self.render_image_editor_body(image, cx))
                        .child(
                            div()
                                .debug_selector(|| "image-editor-footer".to_owned())
                                .flex()
                                .flex_none()
                                .flex_wrap()
                                .justify_end()
                                .gap_2()
                                .px_3()
                                .py_2()
                                .child(small_button(
                                    "image-reset-width",
                                    tr!("恢复原始宽度", "Restore Original Width"),
                                    cx.listener(|this, _, window, cx| {
                                        this.image_width_input.update(cx, |input, cx| {
                                            input.clear(cx);
                                            input.focus(window, cx);
                                        });
                                    }),
                                ))
                                .child(small_button(
                                    "image-apply",
                                    tr!("完成", "Done"),
                                    cx.listener(|this, _, window, cx| {
                                        this.apply_image_properties(window, cx)
                                    }),
                                )),
                        ),
                    px(0.),
                ),
            )
            .into_any_element()
    }

    fn render_image_editor_body(
        &self,
        image: &ImageEditorState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let presets = [
            ("image-width-25", "25%", 0.25),
            ("image-width-50", "50%", 0.5),
            ("image-width-75", "75%", 0.75),
            ("image-width-100", "100%", 1.),
        ];
        div()
            .id("image-editor-scroll")
            .debug_selector(|| "image-editor-scroll".to_owned())
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex_none()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .pb_2()
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(ui_muted()))
                            .truncate()
                            .child(image.target.destination.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(ui_muted()))
                            .child(tr!("替代文本", "Alt text")),
                    )
                    .child(self.image_alt_input.clone())
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(ui_muted()))
                            .child(tr!("显示宽度（px，16–4096；留空则恢复原始宽度）", "Display width (px, 16–4096; leave empty to restore the original width)")),
                    )
                    .child(self.image_width_input.clone())
                    .when(image.invalid_width, |form| {
                        form.child(
                            div()
                                .id("image-width-error")
                                .role(Role::Status)
                                .text_size(px(11.))
                                .text_color(rgb(ui_shell().danger))
                                .child(tr!("请输入 16–4096 之间的整数，或留空。", "Enter an integer from 16 to 4096, or leave it empty.")),
                        )
                    })
                    .child(
                        div()
                            .debug_selector(|| "image-width-presets".to_owned())
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(ui_muted()))
                                    .child(tr!("常用宽度", "Presets")),
                            )
                            .children(presets.into_iter().map(|(id, label, fraction)| {
                                self.image_width_preset(id, label, fraction, cx)
                                    .into_any_element()
                            })),
                    ),
            )
    }

    fn image_width_preset(
        &self,
        id: &'static str,
        label: &'static str,
        fraction: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let width = (self.writing.content_width * fraction)
            .round()
            .clamp(16., 4096.) as u32;
        small_button(
            id,
            label,
            cx.listener(move |this, _, window, cx| {
                this.image_width_input.update(cx, |input, cx| {
                    input.set_content(&width.to_string(), cx);
                    input.focus(window, cx);
                });
            }),
        )
    }

    #[cfg(test)]
    fn startup_restore_label(&self) -> &'static str {
        match self.workspace_preferences.restore_startup {
            RestoreStartup::WorkspaceAndTabs => tr!("工作区与标签页", "Workspace and tabs"),
            RestoreStartup::Workspace => tr!("仅工作区", "Workspace only"),
            RestoreStartup::None => tr!("不恢复", "Don't restore"),
        }
    }

    #[cfg(test)]
    fn cycle_startup_restore(&mut self) {
        self.workspace_preferences.restore_startup =
            match self.workspace_preferences.restore_startup {
                RestoreStartup::WorkspaceAndTabs => RestoreStartup::Workspace,
                RestoreStartup::Workspace => RestoreStartup::None,
                RestoreStartup::None => RestoreStartup::WorkspaceAndTabs,
            };
    }

    fn render_preferences_overlay(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.preferences_visible {
            return div().into_any_element();
        }
        self.preferences_tab_order.borrow_mut().clear();
        let shortcuts = self.preferences_shortcuts_visible;
        let title = if shortcuts {
            tr!("键盘快捷键", "Keyboard Shortcuts")
        } else {
            tr!("设置", "Settings")
        };
        let close_label = SharedString::from(if shortcuts {
            tr!("关闭快捷键", "Close Shortcuts")
        } else {
            tr!("关闭设置", "Close Settings")
        });
        let close_focus = self.preference_focus_handle(cx, format!("{:?}", "preferences-close"));
        header::window_overlay("preferences-overlay")
            .role(Role::Dialog)
            .aria_label(title)
            .track_focus(&self.preferences_focus)
            .focusable()
            .key_context("Preferences")
            .on_action(
                cx.listener(|this, _: &CloseOverlay, window, cx| {
                    this.close_preferences(window, cx)
                }),
            )
            .flex()
            .items_center()
            .justify_center()
            .p(px(30.))
            .bg(ui_scrim())
            .child(
                self.preferences_placement.wrap(
                    div()
                        .id("preferences-panel")
                        .debug_selector(|| "preferences-panel".to_owned())
                        .w_full()
                        .max_w(px(520.))
                        .max_h(relative(1.))
                        .when(shortcuts, |panel| panel.h(px(460.)))
                        .overflow_hidden()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_bg()))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .child(
                            div()
                                .debug_selector(|| "preferences-header".to_owned())
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_2()
                                .px_4()
                                .border_b_1()
                                .border_color(rgb(ui_border()))
                                .when(shortcuts, |header| {
                                    header.child(
                                        self.preference_control(cx, "preferences-back")
                                            .debug_selector(|| "preferences-back".to_owned())
                                            .px_2()
                                            .aria_label(tr!("返回设置", "Back to Settings"))
                                            .child(tr!("‹ 返回", "‹ Back"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.show_preference_shortcuts(false, window, cx)
                                            })),
                                    )
                                })
                                .child(
                                    self.preferences_placement.handle(
                                        div()
                                            .id("preferences-drag-handle")
                                            .debug_selector(|| "preferences-drag-handle".to_owned())
                                            .flex_1()
                                            .min_w_0()
                                            .py_3()
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(title),
                                    ),
                                )
                                .child(
                                    self.close_button(
                                        "preferences-close",
                                        close_label,
                                        Some(&close_focus.handle),
                                        cx,
                                        Self::close_preferences,
                                    )
                                    .debug_selector(|| "preferences-close".to_owned()),
                                ),
                        )
                        .child(if shortcuts {
                            self.render_preference_shortcuts()
                        } else {
                            self.render_preferences_contents(cx)
                        }),
                    px(header::editor_header_height()),
                ),
            )
            .into_any_element()
    }

    fn show_preference_shortcuts(
        &mut self,
        visible: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preferences_shortcuts_visible = visible;
        window.focus(&self.preferences_focus, cx);
        cx.notify();
    }

    fn render_preferences_contents(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .id("preferences-contents")
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.preferences_scroll)
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(Self::preference_group(
                tr!("通用", "General"),
                div()
                    .child(self.render_preference_choices(
                        tr!("界面语言", "Interface language"),
                        &[
                            (
                                language::LanguagePreference::System.label(),
                                self.language_preference == language::LanguagePreference::System,
                                "language-system",
                            ),
                            (
                                language::LanguagePreference::ZhHans.label(),
                                self.language_preference == language::LanguagePreference::ZhHans,
                                "language-zh-hans",
                            ),
                            (
                                language::LanguagePreference::En.label(),
                                self.language_preference == language::LanguagePreference::En,
                                "language-en",
                            ),
                        ],
                        cx,
                    ))
                    .child(
                        div()
                            .px_3()
                            .pb_2()
                            .text_size(px(12.))
                            .text_color(rgb(ui_muted()))
                            .child(language_help_text()),
                    ),
            ))
            .child(Self::preference_group(
                tr!("外观", "Appearance"),
                div()
                    .child(self.render_preference_choices(
                        tr!("主题", "Theme"),
                        &[
                            (
                                tr!("跟随系统", "System"),
                                self.theme == ThemePreference::System,
                                "theme-system",
                            ),
                            (tr!("浅色", "Light"), self.theme == ThemePreference::Light, "theme-light"),
                            (tr!("深色", "Dark"), self.theme == ThemePreference::Dark, "theme-dark"),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_choices(
                        tr!("对比度", "Contrast"),
                        &[
                            (
                                ContrastPreference::Normal.label(),
                                self.contrast == ContrastPreference::Normal,
                                "contrast-normal",
                            ),
                            (
                                ContrastPreference::High.label(),
                                self.contrast == ContrastPreference::High,
                                "contrast-high",
                            ),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_choices(
                        tr!("动态效果", "Motion"),
                        &[
                            (
                                MotionPreference::Full.label(),
                                self.motion == MotionPreference::Full,
                                "motion-full",
                            ),
                            (
                                MotionPreference::Reduced.label(),
                                self.motion == MotionPreference::Reduced,
                                "motion-reduced",
                            ),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_choices(
                        tr!("正文字体", "Body Font"),
                        &[
                            (
                                tr!("系统", "System"),
                                self.writing.font == preferences::FontPreference::System,
                                "font-system",
                            ),
                            (
                                tr!("衬线", "Serif"),
                                self.writing.font == preferences::FontPreference::Serif,
                                "font-serif",
                            ),
                            (
                                tr!("等宽", "Monospace"),
                                self.writing.font == preferences::FontPreference::Mono,
                                "font-mono",
                            ),
                        ],
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_stepper(
                        tr!("正文字号", "Font Size"),
                        SharedString::from(format!("{:.0} px", self.writing.font_size)),
                        1.,
                        ["pref-font-smaller", "pref-font-larger"],
                        Self::change_typography_size,
                        cx,
                    ))
                    .child(Self::preference_divider())
                    .child(self.render_preference_stepper(
                        tr!("正文宽度", "Content Width"),
                        SharedString::from(format!("{:.0} px", self.writing.content_width)),
                        80.,
                        ["pref-width-narrower", "pref-width-wider"],
                        Self::change_typography_width,
                        cx,
                    )),
            ))
            .child(Self::preference_group(
                tr!("启动", "Startup"),
                div()
                    .child(self.render_preference_choices(
                        tr!("恢复上次会话", "Restore previous session"),
                        &[
                            (
                                tr!("不恢复", "Don't restore"),
                                self.workspace_preferences.restore_startup == RestoreStartup::None,
                                "restore-none",
                            ),
                            (
                                tr!("仅工作区", "Workspace only"),
                                self.workspace_preferences.restore_startup
                                    == RestoreStartup::Workspace,
                                "restore-workspace",
                            ),
                            (
                                tr!("工作区与标签页", "Workspace and tabs"),
                                self.workspace_preferences.restore_startup
                                    == RestoreStartup::WorkspaceAndTabs,
                                "restore-all",
                            ),
                        ],
                        cx,
                    ))
                    .child(
                        div()
                            .debug_selector(|| "preferences-restore-help".to_owned())
                            .px_3()
                            .pb_2()
                            .text_size(px(12.))
                            .text_color(rgb(ui_muted()))
                            .child(match self.workspace_preferences.restore_startup {
                                RestoreStartup::None => tr!("从空白窗口启动。未保存的内容仍会恢复。", "Start with an empty window. Unsaved content is still restored."),
                                RestoreStartup::Workspace => {
                                    tr!("打开上次的工作区。未保存的内容仍会恢复。", "Open the last workspace. Unsaved content is still restored.")
                                }
                                RestoreStartup::WorkspaceAndTabs => {
                                    tr!("恢复工作区、标签页，以及专注模式与打字机模式。未保存的内容仍会恢复。", "Restore the workspace, tabs, focus mode, and typewriter mode. Unsaved content is still restored.")
                                }
                            }),
                    ),
            ))
            .child(Self::preference_group(
                tr!("快捷键", "Shortcuts"),
                Self::preference_row(
                    tr!("命令面板", "Command Palette"),
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Self::preference_keycap(Command::CommandPalette.shortcut()))
                        .child(
                            self.preference_control(cx, "preferences-shortcuts-open")
                                .debug_selector(|| "preferences-shortcuts-open".to_owned())
                                .px_2()
                                .border_color(rgb(ui_border()))
                                .aria_label(tr!("查看快捷键", "View Shortcuts"))
                                .child(tr!("查看快捷键", "View Shortcuts"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_preference_shortcuts(true, window, cx)
                                })),
                        ),
                ),
            ))
            .children(self.render_update_preferences(cx))
            .into_any_element()
    }

    fn preference_group(title: &'static str, rows: impl IntoElement) -> gpui::Stateful<gpui::Div> {
        div()
            .id(title)
            .role(Role::Group)
            .aria_label(title)
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .pl_1()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(ui_muted()))
                    .child(title),
            )
            .child(
                div()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(ui_border()))
                    .child(rows),
            )
    }

    fn preference_divider() -> gpui::Div {
        div().mx_3().h(px(1.)).bg(rgb(ui_border()))
    }

    fn preference_row(label: impl Into<SharedString>, control: impl IntoElement) -> gpui::Div {
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .min_h(px(38.))
            .px_3()
            .py_1()
            .child(div().min_w_0().child(label.into()))
            .child(div().ml_auto().min_w_0().child(control))
    }

    fn close_button(
        &self,
        id: impl Into<ElementId>,
        label: SharedString,
        focus_handle: Option<&FocusHandle>,
        cx: &mut Context<Self>,
        close: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) -> gpui::Stateful<gpui::Div> {
        let tooltip = label.clone();
        let button = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(26.))
            .h(px(26.))
            .rounded(px(5.))
            .border_1()
            .border_color(rgba(0))
            .cursor_pointer()
            .hover(|button| button.bg(rgb(ui_panel_hover())))
            .focus_visible(|button| {
                button
                    .bg(rgb(ui_panel_hover()))
                    .border_color(rgb(ui_accent()))
            });
        let button = if let Some(focus_handle) = focus_handle {
            button.track_focus(focus_handle)
        } else {
            button
        };
        button
            .tooltip(move |_, cx| {
                cx.new(|_| header::HeaderTooltip {
                    label: tooltip.clone(),
                })
                .into()
            })
            .on_click(cx.listener(move |this, _, window, cx| close(this, window, cx)))
            .child(close_icon())
    }

    fn preference_focus_handle(&self, cx: &mut Context<Self>, key: String) -> PreferenceFocus {
        let focus = self
            .preferences_focus_handles
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| PreferenceFocus {
                handle: cx.focus_handle(),
                bounds: Rc::default(),
            })
            .clone();
        focus.bounds.set(None);
        self.preferences_tab_order.borrow_mut().push(focus.clone());
        focus
    }

    fn preference_control(
        &self,
        cx: &mut Context<Self>,
        id: impl Into<ElementId> + std::fmt::Debug,
    ) -> gpui::Stateful<gpui::Div> {
        let key = format!("{id:?}");
        let element_id = id.into();
        let focus = self.preference_focus_handle(cx, key);
        div()
            .id(element_id)
            .role(Role::Button)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .min_h(px(26.))
            .rounded(px(5.))
            .border_1()
            .border_color(rgba(0))
            .cursor_pointer()
            .focusable()
            .tab_stop(true)
            .track_focus(&focus.handle)
            .text_size(px(12.))
            .text_color(rgb(ui_muted()))
            .hover(|button| button.bg(rgb(ui_panel_hover())))
            .focus_visible(|button| button.border_color(rgb(ui_accent())))
            .child(
                canvas(
                    move |bounds, _, _| focus.bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
    }

    fn preference_keycap(keys: String) -> gpui::Div {
        div()
            .flex_none()
            .rounded(px(4.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .px_1p5()
            .text_size(px(12.))
            .text_color(rgb(ui_muted()))
            .child(keys)
    }

    fn render_preference_shortcuts(&self) -> gpui::AnyElement {
        let mut groups = Vec::<(_, Vec<_>)>::new();
        for &command in Command::ALL {
            let keys = command.shortcut();
            if keys.is_empty() {
                continue;
            }
            let group = command.group();
            let entry = (command.label(), keys);
            if let Some((_, commands)) = groups.iter_mut().find(|(item, _)| *item == group) {
                commands.push(entry);
            } else {
                groups.push((group, vec![entry]));
            }
        }
        div()
            .id("preferences-shortcuts-contents")
            .debug_selector(|| "preferences-shortcuts-contents".to_owned())
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .children(groups.into_iter().map(|(group, commands)| {
                Self::preference_group(
                    group.label(),
                    div().children(commands.into_iter().enumerate().map(
                        |(index, (label, keys))| {
                            div()
                                .when(index > 0, |group| group.child(Self::preference_divider()))
                                .child(Self::preference_row(label, Self::preference_keycap(keys)))
                        },
                    )),
                )
            }))
            .into_any_element()
    }

    fn render_preference_choices(
        &self,
        label: &'static str,
        options: &[(&'static str, bool, &'static str)],
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let option_count = options.len();
        Self::preference_row(
            label,
            div()
                .id(label)
                .role(Role::RadioGroup)
                .aria_label(label)
                .flex()
                .flex_wrap()
                .justify_end()
                .gap(px(2.))
                .rounded(px(7.))
                .border_1()
                .border_color(rgb(ui_border()))
                .bg(rgb(ui_panel()))
                .p(px(2.))
                .children(options.iter().copied().enumerate().map(
                    |(index, (option, selected, value))| {
                        self.preference_control(cx, SharedString::from(format!("pref-{value}")))
                            .debug_selector(move || format!("pref-{value}"))
                            .px_2()
                            .role(Role::RadioButton)
                            .aria_label(option)
                            .aria_toggled(if selected {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .aria_position_in_set(index + 1)
                            .aria_size_of_set(option_count)
                            .when(selected, |button| {
                                button
                                    .bg(rgb(ui_mode_selected_bg()))
                                    .text_color(rgb(ui_accent()))
                                    .font_weight(FontWeight::MEDIUM)
                            })
                            .child(option)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_preference(value, window, cx)
                            }))
                    },
                )),
        )
    }

    fn render_preference_stepper(
        &self,
        label: &'static str,
        value: SharedString,
        step: f32,
        button_ids: [&'static str; 2],
        change: fn(&mut Self, f32, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let buttons = [
            (-step, "−", tr!("减小", "Decrease")),
            (step, "+", tr!("增大", "Increase")),
        ];
        Self::preference_row(
            label,
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(ui_muted()))
                        .child(value),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(2.))
                        .rounded(px(7.))
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_panel()))
                        .p(px(2.))
                        .children(button_ids.into_iter().zip(buttons).map(
                            |(id, (delta, symbol, action))| {
                                self.preference_control(cx, id)
                                    .w(px(28.))
                                    .aria_label(SharedString::from(trf!(
                                        "{action}{label}",
                                        "{action} {label}",
                                        action = action,
                                        label = label,
                                    )))
                                    .child(symbol)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        change(this, delta, window, cx)
                                    }))
                            },
                        )),
                ),
        )
    }

    fn choose_preference(
        &mut self,
        value: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match value {
            "update-automatic-on" | "update-automatic-off" => {
                self.choose_update_preference(value, window, cx);
            }
            "language-system" => {
                self.set_language_preference(language::LanguagePreference::System, window, cx)
            }
            "language-zh-hans" => {
                self.set_language_preference(language::LanguagePreference::ZhHans, window, cx)
            }
            "language-en" => {
                self.set_language_preference(language::LanguagePreference::En, window, cx)
            }
            "theme-system" => self.set_theme(ThemePreference::System, window, cx),
            "theme-light" => self.set_theme(ThemePreference::Light, window, cx),
            "theme-dark" => self.set_theme(ThemePreference::Dark, window, cx),
            "contrast-normal" => self.set_contrast(ContrastPreference::Normal, window, cx),
            "contrast-high" => self.set_contrast(ContrastPreference::High, window, cx),
            "motion-full" => self.set_motion(MotionPreference::Full, window, cx),
            "motion-reduced" => self.set_motion(MotionPreference::Reduced, window, cx),
            "font-system" => {
                self.writing.font = preferences::FontPreference::System;
                self.apply_writing_preferences(window, cx);
            }
            "font-serif" => {
                self.writing.font = preferences::FontPreference::Serif;
                self.apply_writing_preferences(window, cx);
            }
            "font-mono" => {
                self.writing.font = preferences::FontPreference::Mono;
                self.apply_writing_preferences(window, cx);
            }
            "restore-none" => {
                self.workspace_preferences.restore_startup = RestoreStartup::None;
                self.persist_workspace_preferences_with_feedback(window, cx);
                cx.notify();
            }
            "restore-workspace" => {
                self.workspace_preferences.restore_startup = RestoreStartup::Workspace;
                self.persist_workspace_preferences_with_feedback(window, cx);
                self.persist_session(cx);
                cx.notify();
            }
            "restore-all" => {
                self.workspace_preferences.restore_startup = RestoreStartup::WorkspaceAndTabs;
                self.persist_workspace_preferences_with_feedback(window, cx);
                self.persist_session(cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn render_command_palette(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.palette_visible {
            return div().into_any_element();
        }
        let query = self.search_input.read(cx).content.clone();
        let commands = self.palette_commands(&query, cx);
        let rows = commands
            .iter()
            .copied()
            .enumerate()
            .map(|(index, command)| {
                let selected = index == self.palette_selection;
                div()
                    .id(SharedString::from(format!("palette-{index}")))
                    .role(Role::Button)
                    .aria_selected(selected)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .h(px(32.))
                    .px_2()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(rgb(ui_selection())))
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.palette_visible = false;
                        this.search_input.update(cx, |input, cx| {
                            input.clear(cx);
                            input.set_labels(
                                tr!("输入命令…", "Type a command…"),
                                tr!("命令面板搜索", "Command palette search"),
                                cx,
                            );
                        });
                        this.run_command(command, window, cx);
                    }))
                    .child(
                        div()
                            .flex_none()
                            .w(px(84.))
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(command.group().label()),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(command.label()))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(command.shortcut()),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let empty = rows.is_empty();
        let top = 74.;
        search_overlay(header::window_overlay("command-palette-overlay"), top)
            .child(
                search_overlay_panel("command-palette-panel", window, top, 580., 470.)
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                        this.close_command_palette(window, cx);
                    }))
                    .child(div().flex_none().child(self.search_input.clone()))
                    .child(
                        div()
                            .flex_none()
                            .px_1()
                            .py_0p5()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .child(trf!(
                                "↑↓ 选择 · ↵ 执行 · Esc 关闭 · {selected}/{total}",
                                "↑↓ Select · ↵ Run · Esc Close · {selected}/{total}",
                                selected =
                                    self.palette_selection.saturating_add(1).min(commands.len()),
                                total = commands.len(),
                            )),
                    )
                    .child(
                        div()
                            .id("palette-results")
                            .role(Role::List)
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.palette_scroll)
                            .children(rows),
                    )
                    .when(empty, |palette| {
                        palette.child(
                            div()
                                .px_3()
                                .py_6()
                                .text_color(rgb(ui_muted()))
                                .child(tr!("没有匹配的命令", "No matching commands")),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active;
        div()
            .id("tabs-row")
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(header::second_row_height()))
            .pl(px(8.))
            .pr(px(8.))
            .border_b_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .when(!self.sidebar_visible, |row| {
                row.child(self.render_sidebar_window_toggle(cx))
            })
            .child(
                div()
                    .id("tabs")
                    .role(Role::TabList)
                    .aria_label(tr!("打开的文档", "Open Documents"))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(2.))
                    .h_full()
                    .overflow_x_scroll()
                    .children(self.tabs.iter().enumerate().map(|(index, tab)| {
                        let id = tab.id;
                        let title = tab.title();
                        // Omit the tooltip builder while the menu is open so GPUI
                        // clears any visible tooltip and cancels a pending one.
                        let tooltip_path = tab.path().filter(|_| self.sidebar_menu.is_none());
                        let close_label = SharedString::from(trf!(
                            "关闭标签页：{title}",
                            "Close tab: {title}",
                            title = title.clone()
                        ));
                        let close_tooltip = close_label.clone();
                        let path_tooltip = tooltip_path.map(|path| {
                            let relative = self
                                .folder
                                .as_deref()
                                .and_then(|root| path.strip_prefix(root).ok())
                                .unwrap_or(path);
                            SharedString::from(relative.to_string_lossy().into_owned())
                        });
                        let dirty = tab.dirty;
                        let is_active = active == Some(index);
                        div()
                            .id(SharedString::from(format!("tab-{id}")))
                            .role(Role::Tab)
                            .aria_selected(is_active)
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(px(28.))
                            .px_2()
                            .gap_2()
                            .rounded(px(4.))
                            .bg(rgb(if is_active {
                                ui_mode_selected_bg()
                            } else {
                                ui_panel()
                            }))
                            .text_size(px(12.))
                            .text_color(rgb(if is_active { ui_ink() } else { ui_muted() }))
                            .when(is_active, |tab| tab.font_weight(FontWeight::MEDIUM))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .aria_label(SharedString::from(if dirty {
                                trf!(
                                    "{title}，有未保存的更改",
                                    "{title}, unsaved changes",
                                    title = title
                                )
                            } else {
                                title.to_string()
                            }))
                            .when_some(path_tooltip, |tab, label| {
                                tab.tooltip(move |_, cx| {
                                    header::file_path_tooltip(label.clone(), cx)
                                })
                            })
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    this.open_sidebar_menu(
                                        sidebar_menu::SidebarTarget::Opened(id),
                                        event.position,
                                        window,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(index) = this.tab_index(id) {
                                    this.activate_tab(index, window, cx);
                                }
                            }))
                            .child(div().flex_1().truncate().child(title.clone()))
                            .child(if dirty {
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(rgb(ui_accent()))
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("tab-close-{id}")))
                                    .debug_selector(move || format!("tab-close-{id}"))
                                    .role(Role::Button)
                                    .w(px(24.))
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .aria_label(close_label)
                                    .cursor_pointer()
                                    .focusable()
                                    .tab_stop(true)
                                    .focus_visible(|style| style.bg(rgb(ui_panel_hover())))
                                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                                    .tooltip(move |_, cx| {
                                        cx.new(|_| header::HeaderTooltip {
                                            label: close_tooltip.clone(),
                                        })
                                        .into()
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.active = this.tab_index(id);
                                        this.reset_unsupported();
                                        this.close_active(window, cx);
                                    }))
                                    .child(close_icon()),
                            )
                    })),
            )
    }

    fn render_outline_heading_row(
        &self,
        index: usize,
        visible_count: usize,
        headings: Arc<Vec<Heading>>,
        row: outline::OutlineRow,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let heading_index = row.heading_index;
        let heading = headings[heading_index].clone();
        let line = heading.line;
        let tab_id = self.active_tab().map(|tab| tab.id);
        let indent = 2. + row.depth as f32 * 12.;
        let key = row.key;
        let has_children = row.has_children;
        let expanded = row.expanded;
        let branch_label = if expanded {
            tr!("折叠此标题", "Collapse this heading")
        } else {
            tr!("展开此标题", "Expand this heading")
        };
        let row_label = heading_label(heading.level, &heading.text);

        let toggle_key = key.clone();
        let arrow = if has_children {
            div()
                .id(SharedString::from(format!("outline-heading-fold-{key}")))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "{branch_label}：{}",
                    heading.text
                )))
                .aria_expanded(expanded)
                .focusable()
                .tab_stop(true)
                .flex_none()
                .w(px(20.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(rgb(ui_muted()))
                .hover(|style| style.bg(rgb(ui_selection())))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let Some(index) = this.active else {
                        return;
                    };
                    outline::toggle_branch(&mut this.tabs[index].outline_collapsed, &toggle_key);
                    cx.notify();
                }))
                .child(outline_chevron(expanded))
                .into_any_element()
        } else {
            // Leaf rows keep the branch column so their labels align without
            // presenting a control that has nothing to toggle.
            div().flex_none().w(px(20.)).h_full().into_any_element()
        };

        div()
            .id(SharedString::from(format!("outline-heading-row-{key}")))
            .role(Role::TreeItem)
            .aria_label(SharedString::from(row_label))
            .aria_level(heading.level)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(visible_count)
            .when(has_children, |item| item.aria_expanded(expanded))
            .flex()
            .h(px(32.))
            .items_center()
            .pl(px(indent))
            .pr_1()
            .rounded(px(6.))
            .hover(|style| style.bg(rgb(ui_panel_hover())))
            .child(arrow)
            .child(
                div()
                    .id(SharedString::from(format!("outline-heading-open-{key}")))
                    .role(Role::Button)
                    .aria_label(SharedString::from(heading_line_label(
                        heading.level,
                        &heading.text,
                        line,
                    )))
                    .aria_level(heading.level)
                    .when(has_children, |button| button.aria_expanded(expanded))
                    .focusable()
                    .tab_stop(true)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .h_full()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(index) = this
                            .active
                            .filter(|&index| Some(this.tabs[index].id) == tab_id)
                        else {
                            return;
                        };
                        this.request_open_semantics(index, window, cx);
                        if this.tabs[index].current_outline_revision(cx).is_none() {
                            return;
                        }
                        let current = &this.tabs[index].outline;
                        if let Some(line) =
                            outline::resolve_navigation_line(&headings, heading_index, current)
                        {
                            this.jump_active_to_line(line, window, cx);
                            this.outline_popover.after_jump();
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(14.))
                            .text_color(rgb(ui_ink()))
                            .truncate()
                            .child(heading.text),
                    ),
            )
            .into_any_element()
    }

    fn outline_pin_icon(pinned: bool) -> impl IntoElement {
        let color = rgb(if pinned { ui_accent() } else { ui_muted() });
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                use zorite_editor::icon::{STROKE_16, paint_round_polyline};
                let angle: f32 = if pinned { 0. } else { 38. };
                let (sin, cos) = angle.to_radians().sin_cos();
                let orient = |(x, y): (f32, f32)| {
                    let (x, y) = (x - 8., y - 8.);
                    (8. + x * cos - y * sin, 8. + x * sin + y * cos)
                };
                // Give the cap and shoulder distinct widths and leave a long
                // needle so the silhouette reads as a pushpin at toolbar size.
                let body = [
                    (5.1, 2.5),
                    (10.9, 2.5),
                    (10.9, 4.1),
                    (9.5, 5.1),
                    (9.5, 6.9),
                    (11.6, 8.3),
                    (11.6, 9.6),
                    (4.4, 9.6),
                    (4.4, 8.3),
                    (6.5, 6.9),
                    (6.5, 5.1),
                    (5.1, 4.1),
                ]
                .map(orient);
                paint_round_polyline(window, bounds, &body, STROKE_16, 0.8, true, color.into());
                let needle = [(8., 9.6), (8., 14.2)].map(orient);
                paint_round_polyline(window, bounds, &needle, STROKE_16, 0., false, color.into());
            },
        )
        .w(px(16.))
        .h(px(16.))
    }

    fn toggle_outline_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_active_outline(window, cx);
        self.outline_popover.toggle_from_button();
        cx.notify();
    }

    fn render_outline_control(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if self.active_tab().is_none()
            || self.table_view.is_some()
            || self.unsupported.is_some()
            || self.active_tab().is_some_and(|tab| tab.is_plain_text())
        {
            self.outline_popover.anchor_bounds().set(None);
            return div().into_any_element();
        }

        let (headings, collapsed) = self
            .active_tab()
            .map(|tab| (tab.outline.clone(), tab.outline_collapsed.clone()))
            .unwrap_or_default();
        if headings.is_empty() {
            self.outline_popover.anchor_bounds().set(None);
            return div().into_any_element();
        }

        let open = self.outline_popover.is_open();
        let pinned = self.outline_popover.is_pinned();
        let sidebar_width = if self.sidebar_visible && !self.focus_mode {
            self.sidebar_width(window)
        } else {
            0.
        };
        let editor_width = window.viewport_size().width.as_f32() - sidebar_width;
        let panel_width = (editor_width - 28.).clamp(150., 286.);
        // Keep the trigger inside the editor gutter when the text column is narrow.
        let (anchor_left, trigger_size) = if editor_width < 500. {
            (3., 20.)
        } else {
            (7., 27.)
        };
        let outline_inset = 7.;
        let heading_count = headings.len();
        let rows = if open {
            let headings = Arc::new(headings);
            let visible_rows = outline::visible_rows(&headings, &collapsed);
            let visible_count = visible_rows.len();
            visible_rows
                .into_iter()
                .enumerate()
                .map(|(index, row)| {
                    self.render_outline_heading_row(index, visible_count, headings.clone(), row, cx)
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let toggle = div()
            .id("outline-popover-toggle")
            .role(Role::Button)
            .focusable()
            .aria_label(if open {
                tr!("关闭文档大纲", "Close Document Outline")
            } else {
                tr!("打开文档大纲", "Open Document Outline")
            })
            .aria_expanded(open)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(trigger_size))
            .h(px(trigger_size))
            .rounded(px(7.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(if open { ui_selection() } else { ui_panel() }))
            .text_color(rgb(if open { ui_ink() } else { ui_muted() }))
            .cursor_pointer()
            .track_focus(&self.outline_focus)
            .tab_stop(true)
            .hover(|style| style.bg(rgb(ui_panel_hover())))
            .focus_visible(|style| style.border_color(rgb(ui_accent())))
            .tooltip(move |_, cx| {
                cx.new(|_| header::HeaderTooltip {
                    label: tr!("文档大纲", "Document Outline").into(),
                })
                .into()
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_outline_control(window, cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .child(div().w(px(2.)).h(px(2.)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            })))
                            .child(div().w(px(10.)).h(px(1.2)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            }))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .child(div().w(px(2.)).h(px(2.)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            })))
                            .child(div().w(px(7.)).h(px(1.2)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            }))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .child(div().w(px(2.)).h(px(2.)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            })))
                            .child(div().w(px(10.)).h(px(1.2)).rounded_full().bg(rgb(if open {
                                ui_ink()
                            } else {
                                ui_muted()
                            }))),
                    ),
            );

        let scrollbar = crate::editor::scrollbar::vertical_scrollbar(
            "inkling-outline-scrollbar",
            cx.entity(),
            crate::editor::theme::DocumentPalette::for_window(window),
            |this, _| {
                let offset = -f32::from(this.outline_scroll.offset().y);
                let max_offset = f32::from(this.outline_scroll.max_offset().y);
                (offset, max_offset)
            },
            |this, offset, _, _| {
                this.outline_scroll.set_offset(point(px(0.), -px(offset)));
            },
            |this, dragging, window_cx| {
                this.outline_popover.set_scrollbar_dragging(dragging);
                window_cx.notify();
            },
        );

        let panel = div()
            .id("outline-popover")
            .role(Role::Group)
            .aria_label(tr!("文档大纲", "Document Outline"))
            .w(px(panel_width))
            .flex_initial()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .rounded(px(7.))
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_panel()))
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .h(px(38.))
                    .px_2()
                    .border_b_1()
                    .border_color(rgb(ui_border()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(ui_ink()))
                            .child(if heading_count == 1 {
                                trf!("文档大纲 · 1 个标题", "Outline · 1 heading")
                            } else {
                                trf!(
                                    "文档大纲 · {count} 个标题",
                                    "Outline · {count} headings",
                                    count = heading_count
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("outline-popover-pin")
                            .role(Role::Button)
                            .aria_label(if pinned {
                                tr!("取消固定大纲", "Unpin Outline")
                            } else {
                                tr!("固定大纲", "Pin Outline")
                            })
                            .aria_toggled(if pinned {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(24.))
                            .h(px(24.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .when(pinned, |button| button.bg(rgb(ui_selection())))
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.outline_popover.toggle_pin();
                                cx.notify();
                            }))
                            .child(Self::outline_pin_icon(pinned)),
                    ),
            )
            .child(
                div()
                    .id("outline-popover-list-frame")
                    .relative()
                    .flex()
                    .flex_initial()
                    .flex_col()
                    .min_h_0()
                    .child(
                        div()
                            .id("outline-popover-list")
                            .role(Role::Tree)
                            .aria_label(tr!("文档标题列表", "Document headings"))
                            .flex()
                            .flex_initial()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.outline_scroll)
                            .p_1()
                            .pr(px(12.))
                            .children(rows),
                    )
                    .child(scrollbar),
            );

        let hover_bounds = self.outline_popover.anchor_bounds();
        let hover_entity = cx.entity();
        let hover_probe = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                hover_bounds.set(Some(bounds));
                observe_outline_hover(hover_entity.clone(), bounds, window);
            },
        )
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .size_full();

        // This wrapper fills the document pane between matching top and bottom
        // insets, but has no interaction handlers or hitbox. Only the
        // content-sized anchor below it claims the pointer.
        div()
            .id("outline-popover-frame")
            .absolute()
            .top(px(outline_inset))
            .bottom(px(outline_inset))
            .left(px(anchor_left))
            .w(px(panel_width))
            .flex()
            .flex_col()
            .items_start()
            .child(
                div()
                    .id("outline-popover-anchor")
                    .flex()
                    .flex_col()
                    .items_start()
                    .min_h_0()
                    .max_h(relative(1.))
                    // Pointer hover uses the canvas bounds rather than this
                    // anchor's hitbox. Scrollable descendants can occlude a
                    // parent hover hitbox; the BlockMouse hitbox remains for
                    // clicks and document shielding.
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        let was_open = this.outline_popover.is_open();
                        this.outline_popover.after_outside_click();
                        if was_open && !this.outline_popover.is_open() {
                            cx.notify();
                        }
                    }))
                    .child(hover_probe)
                    .child(toggle)
                    .when(open, |anchor| {
                        anchor
                            .child(
                                div()
                                    .id("outline-popover-hover-bridge")
                                    .flex_none()
                                    .w(px(panel_width))
                                    .h(px(2.)),
                            )
                            .child(panel)
                    }),
            )
            .into_any_element()
    }

    fn render_unsupported_document(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(unsupported) = &self.unsupported else {
            return div().into_any_element();
        };
        let location = display_path(&unsupported.relative);
        let title = trf!(
            "暂不支持打开此文件（{format}）",
            "This file type is not supported yet ({format})",
            format = unsupported.format
        );
        let aria = format!("{title}，{location}");
        let external_path = unsupported.path.clone();

        div()
            .id("unsupported-file-page")
            .role(Role::Group)
            .aria_label(SharedString::from(aria.clone()))
            .track_focus(&self.unsupported_focus)
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .px(px(24.))
            .bg(rgb(ui_bg()))
            .font_family(self.writing.font.family())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.unsupported_focus, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.dismiss_unsupported(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .id("unsupported-file-card")
                    .role(Role::Group)
                    .aria_label(SharedString::from(aria))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .w_full()
                    .max_w(px(540.))
                    .px(px(24.))
                    .py(px(22.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(rgb(ui_border()))
                    .bg(rgb(ui_panel()))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ui_ink()))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(ui_muted()))
                            .truncate()
                            .child(location),
                    )
                    .child(div().flex().child(small_button(
                        "open-unsupported-file-externally",
                        tr!("用系统默认应用打开", "Open in Default App"),
                        move |_, _, cx| cx.open_with_system(&external_path),
                    ))),
            )
            .into_any_element()
    }

    fn render_document(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.unsupported.is_some() {
            return self.render_unsupported_document(cx);
        }
        if let Some(table) = &self.table_view {
            return div()
                .id("table-editor-host")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(ui_bg()))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(paths.clone(), window, cx)
                }))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(34.))
                        .px_3()
                        .border_b_1()
                        .border_color(rgb(ui_border()))
                        .bg(rgb(ui_panel()))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .child(tr!("表格编辑器", "Table Editor")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(10.5))
                                .text_color(rgb(ui_muted()))
                                .truncate()
                                .child(tr!(
                                    "Tab / Shift+Tab 切换单元格 · Enter 上/下一行 · Esc 返回",
                                    "Tab / Shift+Tab cells · Enter row · Esc back"
                                )),
                        )
                        .child(
                            small_button(
                                "table-editor-close",
                                tr!("返回文档", "Back to Document"),
                                cx.listener(|this, _, window, cx| {
                                    this.close_table_editor(window, cx)
                                }),
                            )
                            .debug_selector(|| "table-editor-close".to_owned())
                            .flex_none(),
                        ),
                )
                .child(div().flex_1().min_h_0().child(table.clone()))
                .into_any_element();
        }
        let Some(tab) = self.active_tab() else {
            return div()
                .id("document-empty-surface")
                .debug_selector(|| "document-empty-surface".to_owned())
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_3()
                .px_4()
                .bg(rgb(ui_bg()))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(ui_muted()))
                        .child(tr!("没有打开的文档", "No document open")),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap_2()
                        .child(
                            small_button(
                                "document-empty-new-note",
                                tr!("新建笔记", "New Note"),
                                cx.listener(|this, _, window, cx| this.new_note(window, cx)),
                            )
                            .debug_selector(|| "document-empty-new-note".to_owned()),
                        )
                        .child(
                            small_button(
                                "document-empty-open-file",
                                tr!("打开文件…", "Open File…"),
                                cx.listener(|this, _, window, cx| this.pick_open_file(window, cx)),
                            )
                            .debug_selector(|| "document-empty-open-file".to_owned()),
                        )
                        .child(
                            small_button(
                                "document-empty-open-folder",
                                tr!("打开文件夹…", "Open Folder…"),
                                cx.listener(|this, _, window, cx| {
                                    this.pick_open_folder(window, cx)
                                }),
                            )
                            .debug_selector(|| "document-empty-open-folder".to_owned()),
                        ),
                )
                .into_any_element();
        };
        if tab.mode(cx) == Mode::Reading
            && let Some(reader) = self
                .reader
                .as_ref()
                .filter(|host| host.tab_id == tab.id && tab.matches_semantic(host.revision, cx))
                .map(|host| host.entity.clone())
        {
            return div()
                .id("reader-host")
                .flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(ui_bg()))
                .font_family(self.writing.font.family())
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(paths.clone(), window, cx)
                }))
                .child(div().w_full().h_full().child(reader))
                .into_any_element();
        }
        if tab.mode(cx) == Mode::Reading {
            return div()
                .id("reader-pending")
                .debug_selector(|| "reader-pending".to_owned())
                .role(Role::Status)
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(rgb(ui_muted()))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(paths.clone(), window, cx)
                }))
                .child(tr!("正在准备阅读视图…", "Preparing Reading view…"))
                .into_any_element();
        }
        let editor = tab.editor.clone();
        let tab_id = tab.id;
        let revision = editor.read(cx).source_revision();
        let marker = self
            .image_drop_marker
            .filter(|(id, source_revision, _)| *id == tab_id && *source_revision == revision)
            .map(|(_, _, marker)| marker);
        div()
            .id("document-host")
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .justify_center()
            .bg(rgb(ui_bg()))
            .font_family(self.writing.font.family())
            .child(
                div()
                    .w_full()
                    .h_full()
                    .relative()
                    .on_drag_move::<ExternalPaths>(cx.listener(
                        move |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                            let position = event.event.position;
                            let paths = event.drag(cx).paths();
                            let image_only =
                                !paths.is_empty() && paths.iter().all(|path| is_image_path(path));
                            let marker =
                                if image_only && !this.busy && event.bounds.contains(&position) {
                                    this.active_tab()
                                        .filter(|tab| {
                                            tab.id == tab_id && tab.document_kind().is_markdown()
                                        })
                                        .map(|tab| tab.editor.clone())
                                        .and_then(|editor| {
                                            editor.update(cx, |editor, cx| {
                                                editor.image_drop_target_at(position, cx).map(
                                                    |(_, bounds)| {
                                                        (tab_id, editor.source_revision(), bounds)
                                                    },
                                                )
                                            })
                                        })
                                } else {
                                    None
                                };
                            this.update_image_drop_marker(marker, cx);
                        },
                    ))
                    .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                        this.update_image_drop_marker(None, cx);
                    }))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.handle_file_drop(paths.clone(), window, cx)
                    }))
                    .child(editor)
                    .children(marker.map(|marker| {
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, cx| {
                                if cx.has_active_drag() {
                                    window.with_content_mask(
                                        Some(ContentMask { bounds }),
                                        |window| {
                                            window.paint_quad(fill(marker, rgb(ui_accent())));
                                        },
                                    );
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                    })),
            )
            .into_any_element()
    }
}

impl Drop for Inkling {
    fn drop(&mut self) {
        // TestAppContext reuses worker threads across test cases, and document
        // palettes are resolved on the UI thread. Do not let one app's theme
        // leak into an editor created directly by a later test.
        crate::editor::theme::clear_effective_dark();
        crate::editor::theme::clear_effective_high_contrast();
    }
}

impl Focusable for Inkling {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Inkling {
    fn update_native_menu_state(&mut self, cx: &mut Context<Self>) {
        let active_tab = self.active_tab();
        let state = NativeMenuState {
            has_document: active_tab.is_some() && self.unsupported.is_none(),
            markdown_document: active_tab.is_some_and(|tab| !tab.is_plain_text())
                && self.unsupported.is_none(),
            mode: active_tab.map(|tab| tab.mode(cx)),
            focus_mode: self.focus_mode,
            typewriter_mode: self.typewriter_mode,
            sidebar_visible: self.sidebar_visible && !self.focus_mode,
            outline_open: self.outline_popover.is_open(),
        };
        if self.native_menu_state != Some(state) {
            self.native_menu_state = Some(state);
            cx.set_menus(app_menus(state));
        }
    }
}

impl Render for Inkling {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.root_ready = true;
        self.schedule_alert_pump(window, cx);
        self.update_native_menu_state(cx);
        div()
            .id("inkling-root")
            .role(Role::Application)
            .aria_label(tr!("轻墨 Markdown 编辑器", "Inkling Markdown editor"))
            .track_focus(&self.focus_handle)
            .key_context("Inkling")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .font_family(ui_font_family())
            .bg(rgb(ui_bg()))
            .text_color(rgb(ui_ink()))
            .on_action(cx.listener(|this, _: &NewNote, w, cx| this.new_note(w, cx)))
            .on_action(cx.listener(|this, _: &OpenNote, w, cx| this.pick_open_file(w, cx)))
            .on_action(cx.listener(|this, _: &OpenFolder, w, cx| this.pick_open_folder(w, cx)))
            .on_action(cx.listener(|this, _: &SaveNote, w, cx| this.save_active(w, cx)))
            .on_action(cx.listener(|this, _: &SaveCopy, w, cx| this.save_active_as(w, cx)))
            .on_action(cx.listener(|this, _: &CloseNote, w, cx| this.close_active(w, cx)))
            .on_action(cx.listener(|this, _: &QuitApp, w, cx| this.request_quit(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleSource, w, cx| this.toggle_source(w, cx)))
            .on_action(cx.listener(|this, _: &RichMode, w, cx| this.set_mode(Mode::Rich, w, cx)))
            .on_action(
                cx.listener(|this, _: &SourceMode, w, cx| this.set_mode(Mode::Source, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ReadingMode, w, cx| this.set_mode(Mode::Reading, w, cx)),
            )
            .on_action(cx.listener(|this, _: &NextTab, w, cx| this.cycle_tab(false, w, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, w, cx| this.cycle_tab(true, w, cx)))
            .on_action(cx.listener(|this, _: &FocusSearch, w, cx| this.focus_search(w, cx)))
            .on_action(cx.listener(|this, _: &FocusNext, window, cx| {
                this.focus_or_tab_in_active_table(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusPrevious, window, cx| {
                this.focus_or_tab_in_active_table(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.show_sidebar_toggle(cx)))
            .on_action(cx.listener(|this, _: &RefreshWorkspace, w, cx| this.refresh_folder(w, cx)))
            .on_action(
                cx.listener(|this, _: &OpenCommandPalette, w, cx| {
                    this.toggle_command_palette(w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &QuickOpen, w, cx| {
                this.open_quick_open(QuickMode::Files, w, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenRecent, w, cx| {
                this.open_quick_open(QuickMode::Recent, w, cx)
            }))
            .on_action(
                cx.listener(|this, _: &FollowLinkAtCursor, w, cx| {
                    this.follow_link_at_cursor(w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &UndoDocument, w, cx| this.undo_active(w, cx)))
            .on_action(cx.listener(|this, _: &RedoDocument, w, cx| this.redo_active(w, cx)))
            .on_action(cx.listener(|this, _: &CloseOverlay, w, cx| {
                if this.palette_visible {
                    this.close_command_palette(w, cx);
                } else if this.unsupported_active() {
                    this.dismiss_unsupported(w, cx);
                } else if this.quick.visible {
                    this.close_quick_open(w, cx);
                } else if this.sidebar.workspace_picker_open() {
                    this.dismiss_workspace_picker(w, cx);
                } else if this.outline_popover.is_open() {
                    this.outline_popover.dismiss();
                    cx.notify();
                } else if this.preferences_visible {
                    this.close_preferences(w, cx);
                } else if this.image_editor.is_some() {
                    this.close_image_editor(w, cx);
                } else if this.image_preview.is_some() {
                    this.close_image_preview(w, cx);
                } else if this.sidebar.search_open() {
                    this.close_sidebar_search(w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindInDocument, w, cx| this.open_find(false, w, cx)))
            .on_action(
                cx.listener(|this, _: &ReplaceInDocument, w, cx| this.open_find(true, w, cx)),
            )
            .on_action(cx.listener(|this, _: &FormatBold, w, cx| {
                this.wrap_selection("**", "**", tr!("粗体", "Bold"), w, cx)
            }))
            .on_action(cx.listener(|this, _: &FormatItalic, w, cx| {
                this.wrap_selection("*", "*", tr!("斜体", "Italic"), w, cx)
            }))
            .on_action(cx.listener(|this, _: &FormatStrike, w, cx| {
                this.wrap_selection("~~", "~~", tr!("删除线", "Strikethrough"), w, cx)
            }))
            .on_action(cx.listener(|this, _: &FormatCode, w, cx| {
                this.wrap_selection("`", "`", tr!("代码", "Code"), w, cx)
            }))
            .on_action(cx.listener(|this, _: &FormatLink, w, cx| this.insert_link(w, cx)))
            .on_action(cx.listener(|this, _: &Heading1, w, cx| this.prefix_selection("# ", w, cx)))
            .on_action(cx.listener(|this, _: &Heading2, w, cx| this.prefix_selection("## ", w, cx)))
            .on_action(
                cx.listener(|this, _: &Heading3, w, cx| this.prefix_selection("### ", w, cx)),
            )
            .on_action(cx.listener(|this, _: &Quote, w, cx| this.prefix_selection("> ", w, cx)))
            .on_action(
                cx.listener(|this, _: &BulletList, w, cx| this.prefix_selection("- ", w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NumberedList, w, cx| this.prefix_selection("1. ", w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &TaskList, w, cx| this.prefix_selection("- [ ] ", w, cx)),
            )
            .on_action(cx.listener(|this, _: &InsertTable, w, cx| this.insert_table(w, cx)))
            .on_action(cx.listener(|this, _: &InsertImage, w, cx| this.pick_insert_image(w, cx)))
            .on_action(cx.listener(|this, _: &PasteImage, w, cx| this.paste_image(w, cx)))
            .on_action(
                cx.listener(|this, _: &EditImageProperties, w, cx| {
                    this.edit_image_at_cursor(w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleHeadingFold, w, cx| {
                this.toggle_heading_fold_at_cursor(w, cx)
            }))
            .on_action(cx.listener(|this, _: &ExportHtml, w, cx| {
                this.export_document(crate::rendering::ExportFormat::Html, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ExportPdf, w, cx| {
                this.export_document(crate::rendering::ExportFormat::Pdf, w, cx)
            }))
            .on_action(cx.listener(|this, _: &PrintDocument, w, cx| this.print_document(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleFocusMode, _, cx| this.toggle_focus_mode(cx)))
            .on_action(cx.listener(|this, _: &ToggleTypewriterMode, window, cx| {
                this.toggle_typewriter_mode(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleOutline, window, cx| {
                this.toggle_outline_control(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleBookmark, w, cx| this.toggle_bookmark(w, cx)))
            .on_action(
                cx.listener(|this, _: &NextBookmark, w, cx| this.next_bookmark(false, w, cx)),
            )
            .on_action(cx.listener(|this, _: &PrevBookmark, w, cx| this.next_bookmark(true, w, cx)))
            .on_action(
                cx.listener(|this, _: &OpenPreferences, w, cx| this.toggle_preferences(w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FontLarger, w, cx| this.change_typography_size(1., w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &FontSmaller, w, cx| this.change_typography_size(-1., w, cx)),
            )
            .child(
                div()
                    .id("main-shell")
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(if self.sidebar_visible && !self.focus_mode {
                        self.render_sidebar(window, cx).into_any_element()
                    } else {
                        div().into_any_element()
                    })
                    .child(
                        div()
                            .id("editor-column")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .child(self.render_editor_header(window, cx))
                            .when(!self.focus_mode, |root| root.child(self.render_tabs(cx)))
                            .child(self.render_find_bar(cx))
                            .child(
                                div().id("workspace-body").flex().flex_1().min_h_0().child(
                                    div()
                                        .id("document-pane")
                                        .debug_selector(|| "document-pane".to_owned())
                                        .relative()
                                        .flex()
                                        .flex_1()
                                        .min_w_0()
                                        .min_h_0()
                                        .overflow_hidden()
                                        .child(self.render_document(cx))
                                        .child(self.render_outline_control(window, cx))
                                        .child(self.render_image_editor(cx))
                                        .children(self.render_sidebar_name_dialog(cx)),
                                ),
                            ),
                    ),
            )
            .child(self.render_command_palette(window, cx))
            .child(self.render_quick_open(window, cx))
            .child(self.render_image_preview(window, cx))
            .child(self.render_update_announcement())
            .child(self.render_preferences_overlay(cx))
            .children(self.render_workspace_picker_overlay(window, cx))
            .children(self.render_sidebar_overlays(window, cx))
            .children(self.render_recycle_dialog(cx))
    }
}

fn search_overlay(layer: gpui::Stateful<gpui::Div>, top: f32) -> gpui::Stateful<gpui::Div> {
    layer
        .flex()
        .items_start()
        .justify_center()
        .pt(px(top))
        .px(px(SEARCH_OVERLAY_MARGIN))
}

fn search_overlay_panel(
    id: &'static str,
    window: &Window,
    top: f32,
    max_width: f32,
    max_height: f32,
) -> gpui::Stateful<gpui::Div> {
    let height = (window.viewport_size().height.as_f32() - top - SEARCH_OVERLAY_MARGIN)
        .clamp(1., max_height);
    div()
        .id(id)
        .debug_selector(|| id.to_owned())
        .w_full()
        .max_w(px(max_width))
        .min_w_0()
        .min_h_0()
        .max_h(px(height))
        .occlude()
        .overflow_hidden()
        .rounded_lg()
        .border_1()
        .border_color(rgb(ui_border()))
        .bg(rgb(ui_bg()))
        .shadow_lg()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
}

fn close_icon() -> impl IntoElement {
    let color = rgb(ui_icon_ink());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            zorite_editor::icon::paint_close(window, bounds, 1.2, color.into());
        },
    )
    .w(px(14.))
    .h(px(14.))
}

fn outline_chevron(expanded: bool) -> impl IntoElement {
    let color = rgb(ui_icon_ink());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            zorite_editor::icon::paint_chevron(window, bounds, expanded, 1.25, color.into());
        },
    )
    .w(px(12.))
    .h(px(12.))
}

fn small_button(
    id: &'static str,
    label: &'static str,
    click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Button)
        .px_1()
        .py_0p5()
        .rounded(px(3.))
        .cursor_pointer()
        .text_size(px(10.5))
        .text_color(rgb(ui_muted()))
        .focusable()
        .tab_stop(true)
        .focus_visible(|style| style.bg(rgb(ui_panel_hover())).text_color(rgb(ui_ink())))
        .aria_label(label)
        .hover(|style| style.bg(rgb(ui_panel_hover())).text_color(rgb(ui_ink())))
        .on_click(click)
        .child(label)
}

#[cfg(test)]
fn headings_for_document(kind: DocumentKind, text: &str) -> Vec<Heading> {
    if kind.is_plain_text() {
        Vec::new()
    } else {
        parse_headings(text)
    }
}

/// Preserve the current extension when save-as, rename, or move would otherwise
/// imply the Markdown default. A new Markdown draft still defaults to `.md`.
fn retained_extension(path: Option<&Path>) -> String {
    path.and_then(Path::extension)
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            path.and_then(DocumentKind::from_path)
                .unwrap_or_default()
                .default_extension()
                .to_owned()
        })
}

fn suggested_copy_name(path: Option<&Path>) -> String {
    let extension = retained_extension(path);
    path.and_then(Path::file_stem)
        .map(|stem| {
            trf!(
                "{stem}-副本.{extension}",
                "{stem} copy.{extension}",
                stem = stem.to_string_lossy(),
                extension = extension
            )
        })
        .unwrap_or_else(|| {
            trf!(
                "新笔记.{extension}",
                "New Note.{extension}",
                extension = DocumentKind::Markdown.default_extension()
            )
        })
}

fn parse_headings(text: &str) -> Vec<Heading> {
    outline_rows(crate::rendering::source_headings(text, 300))
}

fn outline_rows(headings: Vec<crate::rendering::SourceHeading>) -> Vec<Heading> {
    headings
        .into_iter()
        .filter(|heading| !heading.text.is_empty())
        .map(|heading| Heading {
            level: heading.level,
            text: heading.text,
            line: heading.line,
            id: heading.explicit_id.then(|| heading.id.clone()),
            anchor: heading.id,
        })
        .collect()
}

fn destination_headings(text: &str) -> Vec<HeadingRef> {
    semantic_destination_headings(&crate::rendering::SemanticDocument::new(text))
}

fn semantic_destination_headings(snapshot: &crate::rendering::SemanticDocument) -> Vec<HeadingRef> {
    snapshot
        .headings
        .iter()
        .map(|heading| HeadingRef {
            text: heading.text.clone(),
            line: heading.line,
            id: Some(heading.id.clone()),
        })
        .chain(snapshot.html_anchors.iter().map(|(id, line)| HeadingRef {
            text: id.clone(),
            line: *line,
            id: Some(id.clone()),
        }))
        .collect()
}

fn find_semantic_heading(
    snapshot: &crate::rendering::SemanticDocument,
    fragment: &str,
) -> Option<usize> {
    let markdown = snapshot.headings.iter().map(|heading| {
        (
            heading.text.as_str(),
            Some(heading.id.as_str()),
            heading.line,
        )
    });
    let html = snapshot
        .html_anchors
        .iter()
        .map(|(id, line)| (id.as_str(), Some(id.as_str()), *line));
    navigation::find_heading_view(markdown.chain(html), fragment)
}

fn rename_stays_in_parent(source: &Path, destination: &Path) -> bool {
    source.parent() == destination.parent()
}

fn rename_open_file(source: &Path, destination: &Path) -> io::Result<PathBuf> {
    let name = destination.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("请选择一个文件名", "Choose a file name"),
        )
    })?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let destination = parent.canonicalize()?.join(name);
    if !fs::symlink_metadata(source)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("只能移动普通文件", "Only regular files can be moved"),
        ));
    }
    workspace::move_no_clobber(source, &destination)?;
    Ok(destination)
}

fn note_move_image_folder(source: &Path, destination: &Path) -> Option<(PathBuf, bool)> {
    if DocumentKind::from_path(source) != Some(DocumentKind::Markdown) {
        return None;
    }
    let parent = source.parent()?;
    let destination_parent = destination.parent()?;
    let old_name = crate::assets::asset_directory_name(source);
    let new_name = crate::assets::asset_directory_name(destination);
    let changed_parent = parent != destination_parent;
    if !changed_parent && old_name == new_name {
        return None;
    }
    let image_folder = parent.join(old_name);
    fs::symlink_metadata(&image_folder)
        .ok()?
        .is_dir()
        .then_some((image_folder, changed_parent))
}

fn heading_level_label(level: usize) -> &'static str {
    match level {
        1 => "一",
        2 => "二",
        3 => "三",
        4 => "四",
        5 => "五",
        6 => "六",
        _ => "多",
    }
}

fn heading_label(level: usize, text: &str) -> String {
    match crate::i18n::lang() {
        crate::i18n::Lang::ZhHans => {
            format!("{}级标题：{}", heading_level_label(level), text)
        }
        crate::i18n::Lang::En => format!("Heading {level}: {text}"),
    }
}

fn heading_line_label(level: usize, text: &str, line: usize) -> String {
    match crate::i18n::lang() {
        crate::i18n::Lang::ZhHans => {
            format!(
                "第 {line} 行，{}级标题：{}",
                heading_level_label(level),
                text
            )
        }
        crate::i18n::Lang::En => format!("Line {line}, heading {level}: {text}"),
    }
}

fn display_path(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().replace('\\', "/")
}

fn fuzzy_contains(query: &str, candidate: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let candidate = candidate.to_lowercase();
    if candidate.contains(&query) {
        return true;
    }
    let mut chars = candidate.chars();
    query
        .chars()
        .all(|wanted| chars.any(|found| found == wanted))
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(crate::assets::supported_image_extension)
}

/// Join explicit image insertions as separate Markdown paragraphs.
///
/// Native Rich previews only a paragraph that contains one image and no other
/// inline text. Add a missing paragraph break on either side of the insertion,
/// while retaining existing blank lines and the neighboring prose exactly. This
/// is intentionally a local text rule: an image placed inside a fence, table or
/// another container remains literal Markdown in that context.
fn image_insertion_replacement(text: &str, range: &Range<usize>, links: &[String]) -> String {
    if links.is_empty() {
        return String::new();
    }
    let line_break = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let between = if line_break == "\r\n" {
        "\r\n\r\n"
    } else {
        "\n\n"
    };
    let before = &text[..range.start.min(text.len())];
    let after = &text[range.end.min(text.len())..];
    let leading = missing_blank_lines(before, true);
    let trailing = missing_blank_lines(after, false);
    format!(
        "{}{}{}",
        line_break.repeat(leading),
        links.join(between),
        line_break.repeat(trailing),
    )
}

/// A paragraph break is two line ends. Keep any already present blank lines and
/// leave whitespace-only document edges or EOF alone.
fn missing_blank_lines(fragment: &str, before_insertion: bool) -> usize {
    if fragment.chars().all(char::is_whitespace) {
        return 0;
    }
    let whitespace = if before_insertion {
        let end = fragment
            .char_indices()
            .rev()
            .find(|(_, ch)| !ch.is_whitespace())
            .map_or(0, |(index, ch)| index + ch.len_utf8());
        &fragment[end..]
    } else {
        let start = fragment
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
            .map_or(fragment.len(), |(index, _)| index);
        &fragment[..start]
    };
    2usize.saturating_sub(whitespace.bytes().filter(|byte| *byte == b'\n').count())
}

fn image_insertion_range(
    text: &str,
    requested: &Range<usize>,
    current: Option<Range<usize>>,
    same_revision: bool,
) -> Result<Range<usize>, String> {
    let mut range = if same_revision {
        requested.clone()
    } else if let Some(current) = current {
        current
    } else {
        return Err(tr!(
            "笔记内容已发生变化，图片链接未插入，请重试。",
            "The note changed and the image link was not inserted. Try again."
        )
        .into());
    };
    range.start = floor_boundary(text, range.start.min(text.len()));
    range.end = floor_boundary(text, range.end.clamp(range.start, text.len()));
    Ok(range)
}

#[cfg(test)]
fn image_drop_insertion_range(text: &str, line: usize) -> Range<usize> {
    let blocks = crate::editor::BlockIndex::new(text);
    let offset = blocks
        .root_at_line(line)
        .map(|block| block.source_range.end)
        .unwrap_or_else(|| blocks.line_source_range(line).end);
    offset..offset
}

fn line_bounds_at(text: &str, offset: usize) -> Option<(usize, usize)> {
    if offset > text.len() || !text.is_char_boundary(offset) {
        return None;
    }
    let start = text[..offset]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let end = text[offset..]
        .find('\n')
        .map(|index| offset + index)
        .unwrap_or(text.len());
    Some((start, end))
}

fn validated_task_edit(
    text: &str,
    offset: usize,
    checked: bool,
    expected_line: &str,
) -> Option<(Range<usize>, &'static str)> {
    let (line_start, line_end) = line_bounds_at(text, offset)?;
    if &text[line_start..line_end] != expected_line {
        return None;
    }
    let state = text.as_bytes().get(offset).copied();
    let matches = if checked {
        matches!(state, Some(b'x' | b'X'))
    } else {
        state == Some(b' ')
    };
    if !matches || offset < line_start || offset + 1 > line_end {
        return None;
    }
    Some((offset..offset + 1, if checked { " " } else { "x" }))
}

fn normalized_external_url(target: &str) -> io::Result<String> {
    let target = target.trim();
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "链接为空或包含无效字符",
                "The link is empty or contains invalid characters"
            ),
        ));
    }
    let lower = target.to_ascii_lowercase();
    if !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || target.starts_with("//"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "仅支持打开 http、https 或 mailto 链接",
                "Only http, https, and mailto links can be opened",
            ),
        ));
    }
    Ok(if target.starts_with("//") {
        format!("https:{target}")
    } else {
        target.to_owned()
    })
}

fn to_editor_anchor(anchor: crate::reader::ReaderViewportAnchor) -> crate::editor::ViewportAnchor {
    crate::editor::ViewportAnchor {
        source_line: anchor.source_line,
        intra_row: anchor.intra_row,
    }
}

fn to_reader_anchor(anchor: crate::editor::ViewportAnchor) -> crate::reader::ReaderViewportAnchor {
    crate::reader::ReaderViewportAnchor::new(anchor.source_line, anchor.intra_row)
}

fn set_editor_mode_preserving_selection(
    editor: &Entity<Editor>,
    mode: Mode,
    window: &mut Window,
    cx: &mut Context<Inkling>,
) {
    // `Editor::set_mode` transfers anchor/cursor (including reversed logical
    // direction) from the active backend into the exact shared source model.
    // Re-capturing the selection here as a forward UTF-16 range both lost that
    // direction and required two whole-document snapshots.
    editor.update(cx, |editor, cx| editor.set_mode(mode, window, cx));
}

fn editor_source_selection(
    editor: &Entity<Editor>,
    window: &mut Window,
    cx: &mut Context<Inkling>,
) -> Range<usize> {
    let text = editor.read(cx).text(cx);
    let utf16 = editor
        .update(cx, |editor, cx| {
            EntityInputHandler::selected_text_range(editor, false, window, cx)
        })
        .map(|selection| selection.range);
    let range = utf16
        .map(|range| utf16_to_utf8(&text, range.start)..utf16_to_utf8(&text, range.end))
        .unwrap_or_else(|| editor.read(cx).selection_range(cx));
    let start = floor_boundary(&text, range.start.min(text.len()));
    let end = floor_boundary(&text, range.end.clamp(start, text.len()));
    start..end
}

pub fn bind_keys(cx: &mut App) {
    zorite_editor::bind_keys(cx);
    let inkling = Some("Inkling");
    let (new, open, folder, save, save_as, close, rich, source, reading, sidebar, refresh) =
        if cfg!(target_os = "macos") {
            (
                "cmd-n",
                "cmd-o",
                "cmd-shift-o",
                "cmd-s",
                "cmd-shift-s",
                "cmd-w",
                "cmd-1",
                "cmd-2",
                "cmd-3",
                "cmd-shift-b",
                "cmd-shift-r",
            )
        } else {
            (
                "ctrl-n",
                "ctrl-o",
                "ctrl-shift-o",
                "ctrl-s",
                "ctrl-shift-s",
                "ctrl-w",
                "ctrl-1",
                "ctrl-2",
                "ctrl-3",
                "ctrl-shift-b",
                "ctrl-shift-r",
            )
        };
    cx.bind_keys([
        KeyBinding::new(new, NewNote, inkling),
        KeyBinding::new(open, OpenNote, inkling),
        KeyBinding::new(folder, OpenFolder, inkling),
        KeyBinding::new(save, SaveNote, inkling),
        KeyBinding::new(save_as, SaveCopy, inkling),
        KeyBinding::new(close, CloseNote, inkling),
        Command::QuitApp.key_binding(QuitApp, inkling),
        Command::ToggleSource.key_binding(ToggleSource, inkling),
        KeyBinding::new(rich, RichMode, inkling),
        KeyBinding::new(source, SourceMode, inkling),
        KeyBinding::new(reading, ReadingMode, inkling),
        KeyBinding::new("tab", FocusNext, None),
        KeyBinding::new("shift-tab", FocusPrevious, None),
        Command::NextTab.key_binding(NextTab, inkling),
        Command::PreviousTab.key_binding(PrevTab, inkling),
        Command::SearchFiles.key_binding(FocusSearch, inkling),
        Command::ToggleOutline.key_binding(ToggleOutline, inkling),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-f"
            } else {
                "ctrl-f"
            },
            FindInDocument,
            inkling,
        ),
        KeyBinding::new(sidebar, ToggleSidebar, inkling),
        KeyBinding::new(refresh, RefreshWorkspace, inkling),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-p"
            } else {
                "ctrl-shift-p"
            },
            OpenCommandPalette,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-f"
            } else {
                "ctrl-alt-f"
            },
            ReplaceInDocument,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-b"
            } else {
                "ctrl-b"
            },
            FormatBold,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-i"
            } else {
                "ctrl-i"
            },
            FormatItalic,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-e"
            } else {
                "ctrl-e"
            },
            FormatCode,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-k"
            } else {
                "ctrl-k"
            },
            FormatLink,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-t"
            } else {
                "ctrl-alt-t"
            },
            InsertTable,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-i"
            } else {
                "ctrl-shift-i"
            },
            InsertImage,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-v"
            } else {
                "ctrl-shift-v"
            },
            PasteImage,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-e"
            } else {
                "ctrl-shift-e"
            },
            ExportHtml,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-p"
            } else {
                "ctrl-alt-p"
            },
            PrintDocument,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-p"
            } else {
                "ctrl-p"
            },
            QuickOpen,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-o"
            } else {
                "ctrl-alt-o"
            },
            OpenRecent,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-z"
            } else {
                "ctrl-z"
            },
            UndoDocument,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-z"
            } else {
                "ctrl-shift-z"
            },
            RedoDocument,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-enter"
            } else {
                "ctrl-alt-enter"
            },
            FollowLinkAtCursor,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-a"
            } else {
                "ctrl-alt-a"
            },
            EditImageProperties,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-alt-["
            } else {
                "ctrl-alt-["
            },
            ToggleHeadingFold,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-,"
            } else {
                "ctrl-,"
            },
            OpenPreferences,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-shift-f"
            } else {
                "ctrl-shift-f"
            },
            ToggleFocusMode,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-ctrl-t"
            } else {
                "ctrl-shift-t"
            },
            ToggleTypewriterMode,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-="
            } else {
                "ctrl-="
            },
            FontLarger,
            inkling,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd--"
            } else {
                "ctrl--"
            },
            FontSmaller,
            inkling,
        ),
        KeyBinding::new("escape", CloseOverlay, inkling),
        // The separate table surface owns Escape while it hosts focus. The
        // deeper predicate outranks Zorite's `Editor`-scoped Escape `Dismiss`,
        // which otherwise consumes the key before the table's key handler.
        KeyBinding::new("escape", crate::tables::DismissTable, Some("TableView")),
        KeyBinding::new(
            "escape",
            crate::tables::DismissTable,
            Some("TableView > Editor"),
        ),
        KeyBinding::new("left", PreviousImage, Some("ImagePreview")),
        KeyBinding::new("up", PreviousImage, Some("ImagePreview")),
        KeyBinding::new("right", NextImage, Some("ImagePreview")),
        KeyBinding::new("down", NextImage, Some("ImagePreview")),
        Command::ToggleBookmark.key_binding(ToggleBookmark, inkling),
        Command::NextBookmark.key_binding(NextBookmark, inkling),
        Command::PreviousBookmark.key_binding(PrevBookmark, inkling),
    ]);
    cx.bind_keys([
        Command::NextTab
            .alternate_key_binding(NextTab, inkling)
            .expect("Next Tab has a second binding"),
        Command::PreviousTab
            .alternate_key_binding(PrevTab, inkling)
            .expect("Previous Tab has a second binding"),
    ]);
    let search = Some("SearchInput");
    cx.bind_keys([
        KeyBinding::new("escape", SearchCancel, search),
        KeyBinding::new("enter", SearchSubmit, search),
        KeyBinding::new("shift-enter", SearchPrevious, Some("DocumentFind")),
        KeyBinding::new("up", SearchPrevious, search),
        KeyBinding::new("down", SearchNext, search),
        KeyBinding::new("backspace", SearchBackspace, search),
        KeyBinding::new("delete", SearchDelete, search),
        KeyBinding::new("left", SearchLeft, search),
        KeyBinding::new("right", SearchRight, search),
        KeyBinding::new("shift-left", SearchSelectLeft, search),
        KeyBinding::new("shift-right", SearchSelectRight, search),
        KeyBinding::new("home", SearchHome, search),
        KeyBinding::new("end", SearchEnd, search),
        KeyBinding::new("shift-home", SearchSelectHome, search),
        KeyBinding::new("shift-end", SearchSelectEnd, search),
        KeyBinding::new("cmd-a", SearchSelectAll, search),
        KeyBinding::new("ctrl-a", SearchSelectAll, search),
        KeyBinding::new("cmd-v", SearchPaste, search),
        KeyBinding::new("ctrl-v", SearchPaste, search),
        KeyBinding::new("cmd-c", SearchCopy, search),
        KeyBinding::new("ctrl-c", SearchCopy, search),
        KeyBinding::new("cmd-x", SearchCut, search),
        KeyBinding::new("ctrl-x", SearchCut, search),
    ]);
}

#[cfg(target_os = "linux")]
pub(crate) fn configure_platform_prompts(cx: &mut App) {
    linux_prompt::install(cx);
}

pub fn window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1080.), px(720.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(440.), px(340.))),
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let options = WindowOptions {
        app_id: Some("local.inkling.app".into()),
        icon: image::load_from_memory(include_bytes!("../assets/icons/app/linux/inkling-48.png"))
            .ok()
            .map(|icon| Arc::new(icon.into_rgba8())),
        ..options
    };
    #[cfg(target_os = "macos")]
    let options = WindowOptions {
        titlebar: Some(gpui::TitlebarOptions {
            appears_transparent: true,
            ..Default::default()
        }),
        app_owns_titlebar_drag: true,
        ..options
    };
    options
}

// ---------------------------------------------------------------------------
// Search field: native GPUI text input with platform IME support.

#[derive(Clone)]
enum SearchEvent {
    Changed,
    Submitted,
    Cancelled,
    Next,
    Previous,
}

actions!(
    search_input,
    [
        SearchBackspace,
        SearchDelete,
        SearchLeft,
        SearchRight,
        SearchSelectLeft,
        SearchSelectRight,
        SearchHome,
        SearchEnd,
        SearchSelectHome,
        SearchSelectEnd,
        SearchSelectAll,
        SearchPaste,
        SearchCopy,
        SearchCut,
        SearchSubmit,
        SearchCancel,
        SearchNext,
        SearchPrevious
    ]
);

struct SearchInput {
    focus_handle: FocusHandle,
    id: &'static str,
    placeholder: &'static str,
    role_label: &'static str,
    center_line: bool,
    field_height: Pixels,
    field_font_size: Pixels,
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_font: Option<(Font, Pixels)>,
    last_bounds: Option<Bounds<Pixels>>,
    selecting: bool,
}

/// The accessibility view of one search field. Keeping this separate from the
/// painted `ShapedLine` makes the focused node's value, placeholder and text
/// selection testable without a screen reader attached.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchA11yState {
    label: SharedString,
    value: SharedString,
    placeholder: SharedString,
    character_lengths: Vec<u8>,
    /// Character indices, matching `character_lengths`, not UTF-16 offsets.
    selection: Range<usize>,
    selection_reversed: bool,
}

#[cfg(test)]
impl SearchA11yState {
    fn new(
        label: &str,
        placeholder: &str,
        value: &str,
        selection: Range<usize>,
        selection_reversed: bool,
    ) -> Self {
        let character_lengths = value
            .chars()
            .map(|character| character.len_utf8() as u8)
            .collect();
        let character_index = |byte: usize| value[..byte.min(value.len())].chars().count();
        Self {
            label: label.into(),
            value: value.into(),
            placeholder: placeholder.into(),
            character_lengths,
            selection: character_index(selection.start)..character_index(selection.end),
            selection_reversed,
        }
    }

    /// Write the focused node's text-input semantics. This is the single
    /// production path used by `SearchInput` and the offscreen assertions.
    fn write_parent(&self, node: &mut gpui::accesskit::Node) {
        node.set_role(Role::TextInput);
        node.set_label(self.label.to_string());
        node.set_value(self.value.to_string());
        node.set_placeholder(self.placeholder.to_string());
    }

    fn text_run(&self) -> gpui::accesskit::Node {
        let mut node = gpui::accesskit::Node::new(Role::TextRun);
        node.set_value(self.value.to_string());
        node.set_character_lengths(self.character_lengths.clone());
        node
    }

    fn text_selection(&self, text_node: gpui::accesskit::NodeId) -> gpui::accesskit::TextSelection {
        let (anchor, focus) = if self.selection_reversed {
            (self.selection.end, self.selection.start)
        } else {
            (self.selection.start, self.selection.end)
        };
        gpui::accesskit::TextSelection {
            anchor: gpui::accesskit::TextPosition {
                node: text_node,
                character_index: anchor,
            },
            focus: gpui::accesskit::TextPosition {
                node: text_node,
                character_index: focus,
            },
        }
    }
}

/// Write the focused `TextInput` and its single non-focusable `TextRun` child.
/// Kept as a pure node mutation so the offscreen tests exercise exactly the
/// same parent/value/selection semantics the render path installs.
#[cfg(test)]
fn apply_search_a11y(
    state: &SearchA11yState,
    parent: &mut gpui::accesskit::Node,
    text_id: gpui::accesskit::NodeId,
) -> gpui::accesskit::Node {
    parent.set_children([text_id]);
    parent.set_text_selection(state.text_selection(text_id));
    state.write_parent(parent);
    state.text_run()
}

impl gpui::EventEmitter<SearchEvent> for SearchInput {}

impl SearchInput {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with(
            "workspace-search",
            tr!("输入命令…", "Type a command…"),
            tr!("命令面板搜索", "Command palette search"),
            window,
            cx,
        )
    }

    fn new_with(
        id: &'static str,
        placeholder: &'static str,
        role_label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        Self {
            focus_handle,
            id,
            placeholder,
            role_label,
            center_line: false,
            field_height: px(28.),
            field_font_size: px(11.5),
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_font: None,
            last_bounds: None,
            selecting: false,
        }
    }

    fn with_field_size(mut self, height: Pixels, font_size: Pixels) -> Self {
        self.field_height = height;
        self.field_font_size = font_size;
        self.centered_line()
    }

    fn centered_line(mut self) -> Self {
        self.center_line = true;
        self
    }

    fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    fn set_labels(
        &mut self,
        placeholder: &'static str,
        role_label: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder;
        self.role_label = role_label;
        cx.notify();
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn a11y_state(&self) -> SearchA11yState {
        SearchA11yState::new(
            self.role_label,
            self.placeholder,
            &self.content,
            self.selected_range.clone(),
            self.selection_reversed,
        )
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.set_content("", cx);
    }

    fn set_content(&mut self, content: &str, cx: &mut Context<Self>) {
        self.content.clear();
        self.content.push_str(content);
        self.selected_range = self.content.len()..self.content.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_layout = None;
        cx.notify();
    }
    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.last_layout = None;
        cx.emit(SearchEvent::Changed);
        window.notify_text_input_changed(&self.focus_handle);
        if self.marked_range.is_some() {
            window.invalidate_character_coordinates();
        }
        cx.notify();
    }
    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = floor_boundary(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }
    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = floor_boundary(&self.content, offset);
        let anchor = if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        };
        if offset < anchor {
            self.selected_range = offset..anchor;
            self.selection_reversed = true;
        } else {
            self.selected_range = anchor..offset;
            self.selection_reversed = false;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }
    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }
    fn backspace(&mut self, _: &SearchBackspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let previous = previous_boundary(&self.content, self.selected_range.start);
            if previous == self.selected_range.start {
                return;
            }
            self.selected_range = previous..self.selected_range.start;
        }
        self.replace_text_in_range(None, "", window, cx);
    }
    fn delete(&mut self, _: &SearchDelete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = next_boundary(&self.content, self.selected_range.end);
            if next == self.selected_range.end {
                return;
            }
            self.selected_range = self.selected_range.end..next;
        }
        self.replace_text_in_range(None, "", window, cx);
    }
    fn left(&mut self, _: &SearchLeft, window: &mut Window, cx: &mut Context<Self>) {
        let offset = if self.selected_range.is_empty() {
            previous_boundary(&self.content, self.selected_range.start)
        } else {
            self.selected_range.start
        };
        self.move_to(offset, window, cx);
    }
    fn right(&mut self, _: &SearchRight, window: &mut Window, cx: &mut Context<Self>) {
        let offset = if self.selected_range.is_empty() {
            next_boundary(&self.content, self.selected_range.end)
        } else {
            self.selected_range.end
        };
        self.move_to(offset, window, cx);
    }
    fn select_left(&mut self, _: &SearchSelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(
            previous_boundary(&self.content, self.cursor_offset()),
            window,
            cx,
        );
    }
    fn select_right(&mut self, _: &SearchSelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(
            next_boundary(&self.content, self.cursor_offset()),
            window,
            cx,
        );
    }
    fn home(&mut self, _: &SearchHome, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }
    fn end(&mut self, _: &SearchEnd, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.content.len();
        self.move_to(end, window, cx);
    }
    fn select_home(&mut self, _: &SearchSelectHome, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, window, cx);
    }
    fn select_end(&mut self, _: &SearchSelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.content.len();
        self.select_to(end, window, cx);
    }
    fn select_all(&mut self, _: &SearchSelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }
    fn paste(&mut self, _: &SearchPaste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace(['\n', '\r'], " "), window, cx);
        }
    }
    fn copy(&mut self, _: &SearchCopy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_owned(),
            ));
        }
    }
    fn cut(&mut self, _: &SearchCut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_owned(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }
    fn submit(&mut self, _: &SearchSubmit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SearchEvent::Submitted);
    }
    fn cancel(&mut self, _: &SearchCancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SearchEvent::Cancelled);
    }
    fn next(&mut self, _: &SearchNext, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SearchEvent::Next);
    }
    fn previous(&mut self, _: &SearchPrevious, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(SearchEvent::Previous);
    }
    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        self.selecting = true;
        window.request_virtual_keyboard();
        let offset = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx);
        }
    }
    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }
    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }
    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.last_bounds else {
            return self.content.len();
        };
        let Some(layout) = self.last_layout.as_ref() else {
            return self.content.len();
        };
        let Some(local) = bounds.localize(&position) else {
            return self.content.len();
        };
        layout.closest_index_for_x(local.x)
    }
    fn shape_line(&self, font: &Font, font_size: Pixels, window: &Window) -> ShapedLine {
        let (display_text, color) = if self.content.is_empty() {
            (self.placeholder, rgb(ui_tertiary()).into())
        } else {
            (self.content.as_str(), rgb(ui_ink()).into())
        };
        let base = TextRun {
            len: display_text.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if self.content.is_empty() {
            vec![base]
        } else if let Some(marked) = self.marked_range.clone() {
            vec![
                TextRun {
                    len: marked.start,
                    ..base.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(base.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..base.clone()
                },
                TextRun {
                    len: self.content.len() - marked.end,
                    ..base
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![base]
        };
        window
            .text_system()
            .shape_line(display_text.to_owned().into(), font_size, &runs, None)
    }
    fn current_layout(&mut self, window: &Window) -> Option<&ShapedLine> {
        // IMEs can ask for composition coordinates immediately after changing
        // the marked text, before the next paint has cached a new layout.
        if self.last_layout.is_none()
            && let Some((font, size)) = &self.last_font
        {
            self.last_layout = Some(self.shape_line(font, *size, window));
        }
        self.last_layout.as_ref()
    }
    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let start = utf16_to_utf8(&self.content, range.start);
        let end = utf16_to_utf8(&self.content, range.end).max(start);
        start..end
    }
    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        utf8_to_utf16(&self.content, range.start)..utf8_to_utf16(&self.content, range.end)
    }
}

impl EntityInputHandler for SearchInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_owned())
    }
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }
    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }
    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }
    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }
    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.take())
            .unwrap_or(self.selected_range.clone());
        self.content =
            self.content[..range.start].to_owned() + new_text + &self.content[range.end..];
        let caret = range.start + new_text.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        self.changed(window, cx);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.take())
            .unwrap_or(self.selected_range.clone());
        self.content =
            self.content[..range.start].to_owned() + new_text + &self.content[range.end..];
        self.marked_range =
            (!new_text.is_empty()).then_some(range.start..range.start + new_text.len());
        let inserted_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                let start = utf16_to_utf8(new_text, selected.start.min(inserted_utf16));
                let end = utf16_to_utf8(new_text, selected.end.min(inserted_utf16));
                range.start + start..range.start + end
            })
            .unwrap_or(range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        self.changed(window, cx);
    }
    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let layout = self.current_layout(window);
        let x = |index| {
            (bounds.left() + layout.map_or(px(0.), |line| line.x_for_index(index)))
                .min(bounds.right())
        };
        let x1 = x(range.start);
        let x2 = x(range.end).max(x1 + px(1.));
        Some(Bounds::from_corners(
            point(x1, bounds.top()),
            point(x2, bounds.bottom()),
        ))
    }
    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }
    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.last_layout.as_ref()?;
        let local = self.last_bounds?.localize(&point)?;
        Some(utf8_to_utf16(
            &self.content,
            layout.closest_index_for_x(local.x),
        ))
    }
}

impl Focusable for SearchInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SearchInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let a11y_value = self.content.clone();
        let a11y_selection = self.selected_range.clone();
        let a11y_selection_reversed = self.selection_reversed;
        div()
            .id(self.id)
            .role(Role::TextInput)
            .aria_label(self.role_label)
            .aria_value(self.content.clone())
            .aria_placeholder(self.placeholder)
            .key_context(if matches!(self.id, "document-find" | "document-replace") {
                "SearchInput DocumentFind"
            } else {
                "SearchInput"
            })
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .w_full()
            .h(self.field_height)
            .when(self.center_line, |field| field.flex().items_center())
            .px_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(ui_border()))
            .bg(rgb(ui_bg()))
            .font_family(ui_font_family())
            .text_size(self.field_font_size)
            .text_color(rgb(ui_ink()))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::next))
            .on_action(cx.listener(Self::previous))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .a11y_synthetic_children(move |builder| {
                let run_id = builder.synthetic_node_id("search-input-value");
                builder.push_child(run_id, search_input_text_run(&a11y_value));
                builder
                    .parent_node()
                    .set_text_selection(search_input_text_selection(
                        &a11y_value,
                        &a11y_selection,
                        a11y_selection_reversed,
                        run_id,
                    ));
            })
            .child(SearchElement { input: cx.entity() })
    }
}

fn search_input_text_run(value: &str) -> gpui::accesskit::Node {
    let mut node = gpui::accesskit::Node::new(Role::TextRun);
    node.set_value(value.to_owned());
    node.set_character_lengths(
        value
            .chars()
            .map(|character| character.len_utf8() as u8)
            .collect::<Vec<_>>(),
    );
    node
}

fn search_input_text_selection(
    value: &str,
    selected_range: &Range<usize>,
    selection_reversed: bool,
    run_id: gpui::accesskit::NodeId,
) -> gpui::accesskit::TextSelection {
    let (anchor, focus) = if selection_reversed {
        (selected_range.end, selected_range.start)
    } else {
        (selected_range.start, selected_range.end)
    };
    let index = |byte| value[..floor_boundary(value, byte)].chars().count();
    gpui::accesskit::TextSelection {
        anchor: gpui::accesskit::TextPosition {
            node: run_id,
            character_index: index(anchor),
        },
        focus: gpui::accesskit::TextPosition {
            node: run_id,
            character_index: index(focus),
        },
    }
}

struct SearchElement {
    input: Entity<SearchInput>,
}
struct SearchPrepaint {
    line: ShapedLine,
    font: (Font, Pixels),
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for SearchElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SearchElement {
    type RequestLayoutState = ();
    type PrepaintState = SearchPrepaint;
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let style = window.text_style();
        let font = (style.font(), style.font_size.to_pixels(window.rem_size()));
        let line = input.shape_line(&font.0, font.1, window);
        let cursor = input.selected_range.end;
        let cursor = fill(
            Bounds::new(
                point(
                    bounds.left() + line.x_for_index(cursor),
                    bounds.top() + px(3.),
                ),
                size(px(1.5), bounds.bottom() - bounds.top() - px(6.)),
            ),
            rgb(ui_accent()),
        );
        let selection = (!input.selected_range.is_empty()).then(|| {
            fill(
                Bounds::from_corners(
                    point(
                        bounds.left() + line.x_for_index(input.selected_range.start),
                        bounds.top(),
                    ),
                    point(
                        bounds.left() + line.x_for_index(input.selected_range.end),
                        bounds.bottom(),
                    ),
                ),
                rgb(ui_selection()),
            )
        });
        SearchPrepaint {
            line,
            font,
            cursor: Some(cursor),
            selection,
        }
    }
    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        prepaint
            .line
            .paint(
                bounds.origin,
                window.line_height(),
                TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }
        let moved_during_composition = self.input.update(cx, |input, _| {
            let moved = input.marked_range.is_some() && input.last_bounds != Some(bounds);
            input.last_layout = Some(prepaint.line.clone());
            input.last_font = Some(prepaint.font.clone());
            input.last_bounds = Some(bounds);
            moved
        });
        if moved_during_composition && focus_handle.is_focused(window) {
            window.invalidate_character_coordinates();
        }
    }
}

struct A11yLiveRegion {
    id: &'static str,
    message: SharedString,
}

impl A11yLiveRegion {
    fn new(id: &'static str, message: SharedString) -> Self {
        Self { id, message }
    }
}

impl IntoElement for A11yLiveRegion {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for A11yLiveRegion {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(self.id.into()))
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<Role> {
        Some(Role::Status)
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        write_live_region_node(node, &self.message);
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = px(0.).into();
        style.size.height = px(0.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

fn write_live_region_node(node: &mut gpui::accesskit::Node, message: &SharedString) {
    node.set_label(message.to_string());
    node.set_value(message.to_string());
    node.set_live(gpui::accesskit::Live::Polite);
    node.set_live_atomic();
}

fn floor_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}
fn previous_boundary(text: &str, index: usize) -> usize {
    let index = floor_boundary(text, index);
    text[..index]
        .char_indices()
        .next_back()
        .map(|(offset, _)| offset)
        .unwrap_or(0)
}
fn next_boundary(text: &str, index: usize) -> usize {
    let index = floor_boundary(text, index);
    text[index..]
        .char_indices()
        .nth(1)
        .map(|(offset, _)| index + offset)
        .unwrap_or(text.len())
}
fn utf16_to_utf8(text: &str, utf16_offset: usize) -> usize {
    let mut utf16 = 0;
    for (byte, ch) in text.char_indices() {
        if utf16 >= utf16_offset {
            return byte;
        }
        utf16 += ch.len_utf16();
        if utf16 > utf16_offset {
            return byte;
        }
    }
    text.len()
}
fn utf8_to_utf16(text: &str, utf8_offset: usize) -> usize {
    text[..floor_boundary(text, utf8_offset)]
        .encode_utf16()
        .count()
}

fn settle_smoke_markdown(app: &mut Inkling, window: &mut Window, cx: &mut Context<Inkling>) {
    let index = app.active.expect("smoke Markdown tab");
    let lease = app.tabs[index]
        .semantic_lease(cx)
        .expect("smoke Markdown lease");
    let executor = cx.background_executor().clone();
    lease.start(&executor);
    let key = lease.key;
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    executor
        .spawn(async move {
            _ = sender.send(lease.wait().await);
        })
        .detach();
    let snapshot = receiver
        .recv_timeout(Duration::from_secs(15))
        .expect("smoke worker finished");
    app.publish_open_semantics(key, snapshot, window, cx);
}

pub fn smoke_test(app: &mut Inkling, window: &mut Window, cx: &mut Context<Inkling>) {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        app.tabs.is_empty(),
        "a fresh window starts without an untitled tab"
    );
    assert_eq!(app.window_title_text().as_ref(), app_name());
    app.new_note(window, cx);
    let note_id = app.tabs.first().expect("Cmd+N creates a document").id;
    app.remove_tab(note_id, window, cx);
    assert!(
        app.tabs.is_empty(),
        "closing the last tab returns to the empty surface"
    );
    // The CI smoke harness points INKLING_DATA_DIR at a temporary directory.
    // Keep recovery behavior in memory so this flow does not depend on an
    // existing state file.
    let sample = include_str!("../examples/trial.md");
    let path = dir.path().join("sample.md");
    std::fs::write(&path, sample).unwrap();
    let (document, text) = Document::open(&path).unwrap();
    let id = app
        .new_tab(Some(document), Some(path.clone()), text, false, window, cx)
        .expect("smoke table host accepts the sample tab");
    let index = app.tab_index(id).unwrap();
    assert_eq!(app.tabs[index].text(cx), sample);
    for mode in [Mode::Source, Mode::Reading, Mode::Rich] {
        app.set_mode(mode, window, cx);
        assert_eq!(app.tabs[index].mode(cx), mode);
        assert_eq!(app.tabs[index].text(cx), sample);
    }

    // Rich -> Source -> Reading keeps the exact selected range, shares one
    // undo stack, and replaces the Reader snapshot when undo runs in Reading.
    let editor = app.tabs[index].editor.clone();
    app.set_mode(Mode::Rich, window, cx);
    assert!(editor.update(cx, |editor, cx| editor.find_text("试编辑手感", window, cx)));
    let before_format = app.tabs[index].text(cx);
    app.wrap_selection("**", "**", tr!("粗体", "Bold"), window, cx);
    let formatted = app.tabs[index].text(cx);
    assert_ne!(formatted, before_format);
    let formatted_selection = editor_source_selection(&editor, window, cx);
    assert!(!formatted_selection.is_empty());

    app.set_mode(Mode::Source, window, cx);
    assert_eq!(
        editor_source_selection(&editor, window, cx),
        formatted_selection
    );
    app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
    assert_eq!(
        editor_source_selection(&editor, window, cx),
        formatted_selection
    );
    let reader = app
        .reader
        .as_ref()
        .expect("Reading creates a Reader host")
        .entity
        .clone();
    assert_eq!(reader.read(cx).source(), formatted);
    assert_eq!(
        reader.read(cx).anchor_line("轻墨"),
        Some(0),
        "Reader resolves examples/trial.md's generated Unicode heading anchor"
    );
    assert!(
        reader.update(cx, |reader, cx| reader.jump_to_anchor("轻墨", cx)),
        "Reader jumps to examples/trial.md's generated Unicode heading anchor"
    );
    assert!(reader.read(cx).current_anchor_row().is_some());

    app.undo_active(window, cx);
    settle_smoke_markdown(app, window, cx);
    assert_eq!(app.tabs[index].mode(cx), Mode::Reading);
    assert_eq!(app.tabs[index].text(cx), sample);
    assert_eq!(reader.read(cx).source(), sample);
    app.redo_active(window, cx);
    settle_smoke_markdown(app, window, cx);
    assert_eq!(app.tabs[index].text(cx), formatted);
    assert_eq!(reader.read(cx).source(), formatted);
    app.undo_active(window, cx);
    settle_smoke_markdown(app, window, cx);
    assert_eq!(app.tabs[index].text(cx), sample);
    app.set_mode(Mode::Rich, window, cx);

    let changed = sample.replacen("[ ]", "[x]", 1);
    let editor = app.tabs[index].editor.clone();
    editor.update(cx, |editor, cx| editor.load(changed.clone(), window, cx));
    app.tabs[index]
        .document
        .clone()
        .unwrap()
        .save(&app.tabs[index].text(cx))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);

    let fold_path = dir.path().join("folds.md");
    let fold_source = "\
# Keep\n\
\n\
[reference][note] and footnote[^note].\n\
\n\
## Folded\n\
\n\
secret section\n\
\n\
[note]: reader-target.md#目标标题\n\
[^note]: 折叠区脚注\n\
\n\
### Target\n\
\n\
target body\n\
\n\
## Other\n\
\n\
tail\n";
    std::fs::write(&fold_path, fold_source).unwrap();
    let target_path = dir.path().join("reader-target.md");
    let target_source = "# 目标标题\n\nReader 跳转后正文保持原样。\n";
    std::fs::write(&target_path, target_source).unwrap();
    let (document, text) = Document::open(&fold_path).unwrap();
    let fold_id = app
        .new_tab(
            Some(document),
            Some(fold_path.clone()),
            text,
            false,
            window,
            cx,
        )
        .expect("smoke accepts the fold tab");
    let fold_index = app.tab_index(fold_id).unwrap();
    app.set_mode(Mode::Rich, window, cx);
    let fold_editor = app.tabs[fold_index].editor.clone();
    fold_editor.update(cx, |editor, cx| editor.jump_to_line(5, window, cx));
    app.toggle_heading_fold_at_cursor(window, cx);
    app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
    let fold_reader = app
        .reader
        .as_ref()
        .expect("fold tab has a Reader")
        .entity
        .clone();
    assert_eq!(
        fold_reader.read(cx).source(),
        fold_source,
        "Reader keeps the exact parsed source while folds are active"
    );
    let visible_lines = (0..fold_reader.read(cx).row_count())
        .filter_map(|row| fold_reader.read(cx).source_line(row))
        .collect::<BTreeSet<_>>();
    let source_line = |prefix: &str| {
        fold_source
            .lines()
            .position(|line| line.starts_with(prefix))
            .expect("fold fixture contains the expected line")
    };
    for hidden in [
        "secret section",
        "[note]:",
        "[^note]:",
        "### Target",
        "target body",
    ]
    .map(source_line)
    {
        assert!(
            !visible_lines.contains(&hidden),
            "folded source line {hidden} must not have a visible row"
        );
    }
    assert_eq!(
        fold_reader.read(cx).anchor_line("other"),
        Some(source_line("## Other")),
        "headings after a hidden section retain their original source line"
    );
    assert_eq!(
        fold_reader.read(cx).anchor_line("target"),
        Some(source_line("### Target"))
    );
    assert_eq!(
        fold_reader.read(cx).anchor_line("footnote-note"),
        Some(source_line("[^note]:"))
    );
    assert_eq!(std::fs::read_to_string(&fold_path).unwrap(), fold_source);
    match navigation::resolve_link(Some(&fold_path), "reader-target.md#目标标题", &[]) {
        Navigation::LocalFile { path, anchor, .. } => {
            assert_eq!(path, target_path);
            let (_, linked_text) = Document::open(&path).unwrap();
            assert_eq!(linked_text, target_source);
            let headings = destination_headings(&linked_text);
            assert_eq!(
                navigation::find_heading(&headings, anchor.as_deref().unwrap()),
                Some(1)
            );
        }
        other => panic!("unexpected local Reader link resolution: {other:?}"),
    }

    assert!(app.reveal_reader_target(
        &fold_reader,
        "target",
        crate::reader::ReaderTargetKind::Anchor,
        window,
        cx,
    ));
    assert!(!fold_editor.read(cx).heading_folded(4));
    assert_eq!(
        fold_reader
            .read(cx)
            .current_anchor_row()
            .and_then(|row| fold_reader.read(cx).source_line(row)),
        Some(11),
        "app-level unfolding reaches a heading inside a folded section"
    );
    fold_editor.update(cx, |editor, cx| editor.toggle_heading_fold(4, window, cx));
    app.ensure_reader(fold_index, window, cx);
    assert!(app.reveal_reader_target(
        &fold_reader,
        "footnote-note",
        crate::reader::ReaderTargetKind::Footnote,
        window,
        cx,
    ));
    assert!(!fold_editor.read(cx).heading_folded(4));
    assert_eq!(
        fold_reader
            .read(cx)
            .current_anchor_row()
            .and_then(|row| fold_reader.read(cx).source_line(row)),
        Some(9),
        "app-level unfolding reaches a footnote definition inside a folded section"
    );
    app.navigate_to_destination("#Keep", window, cx);
    assert!(fold_reader.read(cx).current_anchor_row().is_some());
    assert_eq!(fold_reader.read(cx).source(), fold_source);
    assert_eq!(std::fs::read_to_string(&fold_path).unwrap(), fold_source);
    app.set_mode(Mode::Rich, window, cx);
    app.activate_tab(index, window, cx);

    let math_path = dir.path().join("math.md");
    let math = "前面 $$\nx+y\n$$ 后面";
    std::fs::write(&math_path, math).unwrap();
    let (document, text) = Document::open(&math_path).unwrap();
    let math_id = app
        .new_tab(
            Some(document),
            Some(math_path.clone()),
            text,
            false,
            window,
            cx,
        )
        .expect("smoke table host accepts the math tab");
    let math_index = app.tab_index(math_id).unwrap();
    let math_editor = app.tabs[math_index].editor.clone();
    math_editor.update(cx, |editor, cx| editor.set_mode(Mode::Rich, window, cx));
    assert_eq!(
        math_editor.read(cx).mode(),
        Mode::Rich,
        "the formula remains editable in Native Rich"
    );
    assert_eq!(math_editor.read(cx).text(cx), math);
    app.activate_tab(index, window, cx);
    app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
    app.activate_tab(math_index, window, cx);
    app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
    app.activate_tab(index, window, cx);
    let host = app.reader.as_ref().expect("Reading tab owns a Reader");
    assert_eq!(host.tab_id, id);
    assert_eq!(host.entity.read(cx).source(), changed);
    app.set_mode(Mode::Rich, window, cx);
    app.tabs[math_index].document.as_mut().unwrap().can_replace = false;
    assert!(
        app.tabs[math_index]
            .document
            .as_ref()
            .unwrap()
            .save(&app.tabs[math_index].text(cx))
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&math_path).unwrap(), math);

    let table_path = dir.path().join("table-data-safety.md");
    let table_document =
        "# Before unrelated\n\n| H1 | H2 |\n| --- | --- |\n| a | b |\n\nAfter unrelated\n";
    std::fs::write(&table_path, table_document).unwrap();
    let (document, text) = Document::open(&table_path).unwrap();
    let table_id = app
        .new_tab(Some(document), Some(table_path), text, false, window, cx)
        .expect("smoke table host accepts the table tab");
    let table_index = app.tab_index(table_id).unwrap();
    let table_editor = app.tabs[table_index].editor.clone();
    table_editor.update(cx, |editor, cx| {
        editor.set_mode(Mode::Source, window, cx);
        editor.jump_to_line(3, window, cx);
    });
    app.open_table_editor(window, cx);
    let table = app
        .table_view
        .clone()
        .expect("cursor line opens the native table editor");
    let original_table = table.read(cx).source().to_owned();
    table.update(cx, |table, cx| {
        assert!(table.perform(crate::tables::TableOp::InsertRow, window, cx));
    });
    let after_row = table.read(cx).source().to_owned();
    assert_ne!(after_row, original_table);
    table.update(cx, |table, cx| {
        assert!(table.perform(crate::tables::TableOp::InsertColumn, window, cx));
    });
    let after_column = table.read(cx).source().to_owned();
    assert_ne!(after_column, after_row);
    assert_eq!(
        app.finish_table_editor(window, cx),
        TableFinish::Committed,
        "closing synchronously commits queued table operations"
    );
    let hosted = app.tabs[table_index].text(cx);
    assert!(hosted.starts_with("# Before unrelated\n"));
    assert!(hosted.ends_with("\nAfter unrelated\n"));
    let hosted_table = crate::tables::find_table(&hosted, hosted.find("| H1").unwrap()).unwrap();
    assert_eq!(&hosted[hosted_table.range.clone()], after_column);

    let second = dir.path().join("second.md");
    std::fs::write(&second, "# 第二章\n\n唯一搜索词 inkling-smoke-marker\n").unwrap();
    let scan = workspace::scan(dir.path()).unwrap();
    assert!(scan.iter().any(|entry| entry.path.ends_with("second.md")));
    assert!(
        !workspace::search(dir.path(), "inkling-smoke-marker", 10)
            .unwrap()
            .is_empty()
    );

    app.restore_recovery_tabs(
        Recovery {
            workspace: Some(dir.path().to_path_buf()),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: Some(math_path.clone()),
                text: "恢复草稿 inkling-smoke-marker\n".into(),
                format: Format::default(),
            }],
        },
        window,
        cx,
    );
    let recovered = app.active.and_then(|index| app.tabs.get(index)).unwrap();
    assert!(recovered.dirty);
    assert!(recovered.force_save_as);
    assert!(recovered.document.is_none());
    assert_eq!(recovered.path_hint.as_deref(), Some(math_path.as_path()));
    assert_eq!(std::fs::read_to_string(&math_path).unwrap(), math);
    app.activate_tab(index, window, cx);
    let snapshot = app
        .recovery_snapshot(cx)
        .expect("dirty tabs produce a recovery snapshot");
    assert!(
        snapshot
            .recovery
            .documents
            .iter()
            .any(
                |document| document.path.as_deref() == Some(math_path.as_path())
                    && document.text == "恢复草稿 inkling-smoke-marker\n"
            ),
        "an inactive recovered tab remains in the atomic recovery snapshot"
    );

    // Native smoke for source-line/frame continuity across document switches.
    // `viewport_anchor` is sampled only after a real GPUI layout, so a list reset
    // or a top-of-document fallback cannot pass by accident.
    let continuity_path = dir.path().join("tri-view-continuity.md");
    let mut continuity_source =
        String::from("# Start\n\nOverview paragraph with **strong** and `inline code`.\n\n");
    for index in 0..18 {
        continuity_source.push_str(&format!(
            "Opening paragraph {index} keeps enough measured rows above the pivot.\n\n"
        ));
    }
    continuity_source.push_str(
        "## First section\n\nOne paragraph before the code.\n\n```rust\nfn pivot_line() {}\nfn second_code_line() {}\n```\n\n| HeaderA | HeaderB |\n| --- | --- |\n| one | two |\n\n```mermaid\nflowchart LR\n  A --> B\n```\n\n## Tail\n\n",
    );
    for index in 0..18 {
        continuity_source.push_str(&format!(
            "Trailing paragraph {index} keeps the pivot scrollable after layout.\n\n"
        ));
    }
    continuity_source.push_str("final paragraph\n");
    std::fs::write(&continuity_path, &continuity_source).unwrap();
    let (document, text) = Document::open(&continuity_path).unwrap();
    let continuity_id = app
        .new_tab(
            Some(document),
            Some(continuity_path.clone()),
            text,
            false,
            window,
            cx,
        )
        .expect("smoke accepts the tri-view continuity tab");
    let continuity_index = app.tab_index(continuity_id).unwrap();
    app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
    let continuity_editor = app.tabs[continuity_index].editor.clone();
    let pivot_line = continuity_source
        .lines()
        .position(|line| line.contains("fn pivot_line"))
        .unwrap();
    let table_line = continuity_source
        .lines()
        .position(|line| line.starts_with("| HeaderA"))
        .unwrap();
    let continuity_anchor = crate::reader::ReaderViewportAnchor::new(pivot_line, 0.37);
    let continuity_reader = app
        .reader
        .as_ref()
        .expect("tri-view fixture has a Reader")
        .entity
        .clone();
    continuity_reader.update(cx, |reader, cx| {
        reader.scroll_to_anchor(continuity_anchor, cx);
    });

    let other_path = dir.path().join("tri-view-other.md");
    let mut other_source = String::from("# Other\n\n");
    for index in 0..20 {
        other_source.push_str(&format!("Other opening paragraph {index}.\n\n"));
    }
    other_source.push_str("Third target paragraph\n\n");
    for index in 0..20 {
        other_source.push_str(&format!("Other trailing paragraph {index}.\n\n"));
    }
    std::fs::write(&other_path, &other_source).unwrap();
    let (document, text) = Document::open(&other_path).unwrap();
    let other_id = app
        .new_tab(
            Some(document),
            Some(other_path.clone()),
            text,
            false,
            window,
            cx,
        )
        .expect("smoke accepts the second reading tab");
    let other_index = app.tab_index(other_id).unwrap();
    app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
    let other_target = other_source
        .lines()
        .position(|line| line.contains("Third target"))
        .unwrap();
    let other_anchor = crate::reader::ReaderViewportAnchor::new(other_target, 0.6);
    let shared_reader = app
        .reader
        .as_ref()
        .expect("second reading tab has a Reader")
        .entity
        .clone();
    shared_reader.update(cx, |reader, cx| {
        reader.scroll_to_anchor(other_anchor, cx);
    });
    let app_entity = cx.entity().clone();

    // `defer` runs synchronously after this update. The assertions below run
    // only after native GPUI layout, including real ListState item measurement.
    // Draws must stay outside `app_entity.update`: `window.draw` renders this
    // same `Inkling` entity and re-entering its lease panics in GPUI.
    window.defer(cx, move |window, cx| {
        window.draw(cx).clear(cx);
        app_entity.update(cx, |_app, cx| {
            let observed = shared_reader
                .update(cx, |reader, _| reader.viewport_anchor())
                .expect("second document has a measured viewport anchor");
            assert_eq!(observed.source_line, other_target);
            assert!(observed.intra_row > 0.1, "{observed:?}");
        });

        app_entity.update(cx, |app, cx| {
            app.activate_tab(continuity_index, window, cx);
        });
        window.draw(cx).clear(cx);
        app_entity.update(cx, |_app, cx| {
            let observed = shared_reader
                .update(cx, |reader, _| reader.viewport_anchor())
                .expect("continuity document has a measured viewport anchor");
            assert_eq!(
                observed.source_line, pivot_line,
                "Reading tab switch kept its source line"
            );
            assert!(observed.intra_row > 0.1, "{observed:?}");
        });

        let selection_before = app_entity.update(cx, |app, cx| {
            let selection_before = editor_source_selection(&continuity_editor, window, cx);
            app.set_mode(Mode::Source, window, cx);
            selection_before
        });
        window.draw(cx).clear(cx);
        app_entity.update(cx, |_app, cx| {
            assert_eq!(
                editor_source_selection(&continuity_editor, window, cx),
                selection_before,
                "Reading -> Source retained the logical source selection"
            );
            assert!(continuity_editor.update(cx, |editor, cx| {
                editor.find_text("strong", window, cx)
            }));
        });
        window.draw(cx).clear(cx);
        let selected_before = app_entity.update(cx, |_app, cx| {
            let selected_before = editor_source_selection(&continuity_editor, window, cx);
            assert!(!selected_before.is_empty());
            continuity_editor.update(cx, |editor, cx| {
                editor.restore_viewport_anchor(
                    crate::editor::ViewportAnchor {
                        source_line: table_line,
                        intra_row: 0.42,
                    },
                    cx,
                )
            });
            selected_before
        });
        window.draw(cx).clear(cx);
        app_entity.update(cx, |app, cx| {
            app.set_mode(Mode::Reading, window, cx);
    settle_smoke_markdown(app, window, cx);
        });
        window.draw(cx).clear(cx);
        app_entity.update(cx, |_app, cx| {
            assert_eq!(
                editor_source_selection(&continuity_editor, window, cx),
                selected_before,
                "Source -> Reading retained a nonempty logical selection"
            );
            let source_to_reading = shared_reader
                .update(cx, |reader, _| reader.viewport_anchor())
                .expect("Reader relayouts after entering from Source");
            assert_eq!(
                source_to_reading.source_line, table_line,
                "Source -> Reading used the editor's top source line"
            );
            assert!(
                source_to_reading.intra_row > 0.05,
                "{source_to_reading:?}"
            );
        });

        app_entity.update(cx, |app, cx| {
            app.set_mode(Mode::Source, window, cx);
        });
        window.draw(cx).clear(cx);
        app_entity.update(cx, |_app, cx| {
            let returned =
                continuity_editor.update(cx, |editor, cx| editor.viewport_anchor(cx));
            assert_eq!(
                returned.source_line, table_line,
                "Reading -> Source restored the Reader source line"
            );
            assert_eq!(
                editor_source_selection(&continuity_editor, window, cx),
                selected_before,
                "Reading -> Source retained the nonempty logical selection"
            );
        });

        app_entity.update(cx, |app, cx| {
            app.activate_tab(other_index, window, cx);
        });
        window.draw(cx).clear(cx);
        app_entity.update(cx, |_app, cx| {
            let observed = shared_reader
                .update(cx, |reader, _| reader.viewport_anchor())
                .expect("returning to the second document keeps its Reader");
            assert_eq!(observed.source_line, other_target);
            assert!(observed.intra_row > 0.1, "{observed:?}");
        });
        drop(dir);
        println!(
            "Inkling: tri-view source-line continuity, real Reader layout/frame retention, document switches, cross-view selection/undo, folds, exact mode fallback, atomic save, recovery state, workspace scan/search passed; no global recovery writes"
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{TableOp, TablePatch, apply, find_table};
    use gpui::{KeyUpEvent, PlatformInput, TestAppContext, VisualTestContext};

    #[cfg(debug_assertions)]
    #[path = "i18n_layout_tests.rs"]
    mod i18n_layout_tests;

    static APP_DATA_DIR_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn app_data_dir_guard() -> std::sync::MutexGuard<'static, ()> {
        APP_DATA_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct RestoreAppDataDir(Option<std::ffi::OsString>);

    impl Drop for RestoreAppDataDir {
        fn drop(&mut self) {
            unsafe {
                if let Some(value) = self.0.take() {
                    std::env::set_var("INKLING_DATA_DIR", value);
                } else {
                    std::env::remove_var("INKLING_DATA_DIR");
                }
            }
        }
    }

    fn press_activation_key(cx: &mut VisualTestContext, key: &str) {
        let os = cx.update(|_, cx| cx.platform_info().os);
        let keystroke = gpui::Keystroke::parse_with_os(key, os).unwrap();
        cx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        });
        cx.run_until_parked();
    }

    fn settle_app(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.activate_window();
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        }
    }

    #[test]
    fn production_native_rich_preserves_ime_reverse_selection_and_shared_history() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let source = "# Heading\n\n甲乙丙";
        let start = source.find('甲').unwrap();
        let end = source.len();
        let mut app = TestAppContext::single();
        app.update(bind_keys);
        let (view, mut cx) = app.add_window_view(Inkling::new);

        let editor = cx.update_window_entity(&view, |app, window, cx| {
            window.activate_window();
            app.new_tab(None, None, source.into(), false, window, cx)
                .unwrap();
            let tab = app.active_tab().unwrap();
            assert_eq!(
                tab.editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            assert!(tab.editor.read(cx).focus_handle(cx).is_focused(window));
            tab.editor.clone()
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("ctrl-end shift-home");
        assert_eq!(
            editor.read_with(&cx.cx, |editor, _| editor.mode_entry_selection()),
            (end, start)
        );

        cx.update_window_entity(&view, |app, window, cx| {
            editor.update(cx, |editor, cx| {
                EntityInputHandler::replace_and_mark_text_in_range(
                    editor,
                    None,
                    "pin",
                    Some(3..3),
                    window,
                    cx,
                );
                assert_eq!(editor.text(cx), "# Heading\n\npin");
                assert_eq!(editor.persistable_text(cx), source);
            });
            app.set_mode(Mode::Reading, window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(app.find_reader(cx).unwrap().read(cx).source(), source);
            app.set_mode(Mode::Source, window, cx);
            app.set_mode(Mode::Rich, window, cx);
            let editor = editor.read(cx);
            assert_eq!(
                editor.rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            assert_eq!(editor.mode_entry_selection(), (end, start));
            assert!(editor.focus_handle(cx).is_focused(window));
            assert!(!editor.can_undo());
        });

        cx.update_window_entity(&editor, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                "pin",
                Some(3..3),
                window,
                cx,
            );
            EntityInputHandler::replace_text_in_range(editor, None, "新", window, cx);
            EntityInputHandler::unmark_text(editor, window, cx);
            assert_eq!(editor.persistable_text(cx), "# Heading\n\n新");
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.set_mode(Mode::Source, window, cx);
            app.undo_active(window, cx);
            assert_eq!(editor.read(cx).persistable_text(cx), source);
            assert_eq!(editor.read(cx).mode_entry_selection(), (end, start));
            app.redo_active(window, cx);
            assert_eq!(editor.read(cx).persistable_text(cx), "# Heading\n\n新");
            app.set_mode(Mode::Rich, window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(
                editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
            app.undo_active(window, cx);
            assert_eq!(editor.read(cx).persistable_text(cx), source);
        });
    }

    #[test]
    fn production_native_inline_table_escape_reaches_following_text_or_virtual_tail() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        for (source, expected) in [
            (
                "A|B\n-|-\n|one|two|\n\nAfter",
                "A|B\n-|-\n|one|two|\n\n外After",
            ),
            ("A|B\n-|-\n|one|two|\n", "A|B\n-|-\n|one|two|\n\n外"),
            (
                "> A|B\r\n> -|-\r\n> |one|two|",
                "> A|B\r\n> -|-\r\n> |one|two|\r\n\r\n外",
            ),
        ] {
            let mut app = TestAppContext::single();
            app.update(bind_keys);
            let (view, mut cx) = app.add_window_view(Inkling::new);
            let editor = cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(None, None, source.into(), false, window, cx)
                    .unwrap();
                app.sidebar.open_search();
                app.active_tab().unwrap().editor.clone()
            });
            settle_app(&mut cx);
            let point = editor.read_with(&cx.cx, |editor, _| {
                editor
                    .table_cell_bounds(0, 1, 1)
                    .expect("painted last cell")
                    .center()
            });
            cx.simulate_click(point, Default::default());
            let two = source.find("two").unwrap();
            assert!(
                (two..=two + 3).contains(
                    &editor.read_with(&cx.cx, |editor, _| editor.mode_entry_selection().1)
                )
            );
            cx.simulate_keystrokes("escape");
            settle_app(&mut cx);
            assert!(view.read_with(&cx.cx, |app, _| app.sidebar.search_open()));
            let target = source.find("After").unwrap_or(source.len());
            cx.update_window_entity(&editor, |editor, window, cx| {
                assert_eq!(editor.mode_entry_selection(), (target, target));
                assert!(editor.focus_handle(cx).is_focused(window));
                assert_eq!(editor.persistable_text(cx), source);
                assert!(!editor.can_undo());
            });
            cx.simulate_input("外");
            assert_eq!(editor.read_with(&cx.cx, Editor::persistable_text), expected);
            cx.update_window_entity(&view, |app, window, cx| {
                app.undo_active(window, cx);
                assert_eq!(editor.read(cx).persistable_text(cx), source);
                assert!(!editor.read(cx).can_undo());
            });
            cx.simulate_keystrokes("escape");
            assert!(!view.read_with(&cx.cx, |app, _| app.sidebar.search_open()));
        }
    }

    #[test]
    fn production_native_rich_inline_and_panel_table_edits_share_undo() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let source = "Before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nAfter";
        let mut app = TestAppContext::single();
        app.update(bind_keys);
        let (view, mut cx) = app.add_window_view(Inkling::new);
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            window.activate_window();
            app.new_tab(None, None, source.into(), false, window, cx)
                .unwrap();
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.jump_to_line(5, window, cx));
            assert_eq!(
                editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            editor
        });
        settle_app(&mut cx);
        let inline_cell = editor.read_with(&cx.cx, |editor, _| {
            editor
                .table_cell_bounds(2, 1, 0)
                .expect("painted first body cell")
        });
        cx.simulate_click(inline_cell.center(), Default::default());
        settle_app(&mut cx);
        let first = source.find("one").unwrap();
        assert!(
            (first..=first + "one".len())
                .contains(&editor.read_with(&cx.cx, |editor, _| editor.mode_entry_selection().1))
        );
        cx.simulate_keystrokes("tab");
        settle_app(&mut cx);
        let second = source.find("two").unwrap() + "two".len();
        assert_eq!(
            editor.read_with(&cx.cx, |editor, _| editor.mode_entry_selection()),
            (second, second)
        );
        cx.simulate_keystrokes("shift-tab");
        let first_end = first + "one".len();
        assert_eq!(
            editor.read_with(&cx.cx, |editor, _| editor.mode_entry_selection()),
            (first_end, first_end)
        );
        cx.simulate_keystrokes("tab");
        cx.simulate_input("内");
        assert_eq!(
            editor.read_with(&cx.cx, |editor, cx| editor.persistable_text(cx)),
            source.replacen("| two |", "| two内 |", 1)
        );
        cx.simulate_keystrokes("escape");
        cx.update_window_entity(&view, |app, window, cx| {
            app.undo_active(window, cx);
            assert_eq!(editor.read(cx).persistable_text(cx), source);
            app.open_table_editor(window, cx);
            assert!(app.table_view.is_some());
        });
        settle_app(&mut cx);
        cx.simulate_input("改");
        cx.update_window_entity(&view, |app, window, cx| {
            app.close_table_editor(window, cx);
            assert!(app.table_view.is_none());
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
            assert_eq!(
                editor.read(cx).persistable_text(cx),
                source.replacen("| two |", "| two改 |", 1)
            );
            app.set_mode(Mode::Source, window, cx);
            app.undo_active(window, cx);
            assert_eq!(editor.read(cx).persistable_text(cx), source);
        });
    }

    // Regression: a real Escape typed while the focused element is the panel's
    // Zorite cell editor used to resolve to `zorite_editor::Dismiss` and stop
    // propagation before `TableView::capture_key_down` ran. With the production
    // keymap the table-scoped binding must instead commit the pending cell and
    // close the surface, as one undoable edit that restores focus.
    #[test]
    fn production_native_panel_table_real_escape_commits_cell_and_undo_is_exact() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let source = "Before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nAfter";
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            window.activate_window();
            app.new_tab(None, None, source.into(), false, window, cx)
                .unwrap();
            let editor = app.active_tab().unwrap().editor.clone();
            app.set_mode(Mode::Source, window, cx);
            editor.update(cx, |editor, cx| editor.jump_to_line(5, window, cx));
            app.open_table_editor(window, cx);
            assert!(app.table_view.is_some(), "table panel opens");
            editor
        });
        settle_app(&mut cx);

        // The panel selected the `one` cell and focused its cell editor. This
        // typed text is pending in the cell, not yet applied to the document.
        cx.simulate_input("X");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert!(
                app.table_view.is_some(),
                "pending input keeps the panel open"
            );
            assert_eq!(
                app.active_tab().unwrap().persistable_text(cx),
                source,
                "the pending cell edit has not reached the document yet"
            );
        });

        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        let expected = source.replacen("| one |", "| oneX |", 1);
        view.read_with(&cx.cx, |app, cx| {
            assert!(
                app.table_view.is_none(),
                "real Escape closes the table panel"
            );
            assert_eq!(
                app.active_tab().unwrap().persistable_text(cx),
                expected,
                "Patch commits before Dismiss clears the surface"
            );
        });
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(
                editor.read(cx).focus_handle(cx).is_focused(window),
                "focus returns to the document editor"
            );
            app.undo_active(window, cx);
            assert_eq!(
                editor.read(cx).persistable_text(cx),
                source,
                "the committed cell is one exact undo step"
            );
        });
    }

    // Regression: `|one|` under three header columns paints two trailing
    // virtual body cells that share the body line's end byte. Opening the panel
    // from the third cell must keep logical column 2 instead of collapsing to
    // the first missing column. This drives the real App menu and panel path.
    #[test]
    fn production_app_right_click_opens_panel_on_the_clicked_virtual_cell() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let source = "| A | B | C |\n|---|---|---|\n|one|";
        #[cfg(debug_assertions)]
        let expected = "| A | B | C |\n|---|---|---|\n|one|  | X |";
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        cx.simulate_resize(size(px(1000.), px(700.)));
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            window.activate_window();
            app.new_tab(None, None, source.into(), false, window, cx)
                .unwrap();
            let editor = app.active_tab().unwrap().editor.clone();
            assert_eq!(
                editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            editor
        });
        settle_app(&mut cx);

        // Right-click the painted third body cell; the panel must reopen there.
        let third_cell = editor.read_with(&cx.cx, |editor, _| {
            editor
                .table_cell_bounds(0, 1, 2)
                .expect("painted third body cell")
                .center()
        });
        cx.simulate_mouse_down(third_cell, MouseButton::Right, Default::default());
        cx.simulate_mouse_up(third_cell, MouseButton::Right, Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(
                app.active_tab().unwrap().persistable_text(cx),
                source,
                "right-clicking the virtual cell does not edit table source"
            );
        });

        #[cfg(debug_assertions)]
        {
            let options = cx
                .debug_bounds("table-context-options-group")
                .expect("table options group");
            cx.simulate_click(options.center(), Default::default());
            settle_app(&mut cx);
            let open = cx
                .debug_bounds("table-context-open-cell-editor")
                .expect("open cell editor item");
            cx.simulate_click(open.center(), Default::default());
            settle_app(&mut cx);
            view.read_with(&cx.cx, |app, cx| {
                assert!(
                    app.table_view.is_some(),
                    "the grouped menu opens the table panel"
                );
                assert_eq!(
                    app.active_tab().unwrap().persistable_text(cx),
                    source,
                    "opening the panel does not edit table source"
                );
            });

            // Typing is pending in the panel; Escape commits it as one undo step.
            cx.simulate_input("X");
            settle_app(&mut cx);
            view.read_with(&cx.cx, |app, cx| {
                assert!(
                    app.table_view.is_some(),
                    "pending input keeps the panel open"
                );
                assert_eq!(
                    app.active_tab().unwrap().persistable_text(cx),
                    source,
                    "the pending cell edit has not reached the document yet"
                );
            });
            cx.simulate_keystrokes("escape");
            settle_app(&mut cx);
            view.read_with(&cx.cx, |app, cx| {
                assert!(app.table_view.is_none(), "Escape closes the table panel");
                assert_eq!(
                    app.active_tab().unwrap().persistable_text(cx),
                    expected,
                    "the edit lands in the third, not the second, virtual column"
                );
            });
            cx.update_window_entity(&view, |app, window, cx| {
                assert!(
                    editor.read(cx).focus_handle(cx).is_focused(window),
                    "keyboard focus returns to the document editor"
                );
                app.undo_active(window, cx);
                assert_eq!(
                    editor.read(cx).persistable_text(cx),
                    source,
                    "one exact undo restores the original short row"
                );
            });
        }
    }

    // Evidence for the composition path of the design: the first Escape must
    // discard live IME preedit (as Zorite's own Dismiss does) and keep the panel
    // open. A second Escape then closes it without committing the preedit.
    #[test]
    fn production_native_panel_table_first_escape_cancels_composition() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let source = "Before\n\n| A | B |\n| --- | --- |\n| one | two |\n\nAfter";
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            window.activate_window();
            app.new_tab(None, None, source.into(), false, window, cx)
                .unwrap();
            let editor = app.active_tab().unwrap().editor.clone();
            app.set_mode(Mode::Source, window, cx);
            editor.update(cx, |editor, cx| editor.jump_to_line(5, window, cx));
            app.open_table_editor(window, cx);
            assert!(app.table_view.is_some());
            editor
        });
        settle_app(&mut cx);

        let cell_editor = cx.update_window_entity(&view, |app, window, cx| {
            let table = app.table_view.clone().expect("table panel open");
            let cell = table.read(cx).cell_editor_for_test();
            cell.update(cx, |editor, cx| {
                EntityInputHandler::replace_and_mark_text_in_range(
                    editor,
                    None,
                    "pin",
                    Some(3..3),
                    window,
                    cx,
                );
            });
            assert!(cell.read(cx).is_composing(), "IME composition is live");
            cell
        });

        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert!(
                app.table_view.is_some(),
                "first Escape cancels composition instead of closing"
            );
            assert_eq!(
                app.active_tab().unwrap().persistable_text(cx),
                source,
                "the unconfirmed preedit never reaches the document"
            );
        });
        cell_editor.read_with(&cx.cx, |editor, _| {
            assert!(!editor.is_composing(), "preedit was discarded");
            assert_eq!(editor.text(), "one", "cell text is restored");
        });

        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert!(app.table_view.is_none(), "second Escape closes the panel");
            assert_eq!(app.active_tab().unwrap().persistable_text(cx), source);
        });
        cx.update_window_entity(&view, |_app, window, cx| {
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
        });
    }

    #[test]
    fn production_native_rich_reloads_short_markdown_at_its_viewport() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let path = tmp.path().canonicalize().unwrap().join("Note.md");
        let source = (0..52)
            .map(|line| format!("Paragraph {line}.\n\n"))
            .collect::<String>();
        let replacement = source.replacen("Paragraph 51.", "Updated last paragraph.", 1);
        assert!(source.len() < 2048);
        std::fs::write(&path, &source).unwrap();
        let mut app = TestAppContext::single();
        app.update(bind_keys);
        let (view, mut cx) = app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_path(path.clone(), None, window, cx);
        });
        settle_app(&mut cx);
        let editor = view.read_with(&cx.cx, |app, _| app.active_tab().unwrap().editor.clone());
        let top = crate::editor::ViewportAnchor {
            source_line: 20,
            intra_row: 0.35,
        };
        let before = cx.update_window_entity(&editor, |editor, window, cx| {
            assert_eq!(
                editor.rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            EntityInputHandler::set_selected_text_range(editor, 5..9, window, cx);
            editor.restore_viewport_anchor(top, cx);
            assert_eq!(editor.mode_entry_selection(), (5, 9));
            editor.viewport_anchor(cx)
        });
        assert_eq!(before.source_line, top.source_line);
        assert!((before.intra_row - top.intra_row).abs() < 0.02);

        std::fs::write(&path, &replacement).unwrap();
        cx.executor().advance_clock(Duration::from_secs(3));
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            let tab = app.active_tab().unwrap();
            assert_eq!(tab.path(), Some(path.as_path()));
            assert_eq!(tab.editor, editor);
            assert_eq!(tab.persistable_text(cx), replacement);
            assert!(!tab.dirty && !tab.external_changed);
            editor.update(cx, |editor, cx| {
                assert_eq!(
                    editor.rich_surface(),
                    Some(crate::editor::RichSurface::Native)
                );
                assert_eq!(editor.mode_entry_selection(), (0, 0));
                assert!(editor.focus_handle(cx).is_focused(window));
                let after = editor.viewport_anchor(cx);
                assert_eq!(after.source_line, before.source_line);
                assert!(
                    (after.intra_row - before.intra_row).abs() < 0.02,
                    "{after:?}"
                );
            });
        });
    }

    #[test]
    fn production_source_open_defers_the_index_then_outline_and_fold_share_one_parse() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let path = temp.path().join("source-open.md");
        let source = "# Head\n\nBody.\n\n## Next\n\n| A | B |\n| --- | --- |\n| one | two |\n";
        fs::write(&path, source).unwrap();
        let path = path.canonicalize().unwrap();
        let (document, text) = Document::open(&path).unwrap();
        let mut app = TestAppContext::single();
        app.update(bind_keys);
        let (view, cx) = app.add_window_view(Inkling::new);
        let lease = cx.update_window_entity(&view, |app, window, cx| {
            window.activate_window();
            app.probe = Some(Probe {
                path: path.clone(),
                source: true,
                exercise: false,
                keep_open: true,
                started: Instant::now(),
            });
            app.new_tab(Some(document), Some(path.clone()), text, false, window, cx)
                .unwrap();
            let index = app.active.unwrap();
            assert_eq!(app.tabs[index].mode(cx), Mode::Source);
            let editor = app.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| {
                assert!(editor.native_index_is_dirty());
                assert_eq!(editor.persistable_text(cx), source);
            });
            app.tabs[index].semantic_lease(cx).unwrap()
        });
        assert_eq!(lease.parser_counts(), (0, 0));
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        view.read_with(&cx.cx, |app, cx| {
            let editor = app.active_tab().unwrap().editor.read(cx);
            assert_eq!(editor.mode(), Mode::Source);
            assert_eq!(editor.persistable_text(cx), source);
            assert!(editor.native_index_is_dirty());
        });
        assert_eq!(
            lease.parser_counts(),
            (0, 0),
            "the first Source paint must not build the Native index"
        );

        // The production outline debounce is the first structure request. The
        // lazy load marked this committed revision for Native demand, so the
        // same worker pass can serve folding and a later Rich switch.
        cx.executor().advance_clock(Duration::from_millis(220));
        cx.run_until_parked();
        assert!(lease.ready().is_some());
        assert_eq!(lease.parser_counts(), (1, 0));

        cx.update_window_entity(&view, |app, window, cx| {
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| {
                EntityInputHandler::set_selected_text_range(editor, 2..2, window, cx);
            });
            app.toggle_heading_fold_at_cursor(window, cx);
            assert_eq!(editor.read(cx).folded_heading_lines(), [0]);
            assert!(!editor.read(cx).native_index_is_dirty());
            app.set_mode(Mode::Rich, window, cx);
            assert_eq!(editor.read(cx).mode(), Mode::Rich);
            assert_eq!(editor.read(cx).heading_level(0), Some(1));
            assert_eq!(editor.read(cx).heading_level(4), Some(2));
            assert_eq!(editor.read(cx).persistable_text(cx), source);
        });
        assert_eq!(
            lease.parser_counts(),
            (1, 0),
            "outline, folding and Rich entry must share one same-revision parse"
        );
    }

    #[test]
    fn c3c_1b_explicit_source_folds_share_the_inflight_index_and_cancel_on_edit() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        for cancel_by_typing in [false, true] {
            let mut app = TestAppContext::single();
            app.update(bind_keys);
            let (view, cx) = app.add_window_view(Inkling::new);
            let source = "# Outer\n\n## Inner\n\nBody.\n\n# After\n\nLast body.\n";
            let (lease, editor) = cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(None, None, source.into(), false, window, cx);
                app.set_mode(Mode::Source, window, cx);
                let index = app.active.unwrap();
                let editor = app.tabs[index].editor.clone();
                let start = source.find("Body").unwrap();
                editor.update(cx, |editor, cx| {
                    editor.replace_bytes(start..start, "Edited ", window, cx)
                });
                let lease = app.tabs[index].semantic_lease(cx).unwrap();
                assert_eq!(lease.parser_counts(), (0, 0));
                (lease, editor)
            });
            let (parked, release, worker) = lease.test_start_worker_paused(true);
            parked.recv_timeout(Duration::from_secs(5)).unwrap();
            let baseline = cx.update_window_entity(&view, |app, window, cx| {
                // The queued Changed for this same editor revision is part of
                // the test: it must not cancel the exact fold request.
                let start = lease.source.find("Edited").unwrap();
                editor.update(cx, |editor, cx| {
                    editor.replace_bytes(start..start + 6, "Edited", window, cx)
                });
                app.toggle_heading_fold_at_cursor(window, cx);
                app.set_all_heading_folds(true, window, cx);
                assert!(app.pending_fold.is_some());
                assert!(editor.read(cx).folded_heading_lines().is_empty());
                assert_eq!(lease.parser_counts(), (0, 0));
                app.active_tab().unwrap().revision
            });
            cx.run_until_parked();
            view.read_with(&cx.cx, |app, _| {
                assert!(app.active_tab().unwrap().revision > baseline);
                assert!(app.pending_fold.is_some());
            });
            if cancel_by_typing {
                cx.simulate_input("typing");
                view.read_with(&cx.cx, |app, cx| {
                    assert!(app.pending_fold.is_none());
                    assert!(
                        app.active_tab()
                            .unwrap()
                            .persistable_text(cx)
                            .contains("Editedtyping")
                    );
                });
            }
            release.send(()).unwrap();
            worker.join().unwrap();
            cx.run_until_parked();
            cx.update_window_entity(&view, |app, window, cx| {
                let tab = app.active_tab().unwrap();
                assert_eq!(tab.mode(cx), Mode::Source);
                assert!(app.pending_fold.is_none());
                if cancel_by_typing {
                    assert!(editor.read(cx).folded_heading_lines().is_empty());
                } else {
                    assert_eq!(editor.read(cx).folded_heading_lines(), [0, 2, 6]);
                    assert_eq!(tab.persistable_text(cx), lease.source.as_ref());
                    let heading_end = lease.source.find('\n').unwrap();
                    assert_eq!(
                        editor.read(cx).selection_range(cx),
                        heading_end..heading_end,
                        "explicit Source folding still seats a hidden caret on the heading line"
                    );
                    app.set_all_heading_folds(false, window, cx);
                    assert!(editor.read(cx).folded_heading_lines().is_empty());
                }
            });
            assert_eq!(lease.parser_counts(), (1, 0));
        }
    }

    #[test]
    fn c3c_1b_reading_fold_keeps_parent_folded_and_old_painted_request_is_idempotent() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let source = "# Outer\n\n## Inner\n\nBody.\n\n# After\n";
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, source.into(), false, window, cx);
            app.set_mode(Mode::Reading, window, cx);
            app.active_tab().unwrap().editor.clone()
        });
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, window, cx| {
            let reader = app.find_reader(cx).unwrap();
            let painted = FoldTarget::Painted {
                line: 0,
                was_folded: false,
                display: reader.read(cx).display_revision(),
            };
            app.request_explicit_fold(painted, window, cx);
            assert!(editor.read(cx).heading_folded(0));
            app.request_explicit_fold(painted, window, cx);
            assert!(editor.read(cx).heading_folded(0));

            editor.update(cx, |editor, cx| {
                let inside = source.find("Inner").unwrap();
                EntityInputHandler::set_selected_text_range(editor, inside..inside, window, cx);
            });
            app.toggle_heading_fold_at_cursor(window, cx);
            assert_eq!(editor.read(cx).folded_heading_lines(), [0, 2]);
            assert_eq!(app.reader.as_ref().unwrap().folded_heads, [0, 2]);
            assert_eq!(app.active_tab().unwrap().persistable_text(cx), source);
            assert!(!editor.read(cx).can_undo());
        });
    }

    #[test]
    fn c3b_released_equal_bytes_keep_the_owned_index() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let (lease, editor) = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Same\n\nBody.\n".into(), false, window, cx);
            app.set_mode(Mode::Source, window, cx);
            let index = app.active.unwrap();
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            app.request_open_semantics(index, window, cx);
            (lease, app.tabs[index].editor.clone())
        });
        cx.run_until_parked();
        assert!(lease.ready().is_some());
        cx.update_window_entity(&view, |app, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.replace_bytes(2..6, "Same", window, cx)
            });
            assert!(editor.read(cx).native_index_is_dirty());
            let index = app.active.unwrap();
            assert_eq!(app.tabs[index].semantic_lease(cx).unwrap().key, lease.key);
            app.set_mode(Mode::Rich, window, cx);
            assert_eq!(editor.read(cx).mode(), Mode::Rich);
            assert!(!editor.read(cx).native_index_is_dirty());
            assert_eq!(editor.read(cx).heading_level(0), Some(1));
        });
        assert_eq!(lease.parser_counts(), (1, 0));
    }

    #[test]
    fn c3b_released_source_typing_and_undo_distinguish_a_published_revision() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        for publish_typed_revision in [false, true] {
            let mut app = TestAppContext::single();
            app.update(bind_keys);
            let (view, cx) = app.add_window_view(Inkling::new);
            let text = "# Head\n\nBody.\n";
            let caret = text.find("Body").unwrap() + 1;
            let (initial, editor) = cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(None, None, text.into(), false, window, cx);
                app.set_mode(Mode::Source, window, cx);
                let index = app.active.unwrap();
                let editor = app.tabs[index].editor.clone();
                editor.update(cx, |editor, cx| {
                    EntityInputHandler::set_selected_text_range(editor, caret..caret, window, cx);
                });
                let initial = app.tabs[index].semantic_lease(cx).unwrap();
                app.request_open_semantics(index, window, cx);
                (initial, editor)
            });
            cx.run_until_parked();
            assert!(initial.ready().is_some());
            let typed_text = if publish_typed_revision {
                cx.simulate_input("x");
                "# Head\n\nBxody.\n"
            } else {
                cx.simulate_input("\n");
                "# Head\n\nB\nody.\n"
            };
            assert_eq!(
                editor.read_with(&cx.cx, |editor, app| editor.persistable_text(app)),
                typed_text
            );
            if publish_typed_revision {
                let typed = cx.update_window_entity(&view, |app, window, cx| {
                    let index = app.active.unwrap();
                    app.request_open_semantics(index, window, cx);
                    app.tabs[index].semantic_lease(cx).unwrap()
                });
                cx.run_until_parked();
                assert!(typed.ready().is_some());
                assert_ne!(typed.key, initial.key);
            }
            let restored = cx.update_window_entity(&view, |app, window, cx| {
                app.undo_active(window, cx);
                let index = app.active.unwrap();
                assert_eq!(app.tabs[index].persistable_text(cx), text);
                let restored = app.tabs[index].semantic_lease(cx).unwrap();
                assert_eq!(restored.key != initial.key, publish_typed_revision);
                app.set_mode(Mode::Rich, window, cx);
                restored
            });
            cx.run_until_parked();
            editor.read_with(&cx.cx, |editor, cx| {
                assert_eq!(editor.mode(), Mode::Rich);
                assert_eq!(editor.heading_level(0), Some(1));
                assert_eq!(editor.navigation_selection(cx), caret..caret);
                assert_eq!(editor.persistable_text(cx), text);
            });
            assert_eq!(initial.parser_counts(), (1, 0));
            assert_eq!(restored.parser_counts(), (1, 0));
        }
    }

    #[test]
    fn c3b_inflight_rich_entry_keeps_source_and_reading_until_owned_index_arrives() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        for (from, cancel_by_typing) in [
            (Mode::Source, false),
            (Mode::Reading, false),
            (Mode::Source, true),
        ] {
            let mut app = TestAppContext::single();
            let (view, cx) = app.add_window_view(Inkling::new);
            let text = "---\ntitle: Native\n---\n\n# Title\n\nBody.\n";
            let (lease, editor, selection) = cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(None, None, text.into(), false, window, cx);
                app.set_mode(Mode::Source, window, cx);
                let index = app.active.unwrap();
                let editor = app.tabs[index].editor.clone();
                let start = text.find("Body").unwrap();
                editor.update(cx, |editor, cx| {
                    editor.replace_bytes(start..start, "New ", window, cx);
                    EntityInputHandler::set_selected_text_range(
                        editor,
                        start..start + 3,
                        window,
                        cx,
                    );
                });
                let lease = app.tabs[index].semantic_lease(cx).unwrap();
                assert_eq!(lease.parser_counts(), (0, 0));
                let selection = editor.read(cx).mode_entry_selection();
                (lease, editor, selection)
            });
            let (parked, release, worker) = lease.test_start_worker_paused(true);
            parked.recv_timeout(Duration::from_secs(5)).unwrap();
            cx.update_window_entity(&view, |app, window, cx| {
                app.set_mode(from, window, cx);
                app.set_mode(Mode::Rich, window, cx);
                assert_eq!(editor.read(cx).mode(), from);
                assert_eq!(editor.read(cx).mode_entry_selection(), selection);
                assert_eq!(lease.parser_counts(), (0, 0));
                let first = app.pending_rich.as_ref().expect("Rich waiting").request;
                app.set_mode(from, window, cx);
                assert!(
                    app.pending_rich.is_none(),
                    "an explicit request for the current view cancels Rich"
                );
                app.set_mode(Mode::Rich, window, cx);
                assert_ne!(
                    app.pending_rich.as_ref().expect("latest Rich").request,
                    first
                );
            });
            cx.run_until_parked();
            editor.read_with(&cx.cx, |editor, _| assert_eq!(editor.mode(), from));
            if cancel_by_typing {
                cx.simulate_input("typing");
                view.read_with(&cx.cx, |app, cx| {
                    assert!(app.pending_rich.is_none());
                    assert!(
                        app.active_tab()
                            .unwrap()
                            .persistable_text(cx)
                            .contains("typing Body.")
                    );
                });
            }
            release.send(()).unwrap();
            worker.join().unwrap();
            cx.run_until_parked();
            editor.read_with(&cx.cx, |editor, cx| {
                if cancel_by_typing {
                    assert_eq!(editor.mode(), Mode::Source);
                    assert!(editor.persistable_text(cx).contains("typing Body."));
                } else {
                    assert_eq!(editor.mode(), Mode::Rich);
                    assert_eq!(
                        editor.rich_surface(),
                        Some(crate::editor::RichSurface::Native)
                    );
                    assert_eq!(editor.mode_entry_selection(), selection);
                    assert!(editor.persistable_text(cx).contains("New Body."));
                }
            });
            view.read_with(&cx.cx, |app, _| assert!(app.pending_rich.is_none()));
            assert_eq!(lease.parser_counts(), (1, 0));
        }
    }

    #[test]
    fn c3b_late_native_mode_demand_is_resolved_before_worker_release() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        // This edit can rebase for display but punctuation prevents it
        // from certifying the new exact index before late demand arrives.
        let text = "---\ntitle: Native\n---\n\nBody? words.\n";
        let start = text.find("Body").unwrap();
        let (lease, editor) = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, text.into(), false, window, cx);
            let index = app.active.unwrap();
            let editor = app.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| {
                assert_eq!(
                    editor.rich_surface(),
                    Some(crate::editor::RichSurface::Native)
                );
                editor.replace_bytes(start + 1..start + 1, "x", window, cx);
                assert!(
                    !editor.native_index_is_dirty(),
                    "ordinary Native rebase needs no new owned projection"
                );
            });
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            assert_eq!(lease.parser_counts(), (0, 0));
            (lease, editor)
        });
        let (parked, release, worker) = lease.test_start_worker_paused(false);
        parked.recv_timeout(Duration::from_secs(5)).unwrap();
        let request_tab_revision = cx.update_window_entity(&view, |app, window, cx| {
            app.set_mode(Mode::Source, window, cx);
            editor.update(cx, |editor, cx| {
                editor.replace_bytes(start..start + 1, "B", window, cx)
            });
            assert!(editor.read(cx).native_index_is_dirty());
            let index = app.active.unwrap();
            assert_eq!(app.tabs[index].semantic_lease(cx).unwrap().key, lease.key);
            app.set_mode(Mode::Rich, window, cx);
            assert!(app.pending_rich.is_some());
            assert_eq!(editor.read(cx).mode(), Mode::Source);
            assert_eq!(lease.parser_counts(), (1, 0));
            app.tabs[index].revision
        });
        cx.run_until_parked();
        view.read_with(&cx.cx, |app, cx| {
            let tab = app.active_tab().unwrap();
            let pending = app
                .pending_rich
                .as_ref()
                .expect("queued Changed did not cancel Rich");
            assert!(tab.revision > request_tab_revision, "Changed was delivered");
            assert_eq!(
                pending.editor_revision,
                tab.editor.read(cx).source_revision()
            );
            assert!(!lease.ready().is_some());
        });
        release.send(()).unwrap();
        worker.join().unwrap();
        cx.run_until_parked();
        editor.read_with(&cx.cx, |editor, cx| {
            assert_eq!(editor.mode(), Mode::Rich);
            assert_eq!(
                editor.persistable_text(cx),
                text.replacen("Body", "Bxody", 1)
            );
            assert!(!editor.native_index_is_dirty());
        });
        assert_eq!(lease.parser_counts(), (1, 0));
    }

    #[test]
    fn c3b_released_after_native_rebase_and_source_undo_uses_proof_or_compatibility() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        for (body, expected_count) in [("Body.", 1), ("Body, words.", 1), ("Body? words.", 2)] {
            let mut app = TestAppContext::single();
            app.update(bind_keys);
            let (view, cx) = app.add_window_view(Inkling::new);
            let text = format!("---\ntitle: Native\n---\n\n{body}\n");
            let start = text.find(body).unwrap();
            let (lease, editor) = cx.update_window_entity(&view, |app, window, cx| {
                app.new_tab(None, None, text.clone(), false, window, cx);
                let index = app.active.unwrap();
                let editor = app.tabs[index].editor.clone();
                editor.update(cx, |editor, cx| {
                    assert_eq!(
                        editor.rich_surface(),
                        Some(crate::editor::RichSurface::Native)
                    );
                    editor.replace_bytes(start + 1..start + 1, "x", window, cx);
                    assert!(!editor.native_index_is_dirty());
                });
                let lease = app.tabs[index].semantic_lease(cx).unwrap();
                assert_eq!(lease.parser_counts(), (0, 0));
                app.request_open_semantics(index, window, cx);
                (lease, editor)
            });
            cx.run_until_parked();
            assert!(lease.ready().is_some());
            assert_eq!(lease.parser_counts(), (1, 0));
            cx.update_window_entity(&view, |app, window, cx| {
                app.set_mode(Mode::Source, window, cx);
                editor.update(cx, |editor, cx| {
                    editor.replace_bytes(start..start, "y", window, cx)
                });
                app.undo_active(window, cx);
                let index = app.active.unwrap();
                assert_eq!(
                    app.tabs[index].persistable_text(cx),
                    text.replacen("Body", "Bxody", 1)
                );
                assert_eq!(app.tabs[index].semantic_lease(cx).unwrap().key, lease.key);
                assert!(editor.read(cx).native_index_is_dirty());
                app.set_mode(Mode::Rich, window, cx);
                assert_eq!(editor.read(cx).mode(), Mode::Rich, "{body}");
                assert!(!editor.read(cx).native_index_is_dirty());
            });
            assert_eq!(lease.parser_counts(), (expected_count, 0), "{body}");
        }
    }

    #[test]
    fn c2_open_native_reading_and_export_share_one_parser_after_structural_edit() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let text = "---\ntitle: Shared\n---\n\n# Before\n\nBody.\n";
        let output = temp.path().join("shared.html");
        let initial = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, text.to_owned(), false, window, cx);
            let index = app.active.unwrap();
            assert_eq!(
                app.tabs[index].editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            assert_eq!(
                lease.parser_counts(),
                (1, 0),
                "Native load already owns the parse"
            );
            app.set_mode(Mode::Reading, window, cx);
            app.export_document(crate::rendering::ExportFormat::Html, window, cx);
            lease
        });
        cx.simulate_new_path_selection(|_| Some(output.clone()));
        cx.run_until_parked();
        assert_eq!(initial.parser_counts(), (1, 0));
        let html = fs::read_to_string(output).unwrap();
        assert!(html.contains("id=\"before\""));
        let edited = cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(app.find_reader(cx).unwrap().read(cx).source(), text);
            app.set_mode(Mode::Rich, window, cx);
            let index = app.active.unwrap();
            let editor = app.tabs[index].editor.clone();
            let start = text.find("# Before").unwrap();
            editor.update(cx, |editor, cx| {
                editor.replace_bytes(start..start + "# Before".len(), "## After", window, cx);
                assert_eq!(editor.heading_level(4), Some(2));
            });
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            assert_ne!(lease.key, initial.key);
            assert_eq!(
                lease.parser_counts(),
                (1, 0),
                "structural edit already supplied the facts"
            );
            app.set_mode(Mode::Reading, window, cx);
            lease
        });
        cx.run_until_parked();
        view.read_with(&cx.cx, |app, cx| {
            let reader = app.find_reader(cx).unwrap();
            assert!(reader.read(cx).source().contains("## After"));
            assert_eq!(app.active_tab().unwrap().outline[0].anchor, "after");
        });
        assert_eq!(edited.parser_counts(), (1, 0));
    }

    #[test]
    fn c2_worker_first_hands_native_mode_its_owned_index() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let text = "---\ntitle: Source\n---\n\n# Source\n\n";
        let image = "![new](image.png)\n";
        let (lease, editor) = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, text.to_owned(), false, window, cx);
            app.set_mode(Mode::Source, window, cx);
            let index = app.active.unwrap();
            let editor = app.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| {
                editor.replace_bytes(text.len()..text.len(), image, window, cx)
            });
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            assert_eq!(
                lease.parser_counts(),
                (0, 0),
                "Source edits leave the full index cold"
            );
            app.set_mode(Mode::Reading, window, cx);
            (lease, editor)
        });
        cx.run_until_parked();
        assert_eq!(lease.parser_counts(), (1, 0));
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.find_reader(cx).is_some());
            app.set_mode(Mode::Rich, window, cx);
            assert_eq!(
                editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            let images = editor.read(cx).document_images();
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].range.start, text.len());
            assert_eq!(images[0].source, "image.png");
        });
        assert_eq!(
            lease.parser_counts(),
            (1, 0),
            "Reader and Native mode entry shared the worker parse"
        );
    }

    #[test]
    fn c1_open_revision_is_shared_by_reading_outline_navigation_and_output() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let text =
            "# Intro\n\n[go\nthere][route]\n\n[route]: #chosen\n\n## Destination {#chosen}\n";
        let path = temp.path().join("shared.html");
        let pdf = temp.path().join("shared.pdf");
        let lease = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, text.to_owned(), false, window, cx);
            let index = app.active.unwrap();
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            app.set_mode(Mode::Reading, window, cx);
            app.export_document(crate::rendering::ExportFormat::Html, window, cx);
            assert!(Arc::ptr_eq(
                &lease,
                &app.tabs[index].semantic_lease(cx).unwrap()
            ));
            lease
        });
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        cx.run_until_parked();
        let result = lease.ready().expect("shared worker published a snapshot");
        let html = std::fs::read_to_string(&path).unwrap();
        assert!(html.contains("id=\"chosen\""));
        assert!(html.contains("href=\"#chosen\""));
        cx.update_window_entity(&view, |app, window, cx| {
            let host = app.reader.as_ref().unwrap();
            assert_eq!(host.revision, lease.key);
            assert!(Arc::ptr_eq(
                host.entity.read(cx).semantic_snapshot(),
                &result
            ));
            let index = app.active.unwrap();
            assert_eq!(app.tabs[index].outline[1].anchor, "chosen");
            assert_eq!(
                app.tabs[index].current_outline_revision(cx),
                Some((lease.key, None))
            );
            app.set_mode(Mode::Source, window, cx);
            let editor = app.tabs[index].editor.clone();
            let caret = text.find("there").unwrap() + 1;
            editor.update(cx, |editor, cx| {
                EntityInputHandler::set_selected_text_range(editor, caret..caret, window, cx);
            });
            let focused = window.focused(cx);
            app.follow_link_at_cursor(window, cx);
            assert_eq!(
                editor_source_selection(&editor, window, cx).start,
                text.find("## Destination").unwrap()
            );
            assert_eq!(window.focused(cx), focused);
            app.export_document(crate::rendering::ExportFormat::Pdf, window, cx);
            assert_eq!(lease.build_count(), 1);
        });
        cx.simulate_new_path_selection(|_| Some(pdf.clone()));
        cx.run_until_parked();
        assert!(fs::read(pdf).unwrap().starts_with(b"%PDF-"));
        assert_eq!(lease.build_count(), 1);
    }

    #[test]
    fn c1_stale_revision_and_replaced_tab_cannot_publish_to_reading() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let (old, latest) = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Old\n".into(), false, window, cx);
            let index = app.active.unwrap();
            app.set_mode(Mode::Reading, window, cx);
            let old = app.tabs[index].semantic_lease(cx).unwrap();
            let editor = app.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| {
                editor.load("# Revised\n".into(), window, cx)
            });
            app.ensure_reader(index, window, cx);
            let latest = app.tabs[index].semantic_lease(cx).unwrap();
            assert_ne!(old.key, latest.key);
            (old, latest)
        });
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, window, cx| {
            app.publish_open_semantics(old.key, old.ready().unwrap(), window, cx);
            let host = app.reader.as_ref().unwrap();
            assert_eq!(host.revision, latest.key);
            assert_eq!(host.entity.read(cx).source(), "# Revised\n");
            assert_eq!(app.active_tab().unwrap().outline[0].text, "Revised");
            app.remove_tab(old.key.tab_id, window, cx);
            app.new_tab(None, None, "# Replacement\n".into(), false, window, cx);
            app.set_mode(Mode::Reading, window, cx);
            app.publish_open_semantics(latest.key, latest.ready().unwrap(), window, cx);
        });
        cx.run_until_parked();
        view.read_with(&cx.cx, |app, cx| {
            let host = app.reader.as_ref().unwrap();
            assert_ne!(host.tab_id, latest.key.tab_id);
            assert_eq!(host.entity.read(cx).source(), "# Replacement\n");
            assert_eq!(app.active_tab().unwrap().outline[0].text, "Replacement");
        });
    }

    #[test]
    fn c1_cold_navigation_rechecks_the_caret_before_following_a_reference() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        let text = "[cross\nline][anchor]\n\n[anchor]: #destination\n\n# Destination\n";
        let caret = text.find("line").unwrap() + 1;
        let (editor, lease) = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, text.into(), false, window, cx);
            app.set_mode(Mode::Source, window, cx);
            let index = app.active.unwrap();
            let editor = app.tabs[index].editor.clone();
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            assert!(lease.ready().is_none());
            editor.update(cx, |editor, cx| {
                EntityInputHandler::set_selected_text_range(editor, caret..caret, window, cx);
            });
            app.follow_link_at_cursor(window, cx);
            editor.update(cx, |editor, cx| {
                EntityInputHandler::set_selected_text_range(editor, 1..1, window, cx);
            });
            (editor, lease)
        });
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(editor_source_selection(&editor, window, cx), 1..1);
            assert_eq!(lease.build_count(), 1);
            editor.update(cx, |editor, cx| {
                EntityInputHandler::set_selected_text_range(editor, caret..caret, window, cx);
            });
            app.follow_link_at_cursor(window, cx);
            assert_eq!(
                editor_source_selection(&editor, window, cx).start,
                text.find("# Destination").unwrap()
            );
        });
    }

    #[test]
    fn c1_quick_headings_do_not_open_stale_rows_or_announce_blank_notes_as_loading() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let old_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(old_dir);
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(Inkling::new);
        fn ask_for_headings(app: &mut Inkling, window: &mut Window, cx: &mut Context<Inkling>) {
            app.open_quick_open(QuickMode::Files, window, cx);
            app.quick_input
                .update(cx, |input, cx| input.set_content("#", cx));
            app.request_quick_anchor_outline(window, cx);
            app.refresh_quick_rows(cx);
        }
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Previous\n".into(), false, window, cx);
            ask_for_headings(app, window, cx);
        });
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(app.quick.rows[0].label, "Previous");
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| {
                editor.load("Start\n\n# Current\n".into(), window, cx)
            });
            app.run_quick_selection(window, cx);
            assert!(app.quick.visible);
            assert!(app.quick.rows.is_empty());
            assert!(app.quick.anchor_loading);
        });
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(app.quick.rows[0].label, "Current");
            assert!(!app.quick.anchor_loading);
            for (path_hint, source) in [(None, "  \n"), (Some("plain.txt"), "# Still plain")] {
                app.new_tab(
                    None,
                    path_hint.map(PathBuf::from),
                    source.into(),
                    false,
                    window,
                    cx,
                );
                ask_for_headings(app, window, cx);
                assert!(app.quick.rows.is_empty());
                assert!(!app.quick.anchor_loading);
                assert_eq!(quick_progress(&app.quick, "#"), None);
            }
        });
    }

    #[test]
    fn external_image_poll_updates_rich_without_a_document_reload() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let image = temp.path().join("picture.png");
        let write_image = |width, color| {
            image::RgbaImage::from_pixel(width, 2, image::Rgba(color))
                .save(&image)
                .unwrap();
        };
        write_image(3, [90, 20, 5, 255]);
        let mut app = TestAppContext::single();
        let (view, mut cx) = app.add_window_view(|window, cx| Inkling::new(window, cx));
        let note = "![picture](picture.png)\n";
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(
                    None,
                    Some(temp.path().join("note.md")),
                    note.into(),
                    false,
                    window,
                    cx,
                )
                .unwrap();
            let tab = &app.tabs[app.tab_index(id).unwrap()];
            assert!(
                tab.document.is_none(),
                "no on-disk note to trigger a reload"
            );
            assert_eq!(tab.mode(cx), Mode::Rich);
            tab.editor.clone()
        });
        let bitmap = |cx: &VisualTestContext| {
            editor.read_with(&cx.cx, |editor, _| {
                editor.preview_image_media("picture.png")
            })
        };
        let tick = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(Duration::from_secs(3));
            settle_app(cx);
        };
        let _ = bitmap(&cx);
        settle_app(&mut cx);
        let before = bitmap(&cx).expect("initial Rich image");
        assert_eq!(before.width, 3.);
        assert_eq!(&before.image.as_bytes(0).unwrap()[..4], &[5, 20, 90, 255]);

        tick(&mut cx);
        assert!(Arc::ptr_eq(&before.image, &bitmap(&cx).unwrap().image));
        write_image(8, [15, 35, 125, 255]);
        tick(&mut cx);
        let _ = bitmap(&cx);
        settle_app(&mut cx);
        let after = bitmap(&cx).expect("replacement Rich image");
        assert_eq!(after.width, 8.);
        assert_eq!(&after.image.as_bytes(0).unwrap()[..4], &[125, 35, 15, 255]);
        assert_eq!(editor.read_with(&cx.cx, |editor, cx| editor.text(cx)), note);
    }

    #[test]
    fn system_open_waits_for_in_flight_documents_and_deduplicates_tabs() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let original = temp.path().join("already-open.md");
        let first = temp.path().join("first file.md");
        let second = temp.path().join("第二篇.txt");
        for path in [&original, &first, &second] {
            std::fs::write(path, b"test note\n").unwrap();
        }
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", &data) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let mut queued = VecDeque::from([first.clone(), second.clone(), original.clone()]);
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_path(original.clone(), None, window, cx);
            app.open_external_paths(&mut queued, &mut false, &mut false, window, cx);
            assert_eq!(queued.len(), 3, "nothing is taken during a file read");
        });
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update_window_entity(&view, |app, window, cx| {
                app.open_external_paths(&mut queued, &mut false, &mut false, window, cx);
            });
        }
        cx.run_until_parked();
        assert!(queued.is_empty());
        cx.update_window_entity(&view, |app, _, _| {
            let open_paths = app.tabs.iter().filter_map(Tab::path).collect::<Vec<_>>();
            assert_eq!(
                open_paths,
                [&original, &first, &second].map(|path| path.canonicalize().unwrap()),
            );
            assert_eq!(
                app.active_tab().and_then(Tab::path),
                Some(original.canonicalize().unwrap().as_path())
            );
        });
    }

    #[test]
    fn recovery_save_as_preserves_original_bom_and_line_endings() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let original = temp.path().join("note.md");
        let original_bytes = b"\xef\xbb\xbf# Note\r\nOriginal\r\n";
        std::fs::write(&original, original_bytes).unwrap();
        let (document, _) = Document::open(&original).unwrap();
        workspace::StateStore::at(&data)
            .write_recovery(&Recovery {
                workspace: None,
                active: Some(0),
                documents: vec![RecoveryDocument {
                    path: Some(document.path),
                    text: "# Note\nRecovered\n".into(),
                    format: document.format,
                }],
            })
            .unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", &data) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let copy = temp.path().join("recovered.md");
        cx.update_window_entity(&view, |app, window, cx| {
            let draft = app.active_tab().expect("the draft is restored at startup");
            assert!(draft.force_save_as);
            app.start_save(draft.id, false, None, window, cx);
        });
        cx.simulate_new_path_selection(|_| Some(copy.clone()));
        cx.run_until_parked();
        assert_eq!(
            std::fs::read(&copy).unwrap(),
            b"\xef\xbb\xbf# Note\r\nRecovered\r\n"
        );
        assert_eq!(std::fs::read(&original).unwrap(), original_bytes);
    }

    #[test]
    fn mixed_line_endings_are_editable_but_require_a_copy_to_save() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let original = temp.path().join("original.txt");
        let saved = temp.path().join("copy.txt");
        let original_bytes = b"\xef\xbb\xbfFirst\r\nSecond\n";
        std::fs::write(&original, original_bytes).unwrap();
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            let (document, text) = Document::open(&original).unwrap();
            let id = app
                .new_tab(Some(document), None, text, false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            assert_eq!(app.tabs[index].text(cx), "First\nSecond\n");
            app.tabs[index].editor.update(cx, |editor, cx| {
                editor.load("First\nEdited\n".into(), window, cx);
            });
            app.mark_tab_changed(index, window, cx);
            assert!(!app.tabs[index].can_auto_save_file());
            app.start_save(id, false, None, window, cx);
        });
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(saved.clone()));
        cx.run_until_parked();
        assert_eq!(
            std::fs::read(saved).unwrap(),
            b"\xef\xbb\xbfFirst\nEdited\n"
        );
        assert_eq!(std::fs::read(original).unwrap(), original_bytes);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn update_restart_cleans_staging_and_keeps_unsaved_tab_open_when_recovery_is_blocked() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", &data) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(Inkling::new);

        let prepared =
            crate::update::install_macos::PreparedInstall::test_only_unspawnable(temp.path());
        let staging = prepared.stage_path().to_path_buf();
        assert!(staging.is_dir());
        cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(None, None, "unsaved draft".into(), false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.mark_tab_changed(index, window, cx);
            app.recovery_startup_blocked = true;
            app.set_pending_update_install_for_test(prepared);
            app.request_quit(window, cx);
            assert!(!app.quit_requested);
            assert!(app.update_install_is_idle_for_test());
            assert!(app.tabs[index].dirty);
            assert_eq!(app.tabs[index].text(cx), "unsaved draft");
            let quit_alert = tr!("无法退出", "Could not quit");
            assert!(
                app.pending_alerts
                    .iter()
                    .any(|alert| alert.title.as_ref() == quit_alert)
            );
        });
        assert!(!staging.exists(), "cancelling the restart removes staging");
    }

    #[test]
    fn startup_recovery_read_failure_protects_original_and_keeps_new_unsaved_edits_open() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", &data) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        let store = workspace::StateStore::at(&data);
        store
            .write_recovery(&Recovery {
                workspace: None,
                active: Some(0),
                documents: vec![RecoveryDocument {
                    path: None,
                    text: "original recovery draft".into(),
                    format: Format::default(),
                }],
            })
            .unwrap();
        let recovery_path = data.join("recovery.recover");
        let previous = std::fs::read(&recovery_path).unwrap();
        cx.update_window_entity(&view, |app, window, cx| {
            app.apply_startup_recovery(Err(io::ErrorKind::PermissionDenied.into()), window, cx);
            assert!(app.recovery_startup_blocked);
            let read_alert = tr!("无法读取恢复副本", "Could not read the recovery copy");
            assert!(
                app.pending_alerts
                    .iter()
                    .any(|alert| alert.title.as_ref() == read_alert)
            );
            app.spawn_clear_draft(window, cx);

            let id = app
                .new_tab(None, None, "new unsaved text".into(), false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.mark_tab_changed(index, window, cx);
            app.start_recovery_write(window, cx);
            assert_eq!(app.recovery_io_pending, 0);
            app.request_quit(window, cx);
            let quit_alert = tr!("无法退出", "Could not quit");
            assert!(
                app.pending_alerts
                    .iter()
                    .any(|alert| alert.title.as_ref() == quit_alert)
            );
            assert!(app.tabs[index].dirty);
            assert_eq!(app.tabs[index].text(cx), "new unsaved text");
        });
        assert_eq!(std::fs::read(recovery_path).unwrap(), previous);
    }

    #[test]
    fn file_picker_does_not_open_unsupported_text_for_editing() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let config = temp.path().join("settings.json");
        let original = b"{\"allow\":false}\n";
        std::fs::write(&config, original).unwrap();

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| app.pick_open_file(window, cx));
        cx.simulate_path_prompt_response(|_| Some(vec![config.clone()]));
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, _, _| {
            assert!(app.tabs.is_empty());
            let unsupported = app.unsupported.as_ref().expect("show the unsupported file");
            assert_eq!(unsupported.path, config);
            assert_eq!(unsupported.format, "JSON");
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.restore_recovery_tabs(
                Recovery {
                    workspace: None,
                    active: Some(0),
                    documents: vec![RecoveryDocument {
                        path: Some(config.clone()),
                        text: "Recovered without attaching to JSON".into(),
                        format: Format::default(),
                    }],
                },
                window,
                cx,
            );
            let draft = app.active_tab().unwrap();
            assert_eq!(draft.path(), None);
            assert!(draft.force_save_as);
        });
        assert_eq!(std::fs::read(config).unwrap(), original);
    }

    #[test]
    fn session_autosave_failure_is_reported_once_and_retried() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", &data) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let session_path = data.join("session.recover");
        std::fs::create_dir_all(&session_path).unwrap();
        cx.update_window_entity(&view, |app, _, cx| app.persist_session(cx));
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, _, cx| {
            assert!(app.session_write_alerted);
            assert_eq!(
                app.active_alert.as_ref().unwrap().title.as_ref(),
                tr!("会话未保存", "Session not saved")
            );
            app.persist_session(cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, _, _| assert!(app.pending_alerts.is_empty()));
        assert!(session_path.is_dir());

        std::fs::remove_dir(session_path).unwrap();
        cx.update_window_entity(&view, |app, _, cx| app.persist_session(cx));
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, _, _| assert!(!app.session_write_alerted));
        assert!(workspace::read_session().unwrap().is_some());
    }

    #[test]
    fn rename_current_does_not_change_parent_directory() {
        let source = Path::new("/workspace/notes/old.md");
        assert!(rename_stays_in_parent(
            source,
            Path::new("/workspace/notes/new.md")
        ));
        assert!(!rename_stays_in_parent(
            source,
            Path::new("/workspace/archive/new.md")
        ));
        assert!(!rename_stays_in_parent(
            source,
            Path::new("/outside/new.md")
        ));
    }

    #[test]
    fn rename_current_rejects_a_cross_directory_picker_result() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let files = tempfile::tempdir().unwrap();
        let source_dir = files.path().join("notes");
        let other_dir = files.path().join("archive");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let source = source_dir.canonicalize().unwrap().join("old.md");
        let destination = other_dir.canonicalize().unwrap().join("new.md");
        std::fs::write(&source, "# Note\n").unwrap();

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            let (document, text) = Document::open(&source).unwrap();
            app.new_tab(
                Some(document),
                Some(source.clone()),
                text,
                false,
                window,
                cx,
            );
            app.rename_current(window, cx);
        });
        settle_app(&mut cx);
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        settle_app(&mut cx);

        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.active_tab().unwrap().path(), Some(source.as_path()));
        });
        assert!(source.is_file());
        assert!(!destination.exists());
    }

    #[test]
    fn sidebar_move_reuses_the_reading_outline_and_refreshes_the_document_path() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let root = tmp.path().canonicalize().unwrap();
        let source = root.join("Note.md");
        let destination = root.join("Nested/Note.md");
        let plain = destination.with_extension("txt");
        let text = "# First\n\n## Second\n\n[Local](other.md)\n";
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::write(&source, text).unwrap();
        let mut app = TestAppContext::single();
        app.update(bind_keys);
        let (view, mut cx) = app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_path(source.clone(), None, window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert_eq!(app.active_tab().unwrap().path(), Some(source.as_path()));
            app.set_mode(Mode::Reading, window, cx);
        });
        settle_app(&mut cx);

        let original = cx.update_window_entity(&view, |app, window, cx| {
            let index = app.active.unwrap();
            let lease = app.tabs[index].semantic_lease(cx).unwrap();
            assert!(lease.ready().is_some());
            assert_eq!(
                app.tabs[index].current_outline_revision(cx),
                Some((lease.key, None))
            );
            app.move_sidebar_entry(&root, &source, &destination, window, cx);
            lease
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            let tab = &mut app.tabs[app.active.unwrap()];
            assert_eq!(tab.path(), Some(destination.as_path()));
            assert!(Arc::ptr_eq(&original, &tab.semantic_lease(cx).unwrap()));
            assert_eq!(tab.current_outline_revision(cx), Some((original.key, None)));
            assert_eq!(
                tab.outline
                    .iter()
                    .map(|heading| (heading.text.as_str(), heading.line))
                    .collect::<Vec<_>>(),
                [("First", 1), ("Second", 3)]
            );
            let reader = app.find_reader(cx).unwrap();
            assert_eq!(reader.read(cx).document_path(), Some(destination.as_path()));
            assert_eq!(reader.read(cx).source(), text);
            assert!(!source.exists());
            assert_eq!(std::fs::read_to_string(&destination).unwrap(), text);

            // The sidebar name prompt accepts an explicit supported extension.
            app.move_sidebar_entry(&root, &destination, &plain, window, cx);
            let tab = &mut app.tabs[app.active.unwrap()];
            assert_eq!(tab.path(), Some(plain.as_path()));
            assert_eq!(tab.mode(cx), Mode::Source);
            assert!(tab.semantic_lease(cx).is_none());
            assert!(tab.current_outline_revision(cx).is_none());
            assert!(tab.outline.is_empty());
            assert!(app.find_reader(cx).is_none());
        });
        assert_eq!(std::fs::read_to_string(plain).unwrap(), text);
    }

    #[test]
    fn rename_waits_for_an_inflight_save_and_later_saves_use_the_new_path() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("old.md");
        let destination = root.join("new.md");
        std::fs::write(&source, "original\n").unwrap();
        let image_folder = root.join("old.assets");
        std::fs::create_dir(&image_folder).unwrap();
        std::fs::write(image_folder.join("screen.png"), b"image").unwrap();
        let (document, text) = Document::open(&source).unwrap();
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(Some(document), None, text, false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.tabs[index].saving = true;
            app.move_open_document(id, &source, &destination, None, window, cx);
            assert!(source.is_file());
            assert!(!destination.exists());

            app.tabs[index].saving = false;
            app.move_open_document(id, &source, &destination, None, window, cx);
            assert!(!source.exists());
            assert_eq!(app.tabs[index].path(), Some(destination.as_path()));
            assert!(app.pending_alerts.iter().any(|alert| {
                alert.title.as_ref()
                    == tr!("图片仍在原位置", "Images stayed in the original folder")
                    && alert.detail.contains(image_folder.to_str().unwrap())
            }));
            app.tabs[index].editor.update(cx, |editor, cx| {
                editor.load("latest edit\n".into(), window, cx);
            });
            app.start_save(id, false, None, window, cx);
        });
        cx.run_until_parked();
        assert!(!source.exists());
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            "latest edit\n"
        );
        assert!(image_folder.join("screen.png").is_file());
    }

    #[test]
    fn strike_paints_consistently_in_editing_focus_and_reading_modes() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(
                None,
                None,
                "1. ~过期条目 old item~\n2. ~~过期条目 old item~~".into(),
                false,
                window,
                cx,
            );
        });

        for theme in [ThemePreference::Light, ThemePreference::Dark] {
            cx.update_window_entity(&view, |app, window, cx| app.set_theme(theme, window, cx));
            for (mode, focus) in [
                (Mode::Rich, false),
                (Mode::Rich, true),
                (Mode::Reading, false),
                (Mode::Reading, true),
                (Mode::Source, false),
            ] {
                cx.update_window_entity(&view, |app, window, cx| {
                    if app.focus_mode != focus {
                        app.toggle_focus_mode(cx);
                    }
                    app.set_mode(mode, window, cx);
                });
                settle_app(&mut cx);
                cx.update(|window, _| {
                    let palette = crate::editor::theme::DocumentPalette::for_window(window);
                    let strike_color = palette.strikethrough_style().color.unwrap();
                    let strikes = window
                        .painted_underlines()
                        .into_iter()
                        .filter(|line| line.color == strike_color)
                        .collect::<Vec<_>>();
                    let label = format!("{theme:?} {mode:?} (focus={focus})");
                    if mode == Mode::Source {
                        assert!(strikes.is_empty(), "{label}");
                    } else {
                        assert_eq!(strikes.len(), 2, "{label}");
                        // GPUI snaps strokes to whole device pixels.
                        let expected = (1.4 * window.scale_factor() - 0.5).ceil().max(1.);
                        for strike in strikes {
                            assert_eq!(strike.thickness.0, expected, "{label}");
                        }
                    }
                });
            }
        }
    }

    #[test]
    fn wide_table_drag_scroll_and_resize_share_layout_between_modes() {
        use crate::editor::scrollbar::TableScrollbar;
        use gpui::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};

        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let headings = [
            "WEB_EAST",
            "WEB_WEST",
            "API_EU",
            "API_US",
            "Others",
            "BATCH_A",
            "BATCH_B",
            "RUN_FAST",
            "RUN_SLOW",
            "JOB_LIVE",
            "JOB_OFFLINE",
            "MAP_TEST",
            "DEV",
            "MAP_STAGING",
        ];
        let values = [
            "87654321", "76543210", "65432109", "5432109", "4321098", "321098", "210987", "109876",
            "987654", "876543", "765432", "654321", "543210", "432109",
        ];
        let source = format!(
            "Before the table\n\n {}\n{}\n{}\n\nAfter the table\n",
            headings.join(" | "),
            ["-"; 14].join("|"),
            values.join("|"),
        );
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        cx.simulate_resize(size(px(900.), px(600.)));
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, source.clone(), false, window, cx);
            app.set_mode(Mode::Rich, window, cx);
            app.active_tab().unwrap().editor.clone()
        });
        settle_app(&mut cx);
        let rich = |cx: &VisualTestContext| {
            editor.read_with(&cx.cx, |editor, _| editor.table_viewport_for_test())
        };
        let (bounds, auto, offset, max, grip) = rich(&cx);
        assert_eq!(auto.len(), 14);
        assert!(auto.iter().all(|width| *width >= 72.));
        assert_eq!(offset, 0.);
        assert!(max > 200.);
        let mods = Modifiers::default();
        // Hit the real cell before driving the bar across the pane.
        let cell = editor.read_with(&cx.cx, |editor, _| {
            editor.table_cell_bounds(2, 1, 0).unwrap()
        });
        cx.simulate_click(cell.center(), mods);
        settle_app(&mut cx);
        let selection = editor.read_with(&cx.cx, |editor, cx| editor.selection_range(cx));
        let revision = editor.read_with(&cx.cx, |editor, _| editor.source_revision());
        let drag = |cx: &mut VisualTestContext, start: Point<Pixels>, end: Point<Pixels>| {
            cx.simulate_mouse_move(start, None, mods);
            cx.simulate_mouse_down(start, MouseButton::Left, mods);
            cx.simulate_mouse_move(end, Some(MouseButton::Left), mods);
            cx.simulate_mouse_up(end, MouseButton::Left, mods);
            settle_app(cx);
        };
        let strip = editor
            .read_with(&cx.cx, |editor, _| editor.table_scrollbar_bounds_for_test())
            .expect("overflowing Native table owns a scrollbar strip");
        assert!(strip.top() >= bounds.bottom() - px(1.));
        let thumb = TableScrollbar::thumb_at(strip, offset, max).unwrap();
        drag(&mut cx, thumb, point(strip.right() + px(40.), thumb.y));
        let (_, _, scrolled, right, _) = rich(&cx);
        assert!((scrolled - right).abs() < 1.);
        editor.read_with(&cx.cx, |editor, cx| {
            assert_eq!(editor.selection_range(cx), selection);
            assert_eq!(editor.persistable_text(cx), source);
            assert_eq!(editor.source_revision(), revision);
            assert!(!editor.can_undo());
            assert!(editor.table_cell_bounds(2, 1, 13).is_some());
        });
        cx.simulate_event(ScrollEvent {
            position: bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(5000.))),
            modifiers: Modifiers {
                shift: true,
                ..mods
            },
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        settle_app(&mut cx);
        assert_eq!(rich(&cx).2, 0.);

        drag(&mut cx, grip, grip + point(px(56.), px(0.)));
        let (_, committed, _, _, _) = rich(&cx);
        assert_eq!(committed[0], (auto[0] + 56.).round());
        assert!(committed[1..].iter().all(|width| *width >= 72.));
        let current_source = editor.read_with(&cx.cx, |editor, cx| editor.persistable_text(cx));
        assert!(current_source.contains("<!-- table:grid cols="));

        let reader_bounds = |cx: &mut VisualTestContext| {
            cx.update(|window, _| Bounds::new(point(px(0.), px(0.)), window.viewport_size()))
        };
        let reader_viewport = |cx: &mut VisualTestContext| {
            let viewport = reader_bounds(cx);
            cx.update_window_entity(&view, |app, _, cx| {
                let reader = app.reader.as_ref().unwrap().entity.read(cx);
                reader.table_viewport_for_test(viewport)
            })
        };
        let switch = |cx: &mut VisualTestContext, mode| {
            cx.update_window_entity(&view, |app, window, cx| app.set_mode(mode, window, cx));
            settle_app(cx);
        };
        switch(&mut cx, Mode::Reading);
        let (bounds, widths, offset, max) = reader_viewport(&mut cx);
        assert_eq!(widths, committed);
        assert_eq!(offset, 0.);
        let viewport = reader_bounds(&mut cx);
        let strip = cx
            .update_window_entity(&view, |app, _, cx| {
                let reader = app.reader.as_ref().unwrap().entity.read(cx);
                reader.table_scrollbar_bounds_for_test(viewport)
            })
            .expect("Read mode and Native Rich share the table strip helper");
        assert_eq!(strip.bottom(), bounds.bottom());
        cx.simulate_event(ScrollEvent {
            position: bounds.center(),
            delta: ScrollDelta::Pixels(point(-px(100.), px(0.))),
            modifiers: mods,
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        settle_app(&mut cx);
        let (_, _, offset, _) = reader_viewport(&mut cx);
        assert_eq!(offset, 100.);
        let thumb = TableScrollbar::thumb_at(strip, offset, max).unwrap();
        drag(&mut cx, thumb, point(strip.right() + px(30.), thumb.y));
        let (_, _, scrolled, max) = reader_viewport(&mut cx);
        assert!((scrolled - max).abs() < 1.);
        switch(&mut cx, Mode::Rich);
        let (_, widths, offset, max, _) = rich(&cx);
        assert_eq!(widths, committed);
        assert!((offset - scrolled.min(max)).abs() < 1.);
        cx.update_window_entity(&view, |app, _, cx| app.toggle_focus_mode(cx));
        settle_app(&mut cx);
        let (_, widths, offset, focus_max, _) = rich(&cx);
        assert_eq!(widths, committed);
        assert!((offset - scrolled.min(focus_max)).abs() < 1.);
        cx.update_window_entity(&view, |app, _, cx| app.toggle_focus_mode(cx));
        settle_app(&mut cx);
        assert!((rich(&cx).2 - scrolled.min(max)).abs() < 1.);

        editor.read_with(&cx.cx, |editor, cx| {
            assert_eq!(editor.persistable_text(cx), current_source);
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.run_command(Command::Undo, window, cx)
        });
        settle_app(&mut cx);
        editor.read_with(&cx.cx, |editor, cx| {
            assert_eq!(editor.persistable_text(cx), source);
            assert!(!editor.can_undo());
        });
    }

    #[test]
    fn clicking_a_search_input_moves_keyboard_focus_to_it() {
        let _lock = app_data_dir_guard();
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        cx.update_window_entity(&view, |app, window, cx| {
            app.image_alt_input.update(cx, |input, cx| {
                input.focus(window, cx);
            });
            assert!(app.image_alt_input.read(cx).focus_handle.is_focused(window));

            app.image_width_input.update(cx, |input, cx| {
                input.on_mouse_down(
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: point(px(12.), px(12.)),
                        click_count: 1,
                        ..Default::default()
                    },
                    window,
                    cx,
                );
            });
            assert!(
                app.image_width_input
                    .read(cx)
                    .focus_handle
                    .is_focused(window),
                "clicking the width field must move focus away from the alt-text field"
            );
        });
    }

    #[test]
    fn app_name_follows_the_ui_language() {
        crate::i18n::with_lang(crate::i18n::Lang::ZhHans, || {
            assert_eq!(app_name(), "轻墨");
        });
        crate::i18n::with_lang(crate::i18n::Lang::En, || {
            assert_eq!(app_name(), "Inkling");
        });
    }

    #[cfg(debug_assertions)]
    fn select_english_in_settings(diagnostic: bool) -> Vec<language::LanguagePreference> {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = if diagnostic {
            test_app.add_window_view(|window, cx| Inkling::new_for_diagnostics(window, cx))
        } else {
            test_app.add_window_view(|window, cx| Inkling::new(window, cx))
        };

        let calls = Rc::new(std::cell::RefCell::new(Vec::new()));
        let calls_for_writer = calls.clone();
        let writer: LanguagePlatformWriter = Rc::new(move |preference| {
            calls_for_writer.borrow_mut().push(preference);
            Ok(())
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.language_platform_writer = Some(writer);
            app.toggle_preferences(window, cx);
        });
        settle_app(&mut cx);

        assert!(cx.debug_bounds("pref-language-system").is_some());
        assert!(cx.debug_bounds("pref-language-zh-hans").is_some());
        let english = cx.debug_bounds("pref-language-en").expect("English option");
        cx.simulate_click(english.center(), Default::default());
        settle_app(&mut cx);

        cx.update_window_entity(&view, |app, _, _| {
            assert_eq!(app.language_preference, language::LanguagePreference::En);
        });
        let saved = std::fs::read_to_string(data_dir.path().join("language.v1")).unwrap();
        assert!(saved.contains("lang=en"));
        calls.borrow().clone()
    }

    #[cfg(debug_assertions)]
    #[test]
    fn diagnostic_settings_persist_without_platform_language_write() {
        let calls = select_english_in_settings(true);
        assert!(calls.is_empty());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn ordinary_settings_request_platform_language_write() {
        let calls = select_english_in_settings(false);
        assert_eq!(calls, vec![language::LanguagePreference::En]);
    }

    #[test]
    fn settings_dialog_focuses_and_restores_previous_focus() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        });
        settle_app(&mut cx);

        let settings_shortcut = if cfg!(target_os = "macos") {
            "cmd-,"
        } else {
            "ctrl-,"
        };
        cx.simulate_keystrokes(settings_shortcut);
        settle_app(&mut cx);
        let restored_focus = cx.update_window_entity(&view, |app, window, _| {
            assert!(app.preferences_visible);
            assert!(app.preferences_focus.is_focused(window));
            app.preferences_return_focus
                .clone()
                .expect("settings captures the previously focused element")
        });

        // Tab and Shift-Tab must cycle through the settings controls and never
        // reach the document, sidebar, or header behind the modal.
        let order = cx.update_window_entity(&view, |app, window, _| {
            let order = app
                .preferences_tab_order
                .borrow()
                .iter()
                .map(|stop| stop.handle.clone())
                .collect::<Vec<_>>();
            assert!(order.len() >= 8, "settings exposes its full control order");
            assert!(
                order.iter().all(|handle| !handle.is_focused(window)),
                "the captured return focus is not a settings control"
            );
            order
        });
        for index in 0..(order.len() * 2) {
            cx.simulate_keystrokes(if index % 7 == 0 { "shift-tab" } else { "tab" });
            settle_app(&mut cx);
            cx.update_window_entity(&view, |_, window, cx| {
                let focused = window.focused(cx).expect("a settings control keeps focus");
                assert!(
                    order.contains(&focused),
                    "Tab {index} escaped the settings focus trap"
                );
                assert!(
                    !restored_focus.is_focused(window),
                    "the document behind the modal never receives focus"
                );
            });
        }

        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(!app.preferences_visible);
            assert!(app.preferences_return_focus.is_none());
            assert_eq!(window.focused(cx), Some(restored_focus));
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn settings_and_shortcuts_close_icons_click_and_keyboard_restore_focus() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        });
        settle_app(&mut cx);
        let editor_focus = cx.update_window_entity(&view, |app, window, cx| {
            assert!(
                app.active_tab()
                    .unwrap()
                    .editor
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
            app.active_tab().unwrap().editor.read(cx).focus_handle(cx)
        });
        let settings_shortcut = if cfg!(target_os = "macos") {
            "cmd-,"
        } else {
            "ctrl-,"
        };
        let assert_closed_and_restored =
            |cx: &mut VisualTestContext, view: &Entity<Inkling>, phase: &str| {
                cx.update_window_entity(view, |app, window, _| {
                    assert!(!app.preferences_visible, "{phase}");
                    assert!(editor_focus.is_focused(window), "{phase}");
                });
            };

        cx.simulate_keystrokes(settings_shortcut);
        settle_app(&mut cx);
        let close = cx.debug_bounds("preferences-close").unwrap();
        assert_eq!(close.size, size(px(26.), px(26.)));
        cx.simulate_click(close.center(), Default::default());
        settle_app(&mut cx);
        assert_closed_and_restored(&mut cx, &view, "Settings pointer close");

        cx.simulate_keystrokes(settings_shortcut);
        settle_app(&mut cx);
        let close_focus = view.read_with(&cx.cx, |app, _| {
            app.preferences_tab_order.borrow()[0].handle.clone()
        });
        cx.simulate_keystrokes("tab");
        settle_app(&mut cx);
        cx.update(|window, _| assert!(close_focus.is_focused(window)));
        press_activation_key(&mut cx, "enter");
        settle_app(&mut cx);
        assert_closed_and_restored(&mut cx, &view, "Settings Enter close");

        cx.simulate_keystrokes(settings_shortcut);
        settle_app(&mut cx);
        cx.simulate_keystrokes("tab");
        press_activation_key(&mut cx, "space");
        settle_app(&mut cx);
        assert_closed_and_restored(&mut cx, &view, "Settings Space close");

        cx.simulate_keystrokes(settings_shortcut);
        settle_app(&mut cx);
        let shortcuts = cx.debug_bounds("preferences-shortcuts-open").unwrap();
        cx.simulate_click(shortcuts.center(), Default::default());
        settle_app(&mut cx);
        let close = cx.debug_bounds("preferences-close").unwrap();
        assert_eq!(close.size, size(px(26.), px(26.)));
        cx.simulate_click(close.center(), Default::default());
        settle_app(&mut cx);
        assert_closed_and_restored(&mut cx, &view, "Shortcuts pointer close");

        cx.simulate_keystrokes(settings_shortcut);
        settle_app(&mut cx);
        let shortcuts = cx.debug_bounds("preferences-shortcuts-open").unwrap();
        cx.simulate_click(shortcuts.center(), Default::default());
        settle_app(&mut cx);
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        assert_closed_and_restored(&mut cx, &view, "Shortcuts Escape close");
    }

    #[test]
    #[cfg(all(debug_assertions, target_os = "macos"))]
    fn titlebar_drag_remains_available_across_app_overlays() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(|cx| {
            bind_keys(cx);
            cx.set_global(header::TestTitlebarDrags::default());
        });
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(1080.), px(720.)));
        let root = data_dir.path().canonicalize().unwrap();
        cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.sidebar.set_workspace(Some(root.clone()));
            app.folder = Some(root.clone());
            app.new_note(window, cx);
        });

        let drag_count = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| cx.global::<header::TestTitlebarDrags>().0)
        };
        let check_titlebar = |cx: &mut VisualTestContext, surface: &str| {
            settle_app(cx);
            let before = drag_count(cx);
            cx.simulate_click(point(px(320.), px(14.)), Default::default());
            assert_eq!(drag_count(cx), before + 1, "{surface}");
        };

        check_titlebar(&mut cx, "main shell");

        cx.dispatch_action(OpenPreferences);
        check_titlebar(&mut cx, "preferences");
        assert!(view.read_with(&cx.cx, |app, _| app.preferences_visible));
        let before = drag_count(&mut cx);
        cx.simulate_click(point(px(48.), px(14.)), Default::default());
        assert_eq!(drag_count(&mut cx), before, "native traffic light area");
        cx.simulate_keystrokes("escape");

        cx.dispatch_action(OpenCommandPalette);
        check_titlebar(&mut cx, "command palette");
        assert!(view.read_with(&cx.cx, |app, _| app.palette_visible));
        cx.simulate_click(point(px(24.), px(400.)), Default::default());
        assert!(!view.read_with(&cx.cx, |app, _| app.palette_visible));

        cx.dispatch_action(QuickOpen);
        check_titlebar(&mut cx, "quick open");
        assert!(view.read_with(&cx.cx, |app, _| app.quick.visible));
        cx.simulate_keystrokes("escape");

        cx.update_window_entity(&view, |app, window, cx| {
            let markdown = "![example](image.png)";
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| {
                editor.load(markdown.to_owned(), window, cx)
            });
            let bitmap = MediaBitmap {
                image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
                    image::RgbaImage::from_pixel(1, 1, image::Rgba([20, 80, 120, 255])),
                )])),
                width: 1.,
                height: 1.,
            };
            app.open_image_preview("image.png", Some(0..markdown.len()), bitmap, window, cx);
        });
        check_titlebar(&mut cx, "image preview");
        assert!(view.read_with(&cx.cx, |app, _| app.image_preview.is_some()));
        let properties = cx.debug_bounds("image-preview-properties").unwrap();
        cx.simulate_click(properties.center(), Default::default());
        check_titlebar(&mut cx, "image properties");
        assert!(view.read_with(&cx.cx, |app, _| app.image_editor.is_some()));
        cx.simulate_keystrokes("escape");

        // The workspace picker and the file menu use deferred painting.
        cx.simulate_click(point(px(110.), px(44.)), Default::default());
        check_titlebar(&mut cx, "workspace picker");
        assert!(view.read_with(&cx.cx, |app, _| app.sidebar.workspace_picker_open()));
        cx.update_window_entity(&view, |app, window, cx| {
            app.dismiss_workspace_picker(window, cx);
            app.open_sidebar_menu(
                sidebar_menu::SidebarTarget::Tree(root.clone(), sidebar::SidebarRowKind::Root),
                point(px(400.), px(4.)),
                window,
                cx,
            );
        });
        check_titlebar(&mut cx, "file menu");
        assert!(view.read_with(&cx.cx, |app, _| app.sidebar_menu.is_some()));
        let before = drag_count(&mut cx);
        cx.simulate_click(point(px(423.), px(14.)), Default::default());
        assert_eq!(drag_count(&mut cx), before, "menu row over the titlebar");
        check_titlebar(&mut cx, "file name dialog");
        assert!(view.read_with(&cx.cx, |app, _| app.sidebar_name_prompt.is_some()));
        cx.simulate_keystrokes("escape");

        cx.update_window_entity(&view, |app, window, cx| {
            app.trash_sidebar_entry(root.clone(), root.join("note.md"), window, cx);
        });
        check_titlebar(&mut cx, "recycle dialog");
        assert!(view.read_with(&cx.cx, |app, _| app.recycle_prompt.is_some()));
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(&cx.cx, |app, _| app.recycle_prompt.is_none()));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn floating_panels_follow_their_handles_without_losing_focus() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        // Leave room for the full drag delta when release updates add their
        // controls to the settings panel.
        cx.simulate_resize(size(px(1080.), px(1100.)));
        let drag = |cx: &mut VisualTestContext, from, to, panel| {
            cx.simulate_mouse_down(from, MouseButton::Left, Default::default());
            cx.simulate_mouse_move(to, MouseButton::Left, Default::default());
            let while_dragging = cx.debug_bounds(panel).unwrap();
            cx.simulate_mouse_up(to, MouseButton::Left, Default::default());
            settle_app(cx);
            assert_eq!(cx.debug_bounds(panel), Some(while_dragging));
            while_dragging
        };

        cx.dispatch_action(OpenPreferences);
        settle_app(&mut cx);
        let before = cx.debug_bounds("preferences-panel").unwrap();
        let focus_before = cx.update(|window, cx| window.focused(cx));
        let from = cx.debug_bounds("preferences-drag-handle").unwrap().center();
        let delta = point(px(120.), px(85.));
        let after = drag(&mut cx, from, from + delta, "preferences-panel");
        assert_eq!(after.origin, before.origin + delta);
        assert_eq!(after.size, before.size);
        assert_eq!(cx.update(|window, cx| window.focused(cx)), focus_before);

        let shortcuts = cx.debug_bounds("preferences-shortcuts-open").unwrap();
        cx.simulate_click(shortcuts.center(), Default::default());
        settle_app(&mut cx);
        assert!(cx.debug_bounds("preferences-shortcuts-contents").is_some());
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        assert!(cx.debug_bounds("preferences-panel").is_none());

        cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.new_note(window, cx);
            let markdown = "![original](image.png)";
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| {
                editor.load(markdown.to_owned(), window, cx)
            });
            let target = navigation::image_around(markdown, 3).unwrap();
            app.open_image_editor(target, window, cx);
        });
        settle_app(&mut cx);
        let handle = cx.debug_bounds("image-editor-drag-handle").unwrap();
        let panel = drag(
            &mut cx,
            handle.center(),
            point(px(20.), px(10.)),
            "image-editor-panel",
        );
        let pane = cx.debug_bounds("document-pane").unwrap();
        assert_eq!(panel.left(), pane.left());
        assert_eq!(panel.top(), pane.top());

        let width = view.read_with(&cx.cx, |app, cx| {
            app.image_width_input.read(cx).last_bounds.unwrap()
        });
        cx.simulate_click(width.center(), Default::default());
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(
                app.image_width_input
                    .read(cx)
                    .focus_handle
                    .is_focused(window)
            );
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn settings_dialog_centers_and_scrolls_inside_the_window() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(1080.), px(720.)));
        cx.update_window_entity(&view, |app, window, cx| app.toggle_preferences(window, cx));
        settle_app(&mut cx);

        let panel = cx.debug_bounds("preferences-panel").unwrap();
        assert!((panel.center().x - px(540.)).abs() <= px(1.));
        assert!((panel.center().y - px(360.)).abs() <= px(1.));
        assert!(panel.top() >= px(24.), "normal window: {panel:?}");
        assert!(panel.bottom() <= px(720.), "normal window: {panel:?}");

        cx.simulate_resize(size(px(440.), px(340.)));
        settle_app(&mut cx);
        let panel = cx.debug_bounds("preferences-panel").unwrap();
        let header = cx.debug_bounds("preferences-header").unwrap();
        let help = cx.debug_bounds("preferences-restore-help").unwrap();
        assert!((panel.center().x - px(220.)).abs() <= px(1.));
        assert!((panel.center().y - px(170.)).abs() <= px(1.));
        assert!(panel.left() >= px(24.) && panel.top() >= px(24.));
        assert!(help.bottom() > panel.bottom(), "short window: {panel:?}");

        let gitee = cx.debug_bounds("preferences-update-gitee").unwrap();
        assert!(gitee.bottom() > panel.bottom());
        let last_stop = view.read_with(&cx.cx, |app, _| {
            app.preferences_tab_order
                .borrow()
                .last()
                .unwrap()
                .handle
                .clone()
        });
        cx.simulate_keystrokes("shift-tab");
        settle_app(&mut cx);
        cx.update(|window, _| assert!(last_stop.is_focused(window)));
        for id in ["preferences-update-github", "preferences-update-gitee"] {
            let link = cx.debug_bounds(id).unwrap();
            assert!(link.top() >= header.bottom());
            assert!(link.bottom() <= panel.bottom());
        }
        assert_eq!(cx.debug_bounds("preferences-header"), Some(header));
        cx.simulate_keystrokes("tab");
        settle_app(&mut cx);
        let close = view.read_with(&cx.cx, |app, _| {
            app.preferences_tab_order.borrow()[0].handle.clone()
        });
        cx.update(|window, _| assert!(close.is_focused(window)));

        let scroll = |cx: &mut VisualTestContext, delta| {
            cx.simulate_event(gpui::ScrollEvent {
                position: panel.center(),
                delta: gpui::ScrollDelta::Pixels(point(px(0.), delta)),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            settle_app(cx);
            assert_eq!(cx.debug_bounds("preferences-header"), Some(header));
            assert_eq!(cx.debug_bounds("preferences-panel"), Some(panel));
        };
        let body_center = (header.bottom() + panel.bottom()) / 2.;
        scroll(&mut cx, px(1000.));
        let help = cx.debug_bounds("preferences-restore-help").unwrap();
        scroll(&mut cx, body_center - help.center().y);
        let scrolled_help = cx.debug_bounds("preferences-restore-help").unwrap();
        assert!(scrolled_help.bottom() < panel.bottom());
        assert!(scrolled_help.top() >= header.bottom());

        if crate::update::is_configured() {
            scroll(&mut cx, -px(1000.));
            let version = cx.debug_bounds("preferences-update-version").unwrap();
            let check = cx.debug_bounds("preferences-update-check").unwrap();
            assert_eq!(check.size, size(px(26.), px(26.)));
            assert!((check.center().y - version.center().y).abs() <= px(1.));
            assert!(check.left() >= version.right());
            assert!(check.top() >= header.bottom());
            assert!(check.bottom() < panel.bottom());
        }

        let shortcuts = cx.debug_bounds("preferences-shortcuts-open").unwrap();
        scroll(&mut cx, body_center - shortcuts.center().y);
        let shortcut_button = cx.debug_bounds("preferences-shortcuts-open").unwrap();
        assert!(shortcut_button.top() >= header.bottom());
        assert!(shortcut_button.bottom() < panel.bottom());
        cx.simulate_click(shortcut_button.center(), Default::default());
        settle_app(&mut cx);

        let list = cx.debug_bounds("preferences-shortcuts-contents").unwrap();
        let header = cx.debug_bounds("preferences-header").unwrap();
        let panel = cx.debug_bounds("preferences-panel").unwrap();
        assert!(list.top() >= header.bottom());
        assert!(list.bottom() <= panel.bottom());
        let back = cx.debug_bounds("preferences-back").unwrap();
        cx.simulate_click(back.center(), Default::default());
        settle_app(&mut cx);
        assert!(cx.debug_bounds("preferences-shortcuts-contents").is_none());
        assert!(cx.debug_bounds("preferences-restore-help").is_some());
    }

    #[test]
    fn startup_restore_option_cycles_through_valid_strategies() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, _, _| {
            app.workspace_preferences.restore_startup = RestoreStartup::WorkspaceAndTabs;
            assert_eq!(
                app.startup_restore_label(),
                tr!("工作区与标签页", "Workspace and tabs")
            );
            app.cycle_startup_restore();
            assert_eq!(
                app.startup_restore_label(),
                tr!("仅工作区", "Workspace only")
            );
            assert_eq!(
                app.workspace_preferences.restore_startup,
                RestoreStartup::Workspace
            );
            app.cycle_startup_restore();
            assert_eq!(app.startup_restore_label(), tr!("不恢复", "Don't restore"));
            assert_eq!(
                app.workspace_preferences.restore_startup,
                RestoreStartup::None
            );
            app.cycle_startup_restore();
            assert_eq!(
                app.startup_restore_label(),
                tr!("工作区与标签页", "Workspace and tabs")
            );
        });
    }

    #[test]
    fn source_enter_reuses_proven_list_items_and_keeps_exact_fallback() {
        let _lock = app_data_dir_guard();
        let tmp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", tmp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);

        let fence = format!("```md\n{}- item\n```", "padding\n".repeat(240));
        for (name, source, typed, change_marker, worker_ready, returned, expected_count) in [
            (
                "proven quote",
                "> - item\r\n".to_owned(),
                true,
                false,
                false,
                "\n> - ",
                (1, 0),
            ),
            (
                "prefix changed",
                "> - item".to_owned(),
                true,
                true,
                false,
                "\n> + ",
                (2, 1),
            ),
            ("distant fence", fence, true, false, false, "\n", (2, 1)),
            (
                "paragraph",
                "item".to_owned(),
                true,
                false,
                false,
                "\n",
                (1, 0),
            ),
            (
                "installed exact",
                "> - item".to_owned(),
                false,
                false,
                false,
                "\n> - ",
                (1, 0),
            ),
            (
                "ready projection",
                "> - item".to_owned(),
                true,
                true,
                true,
                "\n> + ",
                (1, 0),
            ),
        ] {
            let mut app = TestAppContext::single();
            app.update(bind_keys);
            let (view, cx) = app.add_window_view(Inkling::new);
            let caret = source.find("item").unwrap() + "item".len();
            let editor = cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(None, None, source.clone(), false, window, cx)
                    .unwrap();
                app.set_mode(Mode::Source, window, cx);
                let editor = app.active_tab().unwrap().editor.clone();
                editor.update(cx, |editor, cx| {
                    EntityInputHandler::set_selected_text_range(editor, caret..caret, window, cx);
                });
                editor
            });
            let mut before_enter = source.clone();
            let mut enter_at = caret;
            if typed {
                // Exercise continued same-line input, not a single edit.
                cx.simulate_input("x");
                cx.simulate_input("y");
                before_enter.insert_str(caret, "xy");
                enter_at += 2;
            }
            if change_marker {
                let marker = source.find('-').unwrap();
                cx.update_window_entity(&editor, |editor, window, cx| {
                    EntityInputHandler::set_selected_text_range(
                        editor,
                        marker..marker + 1,
                        window,
                        cx,
                    );
                });
                cx.simulate_input("+");
                before_enter.replace_range(marker..marker + 1, "+");
                cx.update_window_entity(&editor, |editor, window, cx| {
                    EntityInputHandler::set_selected_text_range(
                        editor,
                        enter_at..enter_at,
                        window,
                        cx,
                    );
                });
            }
            let lease = cx.update_window_entity(&view, |app, _, cx| {
                let index = app.active.unwrap();
                assert_eq!(editor.read(cx).persistable_text(cx), before_enter);
                assert_eq!(editor.read(cx).native_index_is_dirty(), typed, "{name}");
                app.tabs[index].semantic_lease(cx).unwrap()
            });

            let initial_count = if typed { (0, 0) } else { (1, 0) };
            assert_eq!(lease.parser_counts(), initial_count, "{name}");
            let worker = if typed {
                let (parked, release, worker) = lease.test_start_worker_paused(true);
                parked.recv_timeout(Duration::from_secs(5)).unwrap();
                if worker_ready {
                    release.send(()).unwrap();
                    worker.join().unwrap();
                    assert!(lease.ready().is_some());
                    None
                } else {
                    Some((release, worker))
                }
            } else {
                None
            };
            cx.simulate_keystrokes("enter");
            let observed = editor.read_with(&cx.cx, |editor, cx| {
                (editor.persistable_text(cx), editor.navigation_selection(cx))
            });
            let before_release = lease.parser_counts();
            if let Some((release, worker)) = worker {
                release.send(()).unwrap();
                worker.join().unwrap();
            }
            let after_release = lease.parser_counts();
            eprintln!(
                "{name}: before={initial_count:?}, Enter={before_release:?}, final={after_release:?}"
            );
            let mut expected = before_enter.clone();
            expected.insert_str(enter_at, returned);
            let new_caret = enter_at + returned.len();
            assert_eq!(observed, (expected.clone(), new_caret..new_caret), "{name}");
            let expected_during_enter = if typed && !worker_ready {
                (expected_count.0 - 1, expected_count.1)
            } else {
                expected_count
            };
            assert_eq!(before_release, expected_during_enter, "{name}");
            assert_eq!(after_release, expected_count, "{name}");

            cx.update_window_entity(&view, |app, window, cx| app.undo_active(window, cx));
            assert_eq!(
                editor.read_with(&cx.cx, |editor, cx| {
                    (editor.persistable_text(cx), editor.navigation_selection(cx))
                }),
                (before_enter, enter_at..enter_at),
                "Undo in {name}"
            );
            cx.update_window_entity(&view, |app, window, cx| app.redo_active(window, cx));
            assert_eq!(
                editor.read_with(&cx.cx, |editor, cx| {
                    (editor.persistable_text(cx), editor.navigation_selection(cx))
                }),
                (expected, new_caret..new_caret),
                "Redo in {name}"
            );
        }
    }

    #[test]
    fn external_drop_shares_a_parked_worker_and_preserves_the_source_hit() {
        use gpui::{FileDropEvent, InputEvent as _};

        let _lock = app_data_dir_guard();
        let fixture = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", fixture.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let note = fixture.path().join("note.md");
        let picture = fixture.path().join("drop.png");
        let source = "Plain body.\n\nTail.\n";
        fs::write(&note, source).unwrap();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([20, 80, 120, 255]))
            .save(&picture)
            .unwrap();

        for invalidate in [false, true] {
            let (document, text) = Document::open(&note).unwrap();
            let mut test_app = TestAppContext::single();
            let (view, mut cx) = test_app.add_window_view(Inkling::new);
            cx.simulate_resize(size(px(760.), px(480.)));
            let editor = cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(Some(document), None, text, false, window, cx)
                    .unwrap();
                app.set_mode(Mode::Source, window, cx);
                app.active_tab().unwrap().editor.clone()
            });
            settle_app(&mut cx);
            let position = cx.update_window_entity(&editor, |editor, window, cx| {
                // The point is determined before the edit. The edit is on a
                // different line, so this hit survives a new frame.
                for y in (80..180).step_by(2) {
                    for x in (80..600).step_by(2) {
                        let position = point(px(x as f32), px(y as f32));
                        if let Some((offset, marker)) = editor.image_drop_target_at(position, cx)
                            && offset == 5
                            && position.y > marker.top()
                            && position.y < marker.bottom()
                        {
                            return position;
                        }
                    }
                }
                panic!(
                    "source hit should be painted in {:?}",
                    window.viewport_size()
                );
            });
            let lease = cx.update_window_entity(&view, |app, window, cx| {
                editor.update(cx, |editor, cx| {
                    let offset = source.find("Tail").unwrap();
                    editor.replace_bytes(offset..offset, "Edited ", window, cx);
                    assert!(editor.native_index_is_dirty());
                });
                app.tabs[app.active.unwrap()].semantic_lease(cx).unwrap()
            });
            let (parked, release, worker) = lease.test_start_worker_paused(true);
            parked.recv_timeout(Duration::from_secs(5)).unwrap();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            let send = |cx: &mut VisualTestContext, event: FileDropEvent| {
                cx.update(|window, cx| window.dispatch_event(event.to_platform_input(), cx));
            };
            send(
                &mut cx,
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths([picture.clone()].into_iter().collect()),
                },
            );
            send(&mut cx, FileDropEvent::Pending { position });
            let hover = view.read_with(&cx.cx, |app, _| app.image_drop_marker.is_some());
            let counts_at_hover = lease.parser_counts();
            send(&mut cx, FileDropEvent::Submit { position });
            if invalidate {
                cx.update_window_entity(&view, |app, window, cx| {
                    app.new_tab(None, None, "Unrelated tab.\n".into(), false, window, cx);
                });
            } else {
                // Repaint the same revision and geometry before work returns.
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                });
            }
            let counts_at_submit = lease.parser_counts();
            release.send(()).unwrap();
            worker.join().unwrap();
            settle_app(&mut cx);
            eprintln!(
                "external Source events: hover_marker={hover}, hover={counts_at_hover:?}, submit={counts_at_submit:?}, final={:?}",
                lease.parser_counts()
            );
            assert_eq!(
                (
                    hover,
                    counts_at_hover,
                    counts_at_submit,
                    lease.parser_counts()
                ),
                (false, (0, 0), (0, 0), (1, 0))
            );
            view.read_with(&cx.cx, |app, cx| {
                if invalidate {
                    assert_eq!(app.active_tab().unwrap().persistable_text(cx), "Unrelated tab.\n");
                    assert!(app.active_alert.iter().chain(&app.pending_alerts).any(|alert| {
                        alert.detail.as_ref() == tr!("无法确认原来的拖放位置，请重新拖入图片。", "The original drop location could not be confirmed. Drop the images again.")
                    }));
                } else {
                    let text = app.active_tab().unwrap().persistable_text(cx);
                    assert!(text.starts_with("Plain\n\n![](note.assets/"), "{text:?}");
                    assert!(text.ends_with(".png)\n\n body.\n\nEdited Tail.\n"), "{text:?}");
                }
            });
        }
    }

    #[test]
    fn external_image_submit_in_reading_reports_read_only_before_import() {
        use gpui::{FileDropEvent, InputEvent as _};

        let _lock = app_data_dir_guard();
        let fixture = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", fixture.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let note = fixture.path().join("note.md");
        let picture = fixture.path().join("drop.png");
        let text = "# Section\n\nBody.\n";
        fs::write(&note, text).unwrap();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([20, 80, 120, 255]))
            .save(&picture)
            .unwrap();
        let (document, source) = Document::open(&note).unwrap();
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        cx.simulate_resize(size(px(760.), px(480.)));
        let lease = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(Some(document), None, source, false, window, cx)
                .unwrap();
            app.set_mode(Mode::Reading, window, cx);
            app.tabs[app.active.unwrap()].semantic_lease(cx).unwrap()
        });
        settle_app(&mut cx);
        let position = view.read_with(&cx.cx, |app, cx| {
            let reader = app.find_reader(cx).unwrap();
            let reader = reader.read(cx);
            (110..340)
                .map(|y| point(px(380.), px(y as f32)))
                .find(|&p| reader.source_line_at_point(p) == Some(2))
                .expect("painted Reading body")
        });
        for event in [
            FileDropEvent::Entered {
                position,
                paths: ExternalPaths([picture].into_iter().collect()),
            },
            FileDropEvent::Submit { position },
        ] {
            cx.update(|window, cx| window.dispatch_event(event.to_platform_input(), cx));
        }
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.active_tab().unwrap().persistable_text(cx), text);
            assert_eq!(app.image_imports_inflight, 0);
            assert!(!fixture.path().join("note.assets").exists());
            assert!(
                app.active_alert
                    .iter()
                    .chain(&app.pending_alerts)
                    .any(|alert| {
                        alert.title.as_ref() == tr!("阅读模式为只读", "Reading view is read-only")
                    })
            );
        });
        assert_eq!(lease.parser_counts(), (1, 0));
    }

    #[test]
    fn external_native_drop_keeps_the_crlf_fence_intact() {
        use gpui::{FileDropEvent, InputEvent as _};

        let _lock = app_data_dir_guard();
        let fixture = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", fixture.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let note = fixture.path().join("note.md");
        let picture = fixture.path().join("drop.png");
        let source = "---\r\ntitle: Native\r\n---\r\n\r\n```txt\r\ninside\r\n```\r\n\r\nTail.\r\n";
        fs::write(&note, source).unwrap();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([20, 80, 120, 255]))
            .save(&picture)
            .unwrap();
        // Pass exact CRLF to the editor because the normal disk opener
        // decodes CRLF to LF before giving text to the editor.
        let (document, _) = Document::open(&note).unwrap();
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        cx.simulate_resize(size(px(760.), px(480.)));
        let (lease, editor) = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(Some(document), None, source.into(), false, window, cx)
                .unwrap();
            let index = app.active.unwrap();
            let editor = app.tabs[index].editor.clone();
            assert_eq!(
                editor.read(cx).rich_surface(),
                Some(crate::editor::RichSurface::Native)
            );
            (app.tabs[index].semantic_lease(cx).unwrap(), editor)
        });
        settle_app(&mut cx);
        let fence_end = source.find("\r\nTail.").unwrap();
        let position = cx.update_window_entity(&editor, |editor, _, cx| {
            for y in 90..330 {
                let position = point(px(380.), px(y as f32));
                if let Some((offset, marker)) = editor.image_drop_target_at(position, cx)
                    && offset == fence_end
                    && marker.top() > position.y
                {
                    return position;
                }
            }
            panic!("the lower half of the fence should target its closing edge");
        });
        for event in [
            FileDropEvent::Entered {
                position,
                paths: ExternalPaths([picture].into_iter().collect()),
            },
            FileDropEvent::Submit { position },
        ] {
            cx.update(|window, cx| window.dispatch_event(event.to_platform_input(), cx));
        }
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let text = app.active_tab().unwrap().persistable_text(cx);
            assert_eq!(&text[..fence_end], &source[..fence_end]);
            assert!(
                text[fence_end..].starts_with("\r\n![](note.assets/"),
                "{text:?}"
            );
            assert!(text.ends_with(".png)\r\n\r\nTail.\r\n"), "{text:?}");
        });
        assert_eq!(lease.parser_counts(), (1, 0));
    }

    #[test]
    fn external_image_drag_paints_and_uses_the_insertion_caret() {
        use gpui::{FileDropEvent, InputEvent as _};

        let _env_lock = app_data_dir_guard();
        let fixture = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", fixture.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let note = fixture.path().join("note.md");
        let picture = fixture.path().join("picture.png");
        let source = "Start here then end";
        fs::write(&note, source).unwrap();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([20, 80, 120, 255]))
            .save(&picture)
            .unwrap();
        let (document, text) = Document::open(&note).unwrap();

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(760.), px(480.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(Some(document), None, text, false, window, cx)
                .unwrap();
        });
        settle_app(&mut cx);

        let editor = view.read_with(&cx.cx, |app, cx| {
            let tab = app.active_tab().unwrap();
            assert_eq!(tab.mode(cx), Mode::Rich);
            tab.editor.clone()
        });
        let positions = cx.update_window_entity(&editor, |editor, window, cx| {
            let mut positions = [None, None];
            for y in (100..220).step_by(3) {
                for x in (40..f32::from(window.viewport_size().width) as i32).step_by(2) {
                    let pointer = point(px(x as f32), px(y as f32));
                    if let Some((offset, caret)) = editor.image_drop_target_at(pointer, cx)
                        && pointer.y > caret.top()
                        && pointer.y < caret.bottom()
                    {
                        match offset {
                            3 => positions[0] = Some((pointer, caret)),
                            11 => positions[1] = Some((pointer, caret)),
                            _ => {}
                        }
                    }
                }
                if positions.iter().all(Option::is_some) {
                    break;
                }
            }
            positions.map(|position| position.expect("visible text caret"))
        });

        let assert_marker = |cx: &mut VisualTestContext, expected: Bounds<Pixels>| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let expected = expected.scale(window.scale_factor());
                let color = rgb(ui_accent()).into();
                assert!(
                    window.painted_quads().iter().any(|quad| {
                        quad.background.as_solid() == Some(color)
                            && quad.bounds.size.height > quad.bounds.size.width
                            && (quad.bounds.left().0 - expected.left().0).abs() <= 1.
                            && (quad.bounds.top().0 - expected.top().0).abs() <= 1.
                    }),
                    "the drag caret must be painted in the editor"
                );
            });
        };
        let paths = ExternalPaths([picture].into_iter().collect());
        let send = |cx: &mut VisualTestContext, event: FileDropEvent| {
            cx.update(|window, cx| {
                window.dispatch_event(event.to_platform_input(), cx);
            });
        };
        send(
            &mut cx,
            FileDropEvent::Entered {
                position: positions[0].0,
                paths: paths.clone(),
            },
        );
        assert_marker(&mut cx, positions[0].1);
        send(
            &mut cx,
            FileDropEvent::Pending {
                position: positions[1].0,
            },
        );
        assert_marker(&mut cx, positions[1].1);
        send(&mut cx, FileDropEvent::Exited);
        view.read_with(&cx.cx, |app, _| assert!(app.image_drop_marker.is_none()));
        send(
            &mut cx,
            FileDropEvent::Entered {
                position: positions[1].0,
                paths,
            },
        );
        send(
            &mut cx,
            FileDropEvent::Submit {
                position: positions[1].0,
            },
        );
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let text = app.active_tab().unwrap().text(cx);
            let (before, image) = text.split_once("![](note.assets/").unwrap();
            assert_eq!(before, "Start here \n\n");
            assert!(image.ends_with(".png)\n\nthen end"), "{text:?}");
            assert!(app.image_drop_marker.is_none());
        });
    }

    #[test]
    fn image_import_waits_for_untitled_note_save_and_cancels_cleanly() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let saved_path = fixture.path().join("pasted.md");
        let image_bytes = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x62, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE5, 0x27, 0xDE, 0xFC, 0x00, 0x00,
            0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
        });
        settle_app(&mut cx);
        cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image {
            format: gpui::ImageFormat::Png,
            bytes: image_bytes.clone(),
            id: 1,
        }));
        cx.simulate_keystrokes("cmd-v");
        settle_app(&mut cx);
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(saved_path.clone()));
        settle_app(&mut cx);

        let canonical_saved_path = saved_path.canonicalize().unwrap();
        view.read_with(&cx.cx, |app, cx| {
            let tab = app.active_tab().expect("saved image target remains open");
            assert_eq!(tab.path(), Some(canonical_saved_path.as_path()));
            assert!(tab.text(cx).contains("![](pasted.assets/"));
            assert!(app.pending_image_imports.is_empty());
        });
        let assets = fixture.path().join("pasted.assets");
        assert_eq!(std::fs::read_dir(assets).unwrap().count(), 1);

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
        });
        settle_app(&mut cx);
        cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image {
            format: gpui::ImageFormat::Png,
            bytes: image_bytes,
            id: 2,
        }));
        cx.simulate_keystrokes("cmd-v");
        settle_app(&mut cx);
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| None);
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let tab = app
                .active_tab()
                .expect("cancelled image target remains open");
            assert!(tab.path().is_none());
            assert!(tab.text(cx).is_empty());
            assert!(app.pending_image_imports.is_empty());
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn image_properties_centers_in_the_editor_and_keeps_width_editable_after_preview() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let source = "/Users/test/Application Support/typora-user-images/image.png";
        let markdown = format!("![original]({source})");
        let bitmap = MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
                image::RgbaImage::from_pixel(1, 1, image::Rgba([20, 80, 120, 255])),
            )])),
            width: 1.,
            height: 1.,
        };
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(1080.), px(720.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.new_note(window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.load(markdown, window, cx));
            let images = editor.update(cx, |editor, _| editor.document_images());
            let image = images.first().expect("the Typora image is rendered");
            assert_eq!(image.source, source.replace(' ', "%20"));
            app.open_image_preview(&image.source, Some(image.range.clone()), bitmap, window, cx);
        });
        settle_app(&mut cx);
        let properties = cx
            .debug_bounds("image-preview-properties")
            .expect("images imported through Typora also have a properties button");
        cx.simulate_click(properties.center(), Default::default());
        settle_app(&mut cx);

        let pane = cx.debug_bounds("document-pane").unwrap();
        let panel = cx.debug_bounds("image-editor-panel").unwrap();
        assert!(pane.left() > px(0.), "the sidebar must remain in view");
        assert!((panel.center().x - pane.center().x).abs() <= px(1.));
        assert!((panel.center().y - pane.center().y).abs() <= px(1.));
        assert!(panel.size.height < pane.size.height - px(150.), "{panel:?}");

        let width = view.read_with(&cx.cx, |app, cx| {
            assert!(app.image_preview.is_none());
            app.image_width_input.read(cx).last_bounds.unwrap()
        });
        cx.simulate_click(width.center(), Default::default());
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.image_preview.is_none());
            assert!(
                app.image_width_input
                    .read(cx)
                    .focus_handle
                    .is_focused(window)
            );
        });

        cx.simulate_resize(size(px(440.), px(250.)));
        settle_app(&mut cx);
        let pane = cx.debug_bounds("document-pane").unwrap();
        let panel = cx.debug_bounds("image-editor-panel").unwrap();
        let header = cx.debug_bounds("image-editor-header").unwrap();
        let body = cx.debug_bounds("image-editor-scroll").unwrap();
        let footer = cx.debug_bounds("image-editor-footer").unwrap();
        let presets = cx.debug_bounds("image-width-presets").unwrap();
        assert!(panel.top() >= pane.top() + px(15.), "{panel:?}");
        assert!(panel.bottom() <= pane.bottom() - px(15.), "{panel:?}");
        assert!(panel.left() >= pane.left() + px(15.), "{panel:?}");
        assert!(panel.right() <= pane.right() - px(15.), "{panel:?}");
        assert!(presets.bottom() > body.bottom(), "{presets:?}, {body:?}");

        cx.simulate_event(gpui::ScrollEvent {
            position: body.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), -px(1000.))),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        settle_app(&mut cx);
        let presets = cx.debug_bounds("image-width-presets").unwrap();
        assert!(presets.bottom() <= body.bottom(), "{presets:?}, {body:?}");
        assert_eq!(cx.debug_bounds("image-editor-header"), Some(header));
        assert_eq!(cx.debug_bounds("image-editor-footer"), Some(footer));

        cx.simulate_keystrokes("3 2 0 enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert!(app.image_editor.is_none());
            assert!(app.image_preview.is_none());
            let text = app.active_tab().unwrap().text(cx);
            assert_eq!(text, format!("![original]({source}){{width=320}}"));
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn image_preview_closes_when_clicking_the_image_or_surrounding_space() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let bitmap = MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
                image::RgbaImage::from_pixel(800, 200, image::Rgba([20, 80, 120, 255])),
            )])),
            width: 800.,
            height: 200.,
        };
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(760.), px(480.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            app.open_image_preview("image.png", None, bitmap.clone(), window, cx);
        });
        settle_app(&mut cx);

        let image = cx
            .debug_bounds("image-preview-image")
            .expect("visible preview image");
        assert!(
            (f32::from(image.size.width) / f32::from(image.size.height) - 4.).abs() < 0.01,
            "the preview must keep the image aspect ratio: {image:?}"
        );

        let x = image.center().x;
        let clicks = [
            (point(x, image.top() - px(1.)), "above the image"),
            (image.center(), "on the image"),
            (point(x, image.bottom() + px(1.)), "below the image"),
        ];
        for (index, (position, area)) in clicks.into_iter().enumerate() {
            if index != 0 {
                cx.update_window_entity(&view, |app, window, cx| {
                    app.open_image_preview("image.png", None, bitmap.clone(), window, cx);
                });
                settle_app(&mut cx);
            }
            cx.simulate_click(position, Default::default());
            settle_app(&mut cx);
            view.read_with(&cx.cx, |app, _| {
                assert!(app.image_preview.is_none(), "click {area} closes preview");
            });
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    fn image_preview_arrows_and_keys_step_through_document_images() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let pixels = image::RgbaImage::from_pixel(800, 200, image::Rgba([20, 80, 120, 255]));
        let first_path = data_dir.path().join("a.png");
        let second_path = data_dir.path().join("b.png");
        pixels.save(&first_path).unwrap();
        pixels.save(&second_path).unwrap();
        let bitmap = MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)])),
            width: 800.,
            height: 200.,
        };
        let first_source = first_path.to_str().unwrap();
        let first_image = format!("![first]({first_source})");
        let text = format!("{first_image}\n\n![second]({})\n", second_path.display());
        let first_range = 0..first_image.len();
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(760.), px(480.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.load(text, window, cx));
            app.open_image_preview(first_source, Some(first_range), bitmap, window, cx);
        });
        settle_app(&mut cx);

        view.read_with(&cx.cx, |app, _| {
            let preview = app.image_preview.as_ref().unwrap();
            assert_eq!(preview.len(), 2);
            assert_eq!(preview.index, 0);
        });
        let next = cx
            .debug_bounds("image-preview-next")
            .expect("next image button");
        let image = cx.debug_bounds("image-preview-image").unwrap();
        let content = cx.debug_bounds("image-preview-content").unwrap();
        assert_eq!(
            image.size.width,
            content.size.width - px(2. * image_preview::CONTENT_PADDING),
            "the arrows must leave the full preview width available to the image"
        );
        assert_eq!(image.center(), content.center());
        assert!(
            image.contains(&next.center()),
            "the arrow must accept clicks above the painted image"
        );
        assert!(cx.debug_bounds("image-preview-previous").is_none());
        cx.simulate_click(next.center(), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.image_preview.as_ref().unwrap().index, 1);
        });
        assert!(cx.debug_bounds("image-preview-previous").is_some());
        assert!(cx.debug_bounds("image-preview-next").is_none());

        cx.simulate_keystrokes("left");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.image_preview.as_ref().unwrap().index, 0);
        });
    }

    fn gallery_test_bitmap(value: u8) -> MediaBitmap {
        let pixels = image::RgbaImage::from_pixel(4, 4, image::Rgba([value, 0, 0, 255]));
        MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)])),
            width: 4.,
            height: 4.,
        }
    }

    #[test]
    fn c3a_source_and_native_open_the_same_revision_gallery_once() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        for mode in [Mode::Source, Mode::Rich] {
            let mut test_app = TestAppContext::single();
            test_app.update(bind_keys);
            let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
            let text = "Plain body.\n\n![first](same.png)\n\n![second](same.png)\n";
            cx.update_window_entity(&view, |app, window, cx| {
                window.activate_window();
                app.new_tab(None, None, text.into(), false, window, cx);
                app.set_mode(Mode::Source, window, cx);
                let editor = app.active_tab().unwrap().editor.clone();
                editor.update(cx, |editor, cx| {
                    EntityInputHandler::set_selected_text_range(editor, 1..1, window, cx);
                });
                app.set_mode(mode, window, cx);
                if mode == Mode::Rich {
                    assert_eq!(
                        editor.read(cx).rich_surface(),
                        Some(crate::editor::RichSurface::Native)
                    );
                }
            });
            settle_app(&mut cx);
            cx.simulate_input("x");
            let (lease, clicked) = cx.update_window_entity(&view, |app, window, cx| {
                let index = app.active.unwrap();
                let tab = &mut app.tabs[index];
                assert_eq!(
                    tab.editor.read(cx).native_index_is_dirty(),
                    mode == Mode::Source,
                    "{mode:?}"
                );
                let committed = tab.persistable_text(cx);
                assert_eq!(committed, format!("Px{}", &text[1..]));
                let start = committed.find("![second]").unwrap();
                let clicked = start..start + "![second](same.png)".len();
                let lease = tab.semantic_lease(cx).unwrap();
                assert_eq!(lease.parser_counts(), (0, 0));
                let bitmap = gallery_test_bitmap(42);
                app.open_image_preview(
                    "same.png",
                    Some(clicked.clone()),
                    bitmap.clone(),
                    window,
                    cx,
                );
                let preview = app.current_image_preview(cx).unwrap();
                assert!(Arc::ptr_eq(&preview.lease, &lease));
                assert!(preview.gallery.is_none());
                assert!(Arc::ptr_eq(
                    &preview.media.as_ref().unwrap().image,
                    &bitmap.image
                ));
                assert_eq!(preview.current().range, Some(&clicked));
                assert_eq!(
                    lease.parser_counts(),
                    (0, 0),
                    "opening must not synchronously parse"
                );
                (lease, clicked)
            });
            settle_app(&mut cx);
            cx.update_window_entity(&view, |app, window, cx| {
                let preview = app.current_image_preview(cx).unwrap();
                assert_eq!(preview.len(), 2);
                assert_eq!(preview.index, 1);
                assert_eq!(preview.current().range.unwrap().start, clicked.start);
                assert_eq!(preview.target.as_ref().unwrap().alt, "second");
                app.step_image_preview(-1, window, cx);
                let preview = app.current_image_preview(cx).unwrap();
                assert_eq!(preview.current().source, "same.png");
                assert!(preview.current().range.unwrap().end < clicked.start);
                assert_eq!(preview.target.as_ref().unwrap().alt, "first");
                let tab_id = preview.lease.key.tab_id;
                app.on_editor_event(
                    tab_id,
                    EditorEvent::ImageMediaReady {
                        source: "same.png".into(),
                        media: Some(gallery_test_bitmap(99)),
                    },
                    window,
                    cx,
                );
                let preview = app.current_image_preview(cx).unwrap();
                assert!(
                    preview.media.is_some(),
                    "another occurrence of the asset reuses its bitmap"
                );
                assert!(
                    !app.active_tab()
                        .unwrap()
                        .media
                        .gallery_image_is_queued("same.png", None)
                );
                app.edit_preview_image_properties(window, cx);
                let properties = app.image_editor.as_ref().unwrap();
                assert_eq!(properties.target.alt, "first");
                assert!(properties.target.range.end < clicked.start);
            });
            assert_eq!(lease.parser_counts(), (1, 0));
        }
    }

    #[test]
    fn c3a_gallery_preserves_native_image_classes_and_the_html_opt_out() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        for render_html in [true, false] {
            let text = format!(
                "---\nrender_html: {render_html}\n---\n\n\
                ![stand](same.png){{width=120}}\n\n\
                Before ![inline](same.png) after.\n\n\
                ![[wiki.png|320]]\n\n\
                <img src=\"safe.png\" width=\"100\">\n\n\
                Before <img src=\"inline-html.png\"> after.\n\n\
                <img src=\"data:image/png;base64,AAAA\">\n"
            );
            cx.update_window_entity(&view, |app, window, cx| {
                app.new_tab(None, None, text.clone(), false, window, cx);
                let start = text.find("![stand]").unwrap();
                app.open_image_preview(
                    "same.png",
                    Some(start..start + "![stand](same.png)".len()),
                    gallery_test_bitmap(12),
                    window,
                    cx,
                );
            });
            settle_app(&mut cx);
            view.read_with(&cx.cx, |app, cx| {
                let preview = app.current_image_preview(cx).unwrap();
                let gallery = preview.gallery.as_ref().unwrap();
                let mut expected = vec![
                    ("same.png", "![stand](same.png){width=120}"),
                    ("same.png", "![inline](same.png)"),
                    ("wiki.png", "![[wiki.png|320]]"),
                ];
                if render_html {
                    expected.extend([
                        ("safe.png", "<img src=\"safe.png\" width=\"100\">"),
                        ("inline-html.png", "<img src=\"inline-html.png\">"),
                    ]);
                }
                assert_eq!(
                    gallery
                        .iter()
                        .map(|item| (item.source.as_str(), text[item.range.clone()].trim_end()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(preview.target.as_ref().unwrap().width, Some(120));
                assert_eq!(preview.lease.parser_counts(), (1, 0));
            });
        }
    }

    #[test]
    fn c3a_old_gallery_publication_and_bitmap_cannot_overwrite_a_new_preview() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(Inkling::new);
        let stale = gallery_test_bitmap(13);
        let current = gallery_test_bitmap(55);
        cx.update_window_entity(&view, |app, window, cx| {
            let a = "![alpha](same.png)\n";
            let first = app
                .new_tab(None, None, a.into(), false, window, cx)
                .unwrap();
            app.open_image_preview(
                "same.png",
                Some(0..a.trim_end().len()),
                stale.clone(),
                window,
                cx,
            );
            let first_request = app.image_preview.as_ref().unwrap().request;
            app.close_image_preview(window, cx);
            app.open_image_preview(
                "same.png",
                Some(0..a.trim_end().len()),
                current.clone(),
                window,
                cx,
            );
            assert_ne!(app.image_preview.as_ref().unwrap().request, first_request);
            assert!(app.image_preview.as_ref().unwrap().gallery.is_none());
            app.publish_image_gallery(
                first_request,
                vec![crate::editor::DocumentImage {
                    source: "wrong.png".into(),
                    range: 0..1,
                }]
                .into(),
                cx,
            );
            assert!(app.image_preview.as_ref().unwrap().gallery.is_none());
            assert!(
                !app.active_tab()
                    .unwrap()
                    .media
                    .gallery_image_is_queued("same.png", None)
            );
            app.poll_gallery_bitmap(true, cx);
            app.on_editor_event(
                first,
                EditorEvent::ImageMediaReady {
                    source: "same.png".into(),
                    media: Some(stale.clone()),
                },
                window,
                cx,
            );
            assert!(
                !app.active_tab()
                    .unwrap()
                    .media
                    .gallery_image_is_queued("same.png", None)
            );
            assert!(Arc::ptr_eq(
                &app.image_preview
                    .as_ref()
                    .unwrap()
                    .media
                    .as_ref()
                    .unwrap()
                    .image,
                &current.image
            ));

            let rev = app.active_tab().unwrap().editor.read(cx).source_revision();
            let b = "![beta](same.png)\n";
            app.new_tab(None, None, b.into(), false, window, cx);
            app.on_editor_event(
                first,
                EditorEvent::ImageActivated {
                    source_revision: rev,
                    document_path: None,
                    source: "same.png".into(),
                    source_range: Some(0..a.trim_end().len()),
                    media: Some(stale.clone()),
                },
                window,
                cx,
            );
            assert!(
                app.image_preview.is_none(),
                "an old tab's bitmap must not reopen it"
            );
            app.open_image_preview(
                "same.png",
                Some(0..b.trim_end().len()),
                current.clone(),
                window,
                cx,
            );
            app.remove_tab(first, window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let preview = app.current_image_preview(cx).unwrap();
            assert_eq!(preview.len(), 1);
            assert_eq!(preview.target.as_ref().unwrap().alt, "beta");
            assert!(Arc::ptr_eq(
                &preview.media.as_ref().unwrap().image,
                &current.image
            ));
        });
    }

    #[test]
    fn image_preview_closes_from_background_click_and_escape() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let bitmap = MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
                image::RgbaImage::from_pixel(1, 1, image::Rgba([20, 80, 120, 255])),
            )])),
            width: 1.,
            height: 1.,
        };
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            app.open_image_preview("image.png", None, bitmap.clone(), window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert!(app.image_preview.is_some()));

        // GPUI only collects element bounds for debug selectors in debug builds.
        #[cfg(debug_assertions)]
        {
            let close = cx.debug_bounds("image-preview-close").unwrap();
            assert_eq!(close.size, size(px(26.), px(26.)));
            cx.simulate_click(close.center(), Default::default());
            settle_app(&mut cx);
            cx.update_window_entity(&view, |app, window, cx| {
                assert!(
                    app.image_preview.is_none(),
                    "close icon click closes preview"
                );
                let editor = app.active_tab().unwrap().editor.clone();
                assert!(editor.read(cx).focus_handle(cx).is_focused(window));
                app.open_image_preview("image.png", None, bitmap.clone(), window, cx);
            });
            settle_app(&mut cx);
        }
        cx.simulate_keystrokes("tab");
        press_activation_key(&mut cx, "enter");
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.image_preview.is_none(), "Enter closes preview");
            let editor = app.active_tab().unwrap().editor.clone();
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
            app.open_image_preview("image.png", None, bitmap.clone(), window, cx);
        });
        settle_app(&mut cx);

        cx.simulate_click(point(px(24.), px(112.)), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(
                app.image_preview.is_none(),
                "blank backdrop click closes preview"
            );
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_image_preview("image.png", None, bitmap, window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(app.image_preview.is_none(), "Escape closes preview");
        });
    }

    #[test]
    fn fresh_window_has_no_tab_and_workspace_switch_starts_empty() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspace_a = fixture.path().join("workspace-a");
        let workspace_b = fixture.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        let workspace_a = workspace_a.canonicalize().unwrap();
        let workspace_b = workspace_b.canonicalize().unwrap();
        let note_a = workspace_a.join("note.md");
        std::fs::write(&note_a, "# Workspace A\n").unwrap();

        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        view.read_with(&cx.cx, |app, _| {
            assert!(app.tabs.is_empty());
            assert!(app.active.is_none());
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let note_id = app.tabs.first().expect("new note creates a tab").id;
            app.remove_tab(note_id, window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(
                app.tabs.is_empty(),
                "closing the last tab restores the empty surface"
            );
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_a.as_path()));
            assert!(app.tabs.is_empty());
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_path(note_a.clone(), None, window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.active_tab().and_then(Tab::path), Some(note_a.as_path()));
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_b.clone(), window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_b.as_path()));
            assert!(app.tabs.is_empty());
            assert!(app.active.is_none());
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(note_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_b.as_path()));
            assert!(app.tabs.is_empty());
            assert!(app.active.is_none());
        });
    }

    #[test]
    fn cancelled_workspace_switch_keeps_dirty_tabs_and_workspace() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspace_a = fixture.path().join("workspace-a");
        let workspace_b = fixture.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        let workspace_a = workspace_a.canonicalize().unwrap();
        let workspace_b = workspace_b.canonicalize().unwrap();

        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let tab = app.tabs.first_mut().expect("new note creates a tab");
            tab.dirty = true;
            tab.revision = 1;
            tab.force_save_as = true;
            app.open_folder(workspace_b.clone(), window, cx);
        });
        settle_app(&mut cx);
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("取消");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_a.as_path()));
            assert_eq!(app.tabs.len(), 1);
            assert!(app.tabs[0].dirty);
        });
    }

    #[test]
    fn discard_workspace_switch_closes_all_old_tabs_after_confirmation() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspace_a = fixture.path().join("workspace-a");
        let workspace_b = fixture.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        let workspace_a = workspace_a.canonicalize().unwrap();
        let workspace_b = workspace_b.canonicalize().unwrap();

        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let tab = app.tabs.first_mut().expect("new note creates a tab");
            tab.dirty = true;
            tab.revision = 1;
            tab.force_save_as = true;
            app.open_folder(workspace_b.clone(), window, cx);
        });
        settle_app(&mut cx);
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("全部不保存");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_b.as_path()));
            assert!(app.tabs.is_empty());
            assert!(app.active.is_none());
        });
    }

    #[test]
    fn workspace_switch_save_as_cancel_keeps_old_context() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspace_a = fixture.path().join("workspace-a");
        let workspace_b = fixture.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        let workspace_a = workspace_a.canonicalize().unwrap();
        let workspace_b = workspace_b.canonicalize().unwrap();

        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let tab = app.tabs.first_mut().expect("new note creates a tab");
            tab.dirty = true;
            tab.revision = 1;
            tab.force_save_as = true;
            app.open_folder(workspace_b.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_prompt_answer("全部保存");
        settle_app(&mut cx);
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| None);
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_a.as_path()));
            assert_eq!(app.tabs.len(), 1);
            assert!(app.tabs[0].dirty);
            assert!(app.tabs[0].path().is_none());
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_b.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_prompt_answer("全部保存");
        settle_app(&mut cx);
        let saved_note = workspace_a.join("untitled.md");
        cx.simulate_new_path_selection(|_| Some(saved_note.clone()));
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_b.as_path()));
            assert!(app.tabs.is_empty());
            assert!(app.active.is_none());
        });
        assert!(saved_note.is_file());
    }

    #[test]
    fn workspace_switch_revalidates_destination_after_save_as() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspace_a = fixture.path().join("workspace-a");
        let workspace_b = fixture.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        let workspace_a = workspace_a.canonicalize().unwrap();
        let workspace_b = workspace_b.canonicalize().unwrap();

        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let tab = app.tabs.first_mut().expect("new note creates a tab");
            tab.dirty = true;
            tab.revision = 1;
            tab.force_save_as = true;
            app.open_folder(workspace_b.clone(), window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_prompt_answer("全部保存");
        settle_app(&mut cx);
        assert!(cx.did_prompt_for_new_path());
        std::fs::remove_dir_all(&workspace_b).unwrap();
        let saved_note = workspace_a.join("untitled.md");
        cx.simulate_new_path_selection(|_| Some(saved_note.clone()));
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_a.as_path()));
            assert_eq!(app.tabs.len(), 1);
            assert_eq!(
                app.active_tab().and_then(Tab::path),
                Some(saved_note.as_path())
            );
            assert!(!app.tabs[0].dirty);
        });
        assert!(saved_note.is_file());
    }

    #[test]
    fn refresh_during_pending_workspace_switch_does_not_strand_the_switch() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspace_a = fixture.path().join("workspace-a");
        let workspace_b = fixture.path().join("workspace-b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        std::fs::write(workspace_a.join("outgoing.md"), "# Outgoing\n").unwrap();
        std::fs::write(workspace_b.join("landed.md"), "# Landed\n").unwrap();
        let workspace_a = workspace_a.canonicalize().unwrap();
        let workspace_b = workspace_b.canonicalize().unwrap();
        let landed = workspace_b.join("landed.md");

        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_a.clone(), window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_a.as_path()));
        });

        // Queue the destination scan and then Refresh the outgoing workspace
        // in the same turn, before the executor runs either scan. This is the
        // production "Refresh right after choosing a folder" ordering. Before
        // the fix the refresh bumped the same scan generation as the
        // destination scan, so the destination result was dropped and the
        // pending switch was stranded with scan_complete=false.
        cx.update_window_entity(&view, |app, window, cx| {
            app.open_folder(workspace_b.clone(), window, cx);
            assert!(app.busy, "workspace switch should hold the busy flag");
            assert!(
                app.pending_workspace_switch
                    .as_ref()
                    .is_some_and(|switch| switch.path == workspace_b),
                "destination switch should be pending before the refresh"
            );
            app.refresh_folder(window, cx);
            assert!(
                app.pending_workspace_switch
                    .as_ref()
                    .is_some_and(|switch| switch.path == workspace_b),
                "refresh must not discard the pending destination"
            );
            assert!(
                app.busy,
                "refresh must not clear the busy flag owned by the switch"
            );
        });
        settle_app(&mut cx);

        view.read_with(&cx.cx, |app, _| {
            assert_eq!(
                app.folder.as_deref(),
                Some(workspace_b.as_path()),
                "refresh during the pending switch must not cancel the switch"
            );
            assert!(
                app.pending_workspace_switch.is_none(),
                "workspace switch was left stranded after refresh"
            );
            assert!(!app.busy, "busy flag was stranded after refresh");
            assert!(
                app.entries.iter().any(|entry| entry.path == landed),
                "committed workspace should carry the destination scan entries"
            );
        });

        // A later refresh of the now-active workspace still has to work.
        cx.update_window_entity(&view, |app, window, cx| {
            app.refresh_folder(window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.folder.as_deref(), Some(workspace_b.as_path()));
            assert!(app.pending_workspace_switch.is_none());
            assert!(!app.busy);
            assert!(app.entries.iter().any(|entry| entry.path == landed));
        });
    }

    #[test]
    fn closed_files_stay_closed_and_open_tabs_keep_their_order() {
        let home = PathBuf::from("/workspace/home.zh-en.md");
        let reference = PathBuf::from("/workspace/notes/reference-and-anchors.md");
        let readme = PathBuf::from("/workspace/README.md");
        let ime = PathBuf::from("/workspace/ime-long.md");

        // ime-long.md was opened earlier, then closed. It is still recent but
        // no longer an open tab, so restore must not reopen it.
        let tabs = [
            (Some(home.clone()), false, false),
            (Some(reference.clone()), false, false),
            (Some(readme.clone()), false, false),
        ];
        let ordered = Inkling::session_persist_order(tabs);
        let mut session = workspace::Session {
            recent_files: vec![ime],
            ..workspace::Session::default()
        };
        workspace::update_session_files(&mut session, &ordered, Some(reference.as_path()));
        let restored = workspace::session_restore_files(&session, |_| true);
        assert_eq!(restored, vec![home, reference.clone(), readme]);
        assert_eq!(session.active_file.as_deref(), Some(reference.as_path()));
    }

    #[test]
    fn recovered_and_preview_tabs_are_not_persisted_as_open_files() {
        let recovered = PathBuf::from("/workspace/recovered.md");
        let preview = PathBuf::from("/workspace/preview.md");
        let ordinary = PathBuf::from("/workspace/ordinary.md");
        let ordered = Inkling::session_persist_order([
            (Some(recovered), true, false),
            (Some(preview), false, true),
            (Some(ordinary.clone()), false, false),
        ]);
        assert_eq!(ordered, vec![ordinary]);
    }

    #[test]
    fn session_active_disk_tab_wins_over_a_recovery_draft_with_the_same_path() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let note = temp.path().join("shared-path.md");
        let disk_text = "# Disk document\n";
        std::fs::write(&note, disk_text).unwrap();
        let note = note.canonicalize().unwrap();
        let store = workspace::StateStore::at(&data);
        store
            .write_recovery(&Recovery {
                workspace: None,
                active: Some(0),
                documents: vec![RecoveryDocument {
                    path: Some(note.clone()),
                    text: "# Recovery draft\n".into(),
                    format: Format::default(),
                }],
            })
            .unwrap();
        let mut session = workspace::Session::default();
        workspace::update_session_files(&mut session, &[note.clone()], Some(&note));
        store.write_session(&session).unwrap();

        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", &data) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.tabs.len(), 1);
            assert!(app.tabs[0].force_save_as);
            assert!(app.tabs[0].document.is_none());
            assert_eq!(app.tabs[0].path(), Some(note.as_path()));
        });

        cx.update_window_entity(&view, |app, window, cx| app.restore_session(window, cx));
        settle_app(&mut cx);
        let (draft_index, disk_index) = view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.tabs.len(), 2, "draft and disk tab remain independent");
            let draft_index = app
                .tabs
                .iter()
                .position(|tab| {
                    tab.force_save_as
                        && tab.document.is_none()
                        && tab.path() == Some(note.as_path())
                })
                .expect("recovery draft with the disk path hint");
            let disk_index = app
                .tabs
                .iter()
                .position(|tab| {
                    !tab.force_save_as
                        && tab
                            .document
                            .as_ref()
                            .is_some_and(|document| document.path == note)
                })
                .expect("ordinary disk tab for the same path");
            assert_ne!(draft_index, disk_index);
            assert_eq!(app.tabs[draft_index].text(cx), "# Recovery draft\n");
            assert_eq!(app.tabs[disk_index].text(cx), disk_text);
            assert_eq!(
                app.active,
                Some(disk_index),
                "the session's active disk path selects the ordinary tab"
            );
            (draft_index, disk_index)
        });
        assert_eq!(std::fs::read_to_string(&note).unwrap(), disk_text);

        cx.update_window_entity(&view, |app, _, cx| app.persist_session(cx));
        settle_app(&mut cx);
        let persisted = workspace::read_session().unwrap().unwrap();
        assert_eq!(persisted.open_files, vec![note.clone()]);
        assert_eq!(persisted.active_file.as_deref(), Some(note.as_path()));

        cx.update_window_entity(&view, |app, window, cx| {
            app.activate_tab(draft_index, window, cx);
            app.persist_session(cx);
        });
        settle_app(&mut cx);
        let persisted = workspace::read_session().unwrap().unwrap();
        assert_eq!(persisted.open_files, vec![note.clone()]);
        assert_eq!(
            persisted.active_file, None,
            "an unsaved recovery draft is not persisted as the active disk file"
        );
        assert_eq!(std::fs::read_to_string(&note).unwrap(), disk_text);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.active, Some(draft_index));
            assert!(app.tabs[disk_index].document.is_some());
        });
    }

    #[test]
    fn no_restore_never_reopens_a_recovered_workspace() {
        let session = Some(PathBuf::from("/workspace/session"));
        let recovered = Some(PathBuf::from("/workspace/recovered"));

        assert_eq!(
            startup_workspace_folder(RestoreStartup::None, session.clone(), recovered.clone()),
            None
        );
        assert_eq!(
            startup_workspace_folder(
                RestoreStartup::Workspace,
                session.clone(),
                recovered.clone()
            ),
            session
        );
        assert_eq!(
            startup_workspace_folder(RestoreStartup::Workspace, None, recovered.clone()),
            recovered
        );
        assert_eq!(
            startup_workspace_folder(RestoreStartup::WorkspaceAndTabs, session.clone(), recovered),
            session
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    fn empty_document_and_sidebar_states_offer_new_and_open_actions() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(440.), px(340.)));
        settle_app(&mut cx);
        for id in [
            "document-empty-new-note",
            "document-empty-open-file",
            "document-empty-open-folder",
            "sidebar-empty-new-note",
            "sidebar-open-folder",
        ] {
            assert!(cx.debug_bounds(id).is_some(), "{id}");
        }
        assert!(cx.debug_bounds("outline-popover-toggle").is_none());

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
        });
        settle_app(&mut cx);
        let close = cx
            .debug_bounds("tab-close-1")
            .expect("document close control");
        assert_eq!(close.size.width, px(24.));
        assert_eq!(close.size.height, px(24.));
        cx.simulate_click(close.center(), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert!(app.tabs.is_empty()));

        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().to_path_buf();
        cx.update_window_entity(&view, |app, _, cx| {
            app.folder = Some(root.clone());
            app.sidebar.set_workspace(Some(root.clone()));
            app.entries = Arc::default();
            cx.notify();
        });
        settle_app(&mut cx);
        for id in [
            "sidebar-file-tree-empty",
            "sidebar-empty-new-file",
            "sidebar-empty-open-folder",
        ] {
            assert!(cx.debug_bounds(id).is_some(), "{id}");
        }
    }

    #[test]
    fn app_menus_update_when_the_active_document_mode_changes() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let menu_item_state = |menus: &[gpui::OwnedMenu], name: &str, action: &dyn gpui::Action| {
            let menu = menus
                .iter()
                .find(|menu| menu.name.as_ref() == name)
                .unwrap();
            menu.items
                .iter()
                .find_map(|item| match item {
                    gpui::OwnedMenuItem::Action {
                        action: candidate,
                        checked,
                        disabled,
                        ..
                    } if candidate.partial_eq(action) => Some((*disabled, *checked)),
                    _ => None,
                })
                .unwrap()
        };

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        settle_app(&mut cx);
        let empty = cx.update(|_, cx| cx.get_menus().unwrap());
        assert!(menu_item_state(&empty, "视图", &SourceMode).0);

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Heading\n".into(), false, window, cx);
            app.set_mode(Mode::Rich, window, cx);
        });
        settle_app(&mut cx);
        let rich = cx.update(|_, cx| cx.get_menus().unwrap());
        assert_eq!(menu_item_state(&rich, "视图", &RichMode), (false, true));

        cx.update_window_entity(&view, |app, window, cx| {
            app.set_mode(Mode::Reading, window, cx);
        });
        settle_app(&mut cx);
        let reading = cx.update(|_, cx| cx.get_menus().unwrap());
        assert_eq!(
            menu_item_state(&reading, "视图", &ReadingMode),
            (false, true)
        );
        assert!(menu_item_state(&reading, "编辑", &ReplaceInDocument).0);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn sidebar_context_menu_opens_from_the_tree_and_supports_keyboard_actions() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let note = root.join("note.md");
        std::fs::write(&note, "# Note\n").unwrap();
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let previous_focus = cx.update_window_entity(&view, |app, window, cx| {
            app.folder = Some(root.clone());
            app.sidebar.set_workspace(Some(root.clone()));
            app.entries = vec![Entry {
                path: note.clone(),
                relative: PathBuf::from("note.md"),
                is_dir: false,
            }]
            .into();
            app.sidebar.select(Some(note.clone()));
            app.sidebar_focus.focus(window, cx);
            format!("{:?}", window.focused(cx))
        });
        settle_app(&mut cx);

        cx.simulate_keystrokes("shift-f10");
        settle_app(&mut cx);
        assert!(cx.debug_bounds("sidebar-context-menu").is_some());
        assert!(cx.debug_bounds("sidebar-context-item-5").is_some());
        cx.update_window_entity(&view, |app, window, _| {
            let menu = app.sidebar_menu.as_ref().unwrap();
            let disabled_paste = menu.focus_handles[5]
                .as_ref()
                .expect("action rows keep stable handles while disabled");
            assert!(!disabled_paste.is_focused(window));
        });
        cx.simulate_keystrokes("down");
        settle_app(&mut cx);
        let first_item_focused = cx.update_window_entity(&view, |app, window, _| {
            app.sidebar_menu
                .as_ref()
                .and_then(|menu| menu.focus_handles.first())
                .and_then(Option::as_ref)
                .is_some_and(|handle| handle.is_focused(window))
        });
        assert!(first_item_focused, "Down selects the first enabled action");
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert!(app.sidebar_menu.is_none()));
        assert_eq!(
            cx.update(|window, cx| format!("{:?}", window.focused(cx))),
            previous_focus,
            "Escape restores the file tree focus"
        );

        cx.simulate_keystrokes("shift-f10");
        settle_app(&mut cx);
        cx.simulate_keystrokes("enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(app.sidebar_menu.is_none());
            assert!(app.sidebar_name_prompt.is_some());
        });
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "# Note\n");
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert!(app.sidebar_name_prompt.is_none()));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn opened_tab_menu_tracks_close_others_when_it_becomes_enabled() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let first_id = cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(None, None, "# First\n".into(), false, window, cx)
                .expect("first tab opens");
            app.open_sidebar_menu(
                sidebar_menu::SidebarTarget::Opened(id),
                point(px(20.), px(20.)),
                window,
                cx,
            );
            id
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            let menu = app.sidebar_menu.as_ref().expect("tab menu remains open");
            assert!(menu.focus_handles[0].is_some());
        });

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Second\n".into(), false, window, cx);
        });
        settle_app(&mut cx);
        assert!(cx.debug_bounds("sidebar-context-item-0").is_some());
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.sidebar_menu.is_some());
            window.focus(&app.sidebar_menu_focus, cx);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("down");
        settle_app(&mut cx);
        let close_others_focused = cx.update_window_entity(&view, |app, window, _| {
            app.sidebar_menu
                .as_ref()
                .and_then(|menu| menu.focus_handles.first())
                .and_then(Option::as_ref)
                .is_some_and(|handle| handle.is_focused(window))
        });
        assert!(
            close_others_focused,
            "newly enabled Close Others is keyboard reachable"
        );

        cx.simulate_keystrokes("enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(app.sidebar_menu.is_none());
            assert_eq!(app.tabs.len(), 1);
            assert_eq!(app.tabs[0].id, first_id);
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn workspace_picker_supports_keyboard_selection_and_escape_focus_restore() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let first = fixture.path().join("first");
        let second = fixture.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let first = first.canonicalize().unwrap();
        let second = second.canonicalize().unwrap();

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let previous_focus = cx.update_window_entity(&view, |app, window, cx| {
            app.recent_workspaces = vec![first.clone(), second.clone()];
            app.focus_handle.focus(window, cx);
            let focused = format!("{:?}", window.focused(cx));
            app.toggle_workspace_picker(window, cx);
            focused
        });
        settle_app(&mut cx);
        assert!(cx.debug_bounds("workspace-picker-menu").is_some());
        cx.simulate_keystrokes("down");
        settle_app(&mut cx);
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(!app.sidebar.workspace_picker_open())
        });
        assert_eq!(
            cx.update(|window, cx| format!("{:?}", window.focused(cx))),
            previous_focus,
            "Escape restores focus before opening the workspace picker"
        );

        cx.update_window_entity(&view, |app, window, cx| {
            app.toggle_workspace_picker(window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("down enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(!app.sidebar.workspace_picker_open());
            assert_eq!(app.folder.as_deref(), Some(second.as_path()));
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn workspace_picker_keeps_its_snapshot_and_scrolls_focused_rows_into_view() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let fixture = tempfile::tempdir().unwrap();
        let workspaces = (0..10)
            .map(|index| fixture.path().join(format!("workspace-{index:02}")))
            .collect::<Vec<_>>();
        for path in &workspaces {
            std::fs::create_dir_all(path).unwrap();
        }
        let workspaces = workspaces
            .into_iter()
            .map(|path| path.canonicalize().unwrap())
            .collect::<Vec<_>>();
        let target = workspaces[9].clone();

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(440.), px(340.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.recent_workspaces = workspaces.clone();
            app.toggle_workspace_picker(window, cx);
        });
        settle_app(&mut cx);

        // A folder load may replace recents while the picker remains open.
        cx.update_window_entity(&view, |app, _, cx| {
            app.recent_workspaces.clear();
            app.sidebar.set_workspace(Some(workspaces[9].clone()));
            cx.notify();
        });
        settle_app(&mut cx);

        for _ in 0..9 {
            cx.simulate_keystrokes("down");
        }
        settle_app(&mut cx);
        let list = cx
            .debug_bounds("workspace-picker-list")
            .expect("workspace picker list is rendered");
        let focused_row = cx
            .debug_bounds("workspace-picker-item-9")
            .expect("focused workspace row stays rendered");
        assert!(focused_row.top() >= list.top());
        assert!(focused_row.bottom() <= list.bottom());

        cx.simulate_keystrokes("enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(!app.sidebar.workspace_picker_open());
            assert_eq!(app.folder.as_deref(), Some(target.as_path()));
        });
    }

    #[test]
    fn theme_choice_survives_restart_in_private_state() {
        let state = tempfile::tempdir().unwrap();
        assert_eq!(
            appearance::load(Some(state.path())),
            AppearanceSettings::default(),
            "a fresh install follows the system appearance with standard contrast and full motion"
        );
        let settings = AppearanceSettings {
            theme: ThemePreference::Dark,
            ..Default::default()
        };
        appearance::save(Some(state.path()), settings).unwrap();
        assert_eq!(appearance::load(Some(state.path())), settings);
        assert_eq!(
            fs::read_to_string(state.path().join("appearance.v1")).unwrap(),
            "version=1\nschema=1\nkind=appearance\ntheme=dark\ncontrast=normal\nmotion=full\n"
        );
        assert!(resolved_dark(
            ThemePreference::System,
            WindowAppearance::Dark
        ));
        assert!(!resolved_dark(
            ThemePreference::System,
            WindowAppearance::Light
        ));
    }

    #[test]
    fn persisted_contrast_and_motion_apply_at_startup() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            data_dir.path().join("appearance.v1"),
            "version=1\nschema=1\nkind=appearance\ntheme=light\ncontrast=high\nmotion=reduced\n",
        )
        .unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, _| {
            assert_eq!(app.theme, ThemePreference::Light);
            assert_eq!(app.contrast, ContrastPreference::High);
            assert_eq!(app.motion, MotionPreference::Reduced);
            assert!(
                crate::editor::theme::effective_is_high_contrast(),
                "the saved high-contrast token set is active"
            );
            let palette = crate::editor::theme::DocumentPalette::for_window(window);
            assert!(palette.high_contrast);
            assert_eq!(palette.background, rgb(0xffffff).into());
        });
        cx.update(|_, cx| assert!(cx.reduce_motion()));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn settings_apply_and_persist_contrast_and_reduced_motion() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(900.), px(900.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            app.typewriter_mode = true;
            app.toggle_preferences(window, cx);
        });
        settle_app(&mut cx);

        for id in [
            "pref-contrast-normal",
            "pref-contrast-high",
            "pref-motion-full",
            "pref-motion-reduced",
        ] {
            assert!(cx.debug_bounds(id).is_some(), "settings page exposes {id}");
        }

        // Pin light so the high-contrast token values are deterministic.
        let light = cx.debug_bounds("pref-theme-light").unwrap();
        cx.simulate_click(light.center(), Default::default());
        settle_app(&mut cx);
        let high = cx.debug_bounds("pref-contrast-high").unwrap();
        cx.simulate_click(high.center(), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.contrast, ContrastPreference::High);
            assert_eq!(
                ui_shell().background,
                0x00ff_ffff,
                "the shell palette switches to the independent high-contrast background token"
            );
            assert_eq!(
                ui_shell().border,
                0x0012_1212,
                "the shell palette switches to the independent high-contrast border token"
            );
            assert!(
                app.active_tab()
                    .unwrap()
                    .editor
                    .read(cx)
                    .uses_high_contrast_palette(),
                "the editor re-colors with the high-contrast document tokens"
            );
        });
        assert!(crate::editor::theme::effective_is_high_contrast());
        let saved = std::fs::read_to_string(data_dir.path().join("appearance.v1")).unwrap();
        assert!(saved.contains("theme=light"));
        assert!(saved.contains("contrast=high"));
        assert!(saved.contains("motion=full"));

        let reduced = cx.debug_bounds("pref-motion-reduced").unwrap();
        cx.simulate_click(reduced.center(), Default::default());
        settle_app(&mut cx);
        cx.update(|_, cx| assert!(cx.reduce_motion()));
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.motion, MotionPreference::Reduced);
            assert!(app.typewriter_mode, "the saved preference is retained");
            let editor = app.active_tab().unwrap().editor.read(cx);
            assert!(
                !editor.typewriter_enabled(),
                "reduced motion actually disables typewriter scroll"
            );
        });
        let saved = std::fs::read_to_string(data_dir.path().join("appearance.v1")).unwrap();
        assert!(saved.contains("motion=reduced"));

        let full = cx.debug_bounds("pref-motion-full").unwrap();
        cx.simulate_click(full.center(), Default::default());
        settle_app(&mut cx);
        cx.update(|_, cx| assert!(!cx.reduce_motion()));
        view.read_with(&cx.cx, |app, cx| {
            let editor = app.active_tab().unwrap().editor.read(cx);
            assert!(
                editor.typewriter_enabled(),
                "restoring full motion re-enables the retained typewriter preference"
            );
        });
    }

    #[test]
    fn resolved_appearance_repaints_documents_before_the_window_snapshot_updates() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let (editor, repaints, _subscription) =
            cx.update_window_entity(&view, |app, window, cx| {
                app.new_note(window, cx);
                let editor = app.active_tab().unwrap().editor.clone();
                let repaints = std::rc::Rc::new(std::cell::Cell::new(0));
                let count = repaints.clone();
                let subscription = cx.observe(&editor, move |_, _, _| {
                    count.set(count.get() + 1);
                });
                (editor, repaints, subscription)
            });

        cx.update_window_entity(&view, |app, _, cx| {
            app.theme = ThemePreference::System;
            app.set_effective_appearance(WindowAppearance::Dark, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            editor.read_with(&cx.cx, |editor, _| editor.mode()),
            Mode::Rich
        );
        assert!(repaints.get() > 0, "the document view is invalidated");
        cx.update_window_entity(&view, |app, window, _| {
            assert_eq!(window.appearance(), WindowAppearance::Light);
            assert!(crate::editor::theme::effective_is_dark(window));
            assert!(app.dark_ui);
        });
    }

    #[test]
    fn effective_appearance_refresh_respects_manual_theme_overrides() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        cx.update_window_entity(&view, |app, _, cx| {
            app.theme = ThemePreference::System;
            app.set_effective_appearance(WindowAppearance::Dark, cx);
            assert!(app.dark_ui);
            app.set_effective_appearance(WindowAppearance::Light, cx);
            assert!(!app.dark_ui);

            app.theme = ThemePreference::Light;
            app.set_effective_appearance(WindowAppearance::Dark, cx);
            assert!(!app.dark_ui);
            app.theme = ThemePreference::Dark;
            app.set_effective_appearance(WindowAppearance::Light, cx);
            assert!(app.dark_ui);
        });
    }

    #[test]
    fn high_contrast_preference_is_independent_from_manual_light_and_dark_themes() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.theme = ThemePreference::Light;
            app.set_effective_theme_preferences(false, true, cx);
            assert!(!app.dark_ui);
            assert!(app.high_contrast_ui);
            let palette = crate::editor::theme::DocumentPalette::for_window(window);
            assert!(!palette.dark);
            assert!(palette.high_contrast);
            assert_eq!(ui_shell().border, 0x121212);

            app.theme = ThemePreference::Dark;
            app.set_effective_theme_preferences(true, true, cx);
            assert!(app.dark_ui);
            assert!(app.high_contrast_ui);
            assert_eq!(ui_shell().border, 0xffffff);

            app.set_effective_theme_preferences(true, false, cx);
            assert!(!app.high_contrast_ui);
            assert!(!crate::editor::theme::effective_is_high_contrast());
        });
    }

    #[test]
    fn linux_high_contrast_theme_names_are_detected_conservatively() {
        for name in [
            "HighContrast",
            "HighContrastInverse",
            "Adwaita-hc",
            "Adwaita:high-contrast",
            "ContrastWhite",
        ] {
            assert!(theme_name_is_high_contrast(name), "{name}");
        }
        for name in ["Adwaita", "Adwaita:dark", "Breeze", "Yaru-light"] {
            assert!(!theme_name_is_high_contrast(name), "{name}");
        }
    }

    #[test]
    fn an_older_successful_write_advances_the_disk_snapshot_but_stays_dirty() {
        assert_eq!(successful_write_state(7, 7), (7, false));
        assert_eq!(
            successful_write_state(7, 9),
            (7, true),
            "the committed stamp moves to revision 7 while revision 9 remains queued"
        );
    }

    #[test]
    fn linux_tab_navigation_keystrokes_parse_with_gpui() {
        // gpui_linux maps XKB Prior/Next to these single-token key names.
        for keystroke in ["ctrl-pagedown", "ctrl-pageup"] {
            gpui::Keystroke::parse(keystroke)
                .unwrap_or_else(|error| panic!("{keystroke} must be valid: {error}"));
        }
    }

    fn patch_for(text: &str, offset: usize, op: TableOp) -> TablePatch {
        let (range, replacement) = apply(text, offset, op).unwrap();
        TablePatch {
            expected: text[range.clone()].to_owned(),
            range,
            replacement,
        }
    }

    #[test]
    fn successive_and_closing_table_patches_preserve_unrelated_source() {
        let original = "# lead\n\n| H1 | H2 |\n| --- | --- |\n| a | b |\n\n> tail\n";
        let base_offset = find_table(original, original.find("H1").unwrap())
            .unwrap()
            .range
            .start;
        let mut expected_source =
            original[find_table(original, base_offset).unwrap().range].to_owned();
        let mut document = original.to_owned();

        let insert_row = patch_for(&document, document.find("H1").unwrap(), TableOp::InsertRow);
        document =
            checked_table_patch(&document, base_offset, &expected_source, &insert_row).unwrap();
        expected_source = document[find_table(&document, base_offset).unwrap().range].to_owned();

        let insert_column = patch_for(
            &document,
            document.find("H1").unwrap(),
            TableOp::InsertColumn,
        );
        document =
            checked_table_patch(&document, base_offset, &expected_source, &insert_column).unwrap();
        expected_source = document[find_table(&document, base_offset).unwrap().range].to_owned();

        // This is the synchronous closing-cell patch that used to be emitted
        // into an event queue and dropped with the table subscription.
        let closing_cell = patch_for(
            &document,
            document.find("| a |").unwrap() + 2,
            TableOp::SetCell {
                row: 2,
                column: 1,
                text: "closed".into(),
            },
        );
        document =
            checked_table_patch(&document, base_offset, &expected_source, &closing_cell).unwrap();

        let final_table = find_table(&document, base_offset).unwrap();
        assert!(document.starts_with("# lead\n\n"));
        assert!(document.ends_with("\n> tail\n"));
        let final_source = &document[final_table.range];
        assert!(final_source.starts_with("| H1 |"), "{final_source:?}");
        assert!(final_source.contains("closed"));
        assert!(!final_source.contains("| a | b |"));
    }

    #[test]
    fn plain_text_documents_have_no_outline_or_markdown_commands() {
        let source = "# literal heading\n**not bold**\n";
        assert!(headings_for_document(DocumentKind::PlainText, source).is_empty());
        assert_eq!(
            headings_for_document(DocumentKind::Markdown, source).len(),
            1
        );

        let plain = commands::filtered_for_context(
            "粗体",
            commands::CommandContext::new(false, false, false),
        );
        assert!(plain.is_empty(), "plain text hides Markdown formatting");
        let markdown = commands::filtered_for_context(
            "粗体",
            commands::CommandContext::new(true, false, false),
        );
        assert!(
            markdown
                .iter()
                .any(|command| *command == commands::Command::Bold)
        );
        assert!(
            commands::filtered_for_context(
                "源码",
                commands::CommandContext::new(false, false, false),
            )
            .contains(&commands::Command::SourceMode)
        );
        let empty = commands::filtered_for_context(
            "粗体",
            commands::CommandContext::new(false, false, false),
        );
        assert!(empty.is_empty(), "empty documents hide Markdown editing");
    }

    #[test]
    fn plain_text_export_and_print_show_the_same_explanation() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore_env = RestoreAppDataDir(previous);
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(
                None,
                Some(temp.path().join("note.txt")),
                "# Literal heading".into(),
                false,
                window,
                cx,
            );
            app.export_document(crate::rendering::ExportFormat::Html, window, cx);
            app.print_document(window, cx);
            let details = app
                .active_alert
                .iter()
                .chain(&app.pending_alerts)
                .map(|alert| alert.detail.as_ref())
                .collect::<Vec<_>>();
            assert_eq!(
                details,
                [tr!(
                    "纯文本文档不支持导出或打印。",
                    "Plain text documents can't be exported or printed."
                )]
            );
        });
        assert!(!cx.did_prompt_for_new_path());
    }

    #[test]
    fn export_picker_keeps_the_originating_tab_and_excludes_ime_preedit() {
        let _env_lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("export.html");
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore_env = RestoreAppDataDir(previous);
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        let committed = cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Committed note\n".into(), false, window, cx);
            let index = app.active.unwrap();
            let committed = app.tabs[index].semantic_lease(cx).unwrap();
            app.set_mode(Mode::Source, window, cx);
            let tab = app.active_tab().unwrap();
            tab.editor.update(cx, |editor, cx| {
                gpui::EntityInputHandler::replace_and_mark_text_in_range(
                    editor,
                    Some(2..2),
                    "pending-preedit",
                    Some(15..15),
                    window,
                    cx,
                );
            });
            assert!(tab.text(cx).contains("pending-preedit"));
            app.export_document(crate::rendering::ExportFormat::Html, window, cx);
            assert!(Arc::ptr_eq(
                &committed,
                &app.tabs[index].semantic_lease(cx).unwrap()
            ));
            committed
        });
        assert!(cx.did_prompt_for_new_path());

        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Other tab\n".into(), false, window, cx);
            app.remove_tab(committed.key.tab_id, window, cx);
        });
        cx.simulate_new_path_selection(|_| Some(output.clone()));
        cx.run_until_parked();

        let html = std::fs::read_to_string(output).unwrap();
        assert!(html.contains("Committed note"));
        assert!(!html.contains("pending-preedit"));
        assert!(!html.contains("Other tab"));
        assert_eq!(committed.build_count(), 1);
        assert_eq!(committed.source.as_ref(), "# Committed note\n");
    }

    #[test]
    fn tab_switching_works_from_the_shortcut_and_palette() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let first = cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.palette_commands("粗体", cx).is_empty());
            app.new_note(window, cx);
            assert!(app.palette_commands("下一个标签页", cx).is_empty());
            app.active_tab().unwrap().id
        });
        let second = cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            app.active_tab().unwrap().id
        });
        settle_app(&mut cx);

        cx.simulate_keystrokes("ctrl-tab");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.active_tab().unwrap().id, first);
        });

        cx.simulate_keystrokes("ctrl-shift-tab");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.active_tab().unwrap().id, second);
        });

        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-shift-]"
        } else {
            "ctrl-pagedown"
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.active_tab().unwrap().id, first);
        });
        cx.simulate_keystrokes("ctrl-shift-tab");
        settle_app(&mut cx);

        cx.update_window_entity(&view, |app, window, cx| {
            app.toggle_command_palette(window, cx);
            app.search_input.update(cx, |input, cx| {
                input.set_content("下一个标签页", cx);
            });
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(!app.palette_visible);
            assert_eq!(app.active_tab().unwrap().id, first);
        });
    }

    #[test]
    fn bookmark_shortcut_does_not_replace_editor_duplicate() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "alpha\nbeta\n".into(), false, window, cx);
            app.set_mode(Mode::Source, window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        });
        settle_app(&mut cx);

        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-d"
        } else {
            "ctrl-d"
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let text = app.active_tab().unwrap().text(cx);
            assert!(text.contains("alpha\nalpha\nbeta"), "{text:?}");
        });

        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-alt-b"
        } else {
            "ctrl-alt-b"
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(!app.active_tab().unwrap().bookmarks.is_empty());
        });
    }

    #[test]
    fn metadata_backed_search_and_outline_shortcuts_dispatch() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "# Heading\n".into(), false, window, cx);
            app.set_mode(Mode::Rich, window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        });
        settle_app(&mut cx);

        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-alt-l"
        } else {
            "ctrl-alt-l"
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert!(app.outline_popover.is_open()));
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);

        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-shift-g"
        } else {
            "ctrl-shift-g"
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert!(app.sidebar.search_open()));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn command_palette_dismisses_on_outside_click_and_escape() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| app.new_note(window, cx));
        cx.simulate_resize(size(px(1080.), px(720.)));
        settle_app(&mut cx);

        let shortcut = if cfg!(target_os = "macos") {
            "cmd-shift-p"
        } else {
            "ctrl-shift-p"
        };
        let panel_id = "command-palette-panel";
        cx.simulate_keystrokes(shortcut);
        settle_app(&mut cx);
        let panel = cx.debug_bounds(panel_id).unwrap();
        cx.simulate_click(
            point(panel.center().x, panel.top() + px(20.)),
            Default::default(),
        );
        settle_app(&mut cx);
        assert!(
            cx.debug_bounds(panel_id).is_some(),
            "clicking the search field keeps the palette open"
        );
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        assert!(
            cx.debug_bounds(panel_id).is_none(),
            "Escape closes the focused palette"
        );

        cx.simulate_keystrokes(shortcut);
        settle_app(&mut cx);
        assert!(cx.debug_bounds(panel_id).is_some());
        cx.simulate_click(point(px(24.), px(400.)), Default::default());
        settle_app(&mut cx);
        assert!(
            cx.debug_bounds(panel_id).is_none(),
            "clicking outside closes the palette"
        );

        cx.simulate_keystrokes(shortcut);
        settle_app(&mut cx);
        assert!(cx.debug_bounds(panel_id).is_some());
        cx.update_window_entity(&view, |app, window, cx| app.focus_handle.focus(window, cx));
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        assert!(
            cx.debug_bounds(panel_id).is_none(),
            "Escape closes the palette when the app root has focus"
        );
    }

    #[test]
    fn quick_open_waits_for_the_current_large_workspace_query() {
        let _lock = app_data_dir_guard();
        let mut test_app = TestAppContext::single();
        let executor = test_app.executor();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let root = PathBuf::from("/tmp/inkling-quick-open-query-test");
        cx.update_window_entity(&view, |app, window, cx| {
            app.folder = Some(root.clone());
            app.entries = (0..1_000)
                .map(|index| format!("note-{index:04}.md"))
                .chain(["alpha.md".to_owned(), "beta.md".to_owned()])
                .map(|name| Entry {
                    path: root.join(&name),
                    relative: name.into(),
                    is_dir: false,
                })
                .collect();
            app.open_quick_open(QuickMode::Files, window, cx);
            app.quick_input
                .update(cx, |input, cx| input.set_content("alpha", cx));
            app.refresh_quick_rows(cx);
        });
        cx.run_until_parked();
        executor.advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(app.quick.ranking.is_none(), "alpha search did not finish");
            assert_eq!(
                app.quick.rows.first().map(|row| row.label.as_str()),
                Some("alpha.md")
            );
            for query in ["note", "beta"] {
                app.quick_input
                    .update(cx, |input, cx| input.set_content(query, cx));
                app.refresh_quick_rows(cx);
            }
            assert!(app.quick.rows.is_empty());
            app.run_quick_selection(window, cx);
            assert!(
                app.quick.visible,
                "Enter must not activate the prior result"
            );
        });
        cx.run_until_parked();
        executor.advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, _, _| {
            assert!(app.quick.ranking.is_none());
            assert_eq!(app.quick.rows.len(), 1);
            assert_eq!(app.quick.rows[0].label, "beta.md");
        });
    }

    #[test]
    fn quick_and_find_announcements_write_polite_atomic_accesskit_status() {
        let mut quick = QuickState::default();
        quick.rows = vec![
            QuickRow {
                label: "alpha.md".into(),
                detail: "Workspace files".into(),
                path: None,
                line: None,
            },
            QuickRow {
                label: "beta.md".into(),
                detail: "Workspace files".into(),
                path: None,
                line: None,
            },
        ];
        let mut node = gpui::accesskit::Node::new(Role::Status);

        let first_result = quick_live_announcement(&quick, "");
        write_live_region_node(&mut node, &first_result);
        assert!(node.label().unwrap().contains("alpha.md"));
        assert_eq!(node.value(), Some(first_result.as_ref()));
        assert_eq!(node.live(), Some(gpui::accesskit::Live::Polite));
        assert!(node.is_live_atomic());

        quick.selection = 1;
        let second_result = quick_live_announcement(&quick, "");
        write_live_region_node(&mut node, &second_result);
        assert_ne!(first_result, second_result);
        assert!(node.label().unwrap().contains("beta.md"));
        assert_eq!(node.value(), Some(second_result.as_ref()));
        assert_eq!(node.live(), Some(gpui::accesskit::Live::Polite));
        assert!(node.is_live_atomic());

        let mut find = FindState {
            open: true,
            status: Some("2 matches".into()),
            ..Default::default()
        };
        write_live_region_node(&mut node, &find_live_announcement(&find));
        assert_eq!(node.label(), Some("2 matches"));
        assert_eq!(node.value(), Some("2 matches"));
        find.status = Some("Moved to line 8".into());
        write_live_region_node(&mut node, &find_live_announcement(&find));
        assert_eq!(node.label(), Some("Moved to line 8"));
        assert_eq!(node.value(), Some("Moved to line 8"));
        assert_eq!(node.live(), Some(gpui::accesskit::Live::Polite));
        assert!(node.is_live_atomic());
    }

    struct FocusedAccessKitNode {
        parent: gpui::accesskit::Node,
        text: gpui::accesskit::Node,
        text_id: gpui::accesskit::NodeId,
        /// Only the debug-only rendered tree test needs the parent id; the
        /// other unit tests assert the parent node directly.
        #[cfg(debug_assertions)]
        parent_id: gpui::accesskit::NodeId,
    }

    impl FocusedAccessKitNode {
        fn from_state(state: &SearchA11yState) -> Self {
            let text_id = gpui::accesskit::NodeId(7);
            #[cfg(debug_assertions)]
            let parent_id = gpui::accesskit::NodeId(6);
            let mut parent = gpui::accesskit::Node::new(Role::Unknown);
            let text = apply_search_a11y(state, &mut parent, text_id);
            Self {
                parent,
                text,
                text_id,
                #[cfg(debug_assertions)]
                parent_id,
            }
        }

        fn selection(&self) -> gpui::accesskit::TextSelection {
            *self
                .parent
                .text_selection()
                .expect("focused TextInput carries a selection")
        }

        /// Assemble the same focused node and synthetic child into a tree
        /// update, so the parent/child/focus relationship is asserted directly
        /// instead of depending on a platform accessibility adapter.
        #[cfg(debug_assertions)]
        fn tree(&self) -> gpui::accesskit::TreeUpdate {
            use gpui::accesskit::{Node, NodeId, Tree, TreeId, TreeUpdate};

            const ROOT: NodeId = NodeId(1);
            let mut root = Node::new(Role::Application);
            root.set_children([self.parent_id]);
            TreeUpdate {
                nodes: vec![
                    (ROOT, root),
                    (self.parent_id, self.parent.clone()),
                    (self.text_id, self.text.clone()),
                ],
                tree: Some(Tree::new(ROOT)),
                tree_id: TreeId::ROOT,
                focus: self.parent_id,
            }
        }
    }

    #[test]
    fn search_input_node_is_one_focused_text_input_with_a_selectable_text_run() {
        let state = SearchA11yState::new("搜索", "搜索…", "alpha 中文", 6..12, false);
        let node = FocusedAccessKitNode::from_state(&state);

        assert_eq!(node.parent.role(), Role::TextInput);
        assert_eq!(node.parent.label(), Some("搜索"));
        assert_eq!(node.parent.value(), Some("alpha 中文"));
        assert_eq!(node.parent.placeholder(), Some("搜索…"));
        assert_eq!(node.parent.children(), &[node.text_id]);

        assert_eq!(node.text.role(), Role::TextRun);
        assert_eq!(node.text.value(), Some("alpha 中文"));
        assert_eq!(
            node.text.character_lengths(),
            &[1, 1, 1, 1, 1, 1, 3, 3],
            "character lengths must describe UTF-8 bytes per character"
        );
        assert_eq!(node.selection().anchor.node, node.text_id);
        assert_eq!(node.selection().focus.node, node.text_id);
        assert_eq!(node.selection().anchor.character_index, 6);
        assert_eq!(node.selection().focus.character_index, 8);

        // Reversed selections keep the anchor at the original start and put
        // the active end at the smaller character index.
        let reversed = SearchA11yState::new("搜索", "搜索…", "alpha 中文", 6..12, true);
        let node = FocusedAccessKitNode::from_state(&reversed);
        assert_eq!(node.selection().anchor.character_index, 8);
        assert_eq!(node.selection().focus.character_index, 6);

        // An empty query still exposes a degenerate selection at index 0.
        let empty = SearchA11yState::new("搜索", "搜索…", "", 0..0, false);
        let node = FocusedAccessKitNode::from_state(&empty);
        assert_eq!(node.parent.value(), Some(""));
        assert_eq!(node.parent.children(), &[node.text_id]);
        assert!(node.text.character_lengths().is_empty());
        assert_eq!(node.selection().anchor.character_index, 0);
        assert_eq!(node.selection().focus.character_index, 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn rendered_search_input_keeps_real_focus_on_the_text_input_node() {
        let mut app = TestAppContext::single();
        app.update(bind_keys);
        let (input, cx) = app.add_window_view(|window, cx| {
            let mut input = SearchInput::new_with("test-search", "搜索…", "测试搜索", window, cx);
            input.set_content("alpha 中文", cx);
            input.selected_range = 6..12;
            input.selection_reversed = false;
            input
        });
        cx.simulate_resize(size(px(320.), px(48.)));
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.activate_window();
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        }

        let focus_handle = input.read_with(&cx.cx, |input, _| input.focus_handle.clone());
        assert_eq!(
            cx.update(|window, app| window.focused(app)),
            Some(focus_handle.clone()),
            "the real SearchInput remains the window's focused element"
        );

        // The synthetic TextRun is a child node, not a GPUI element, so Tab
        // and Shift-Tab cannot move focus off the SearchInput.
        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(
            cx.update(|window, app| window.focused(app)),
            Some(focus_handle),
            "the text run does not add a second tab stop"
        );

        // The test platform never activates a platform accessibility adapter,
        // so assemble the production node relationship directly and assert the
        // tree's focus and children rather than fabricating a screen-reader
        // result.
        let state = input.read_with(&cx.cx, |input, _| input.a11y_state());
        let node = FocusedAccessKitNode::from_state(&state);
        let tree = node.tree();
        assert_eq!(tree.focus, node.parent_id);
        assert_eq!(tree.nodes.len(), 3);
        assert_eq!(tree.nodes[0].1.children(), &[node.parent_id]);
        assert_eq!(tree.nodes[1].1.children(), &[node.text_id]);
        assert_eq!(tree.nodes[1].1.role(), Role::TextInput);
        assert_eq!(tree.nodes[2].1.role(), Role::TextRun);
        assert_eq!(
            tree.nodes[2].1.label(),
            None,
            "the text run is not a second labelled control"
        );
    }

    #[test]
    fn announcement_gate_coalesces_rapid_updates_but_never_delays_state_changes() {
        let start = Instant::now();
        let results_interval = RESULT_ANNOUNCE_INTERVAL;
        let location_interval = LOCATION_ANNOUNCE_INTERVAL;
        let mut gate = AnnouncementGate::default();
        let results = |text: &str| SharedString::from(text.to_owned());

        let first = results("1 match");
        assert_eq!(
            gate.plan(AnnouncementKind::Results, &first, start),
            Some(AnnouncementPlan::Deliver)
        );
        gate.commit(AnnouncementKind::Results, first.clone(), start);
        assert_eq!(
            gate.plan(AnnouncementKind::Results, &first, start),
            None,
            "an immediately repeated message is deduplicated"
        );

        // A new count inside the quiet interval is held, and each newer value
        // replaces the pending one instead of queueing another announcement.
        let second = results("2 matches");
        assert_eq!(
            gate.plan(
                AnnouncementKind::Results,
                &second,
                start + Duration::from_millis(40)
            ),
            Some(AnnouncementPlan::Coalesce(
                results_interval - Duration::from_millis(40)
            ))
        );
        let third = results("3 matches");
        assert_eq!(
            gate.plan(
                AnnouncementKind::Results,
                &third,
                start + Duration::from_millis(120)
            ),
            Some(AnnouncementPlan::Coalesce(
                results_interval - Duration::from_millis(120)
            ))
        );
        // Only the first message was ever committed.
        assert_eq!(gate.last, Some((AnnouncementKind::Results, first.clone())));

        // Summary/state categories are delivered immediately, even in the
        // middle of a results quiet interval.
        for (kind, text) in [
            (AnnouncementKind::Loading, "Finding…"),
            (AnnouncementKind::Empty, "No matches for “zzz”"),
            (AnnouncementKind::Mode, "Enter the text to find"),
            (AnnouncementKind::Error, "Autosave failed"),
        ] {
            let message = results(text);
            assert_eq!(
                gate.plan(kind, &message, start + Duration::from_millis(130)),
                Some(AnnouncementPlan::Deliver)
            );
            gate.commit(kind, message, start + Duration::from_millis(130));
        }

        // Location has its own independent interval.
        let first_location = results("Moved to line 3");
        assert_eq!(
            gate.plan(
                AnnouncementKind::Location,
                &first_location,
                start + Duration::from_millis(140)
            ),
            Some(AnnouncementPlan::Deliver)
        );
        gate.commit(
            AnnouncementKind::Location,
            first_location.clone(),
            start + Duration::from_millis(140),
        );
        let next_location = results("Moved to line 4");
        assert_eq!(
            gate.plan(
                AnnouncementKind::Location,
                &next_location,
                start + Duration::from_millis(190)
            ),
            Some(AnnouncementPlan::Coalesce(
                location_interval - Duration::from_millis(50)
            ))
        );

        // An immediately repeated message is suppressed even after the
        // interval has elapsed.
        assert_eq!(
            gate.plan(
                AnnouncementKind::Location,
                &first_location,
                start + Duration::from_secs(10)
            ),
            None
        );
        // Once the interval has fully elapsed, a new count is delivered.
        assert_eq!(
            gate.plan(AnnouncementKind::Results, &third, start + results_interval),
            Some(AnnouncementPlan::Deliver)
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    fn find_visible_status_never_waits_for_the_polite_live_region() {
        let _lock = app_data_dir_guard();
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let start = Instant::now();
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "alpha beta alpha".into(), false, window, cx)
                .unwrap();
            app.open_find(false, window, cx);
            app.find.test_now = Some(start);
            app.find_input
                .update(cx, |input, cx| input.set_content("alpha", cx));
            app.update_find_status(cx);
            let first_status = app.find.status.clone().expect("visible count");
            let first_live = app.find.live_status.clone();
            assert_eq!(first_live.as_ref(), Some(&first_status));

            // The second query changes the visible count immediately. The
            // polite live text is coalesced and still shows the first count.
            app.find.test_now = Some(start + Duration::from_millis(30));
            app.find_input
                .update(cx, |input, cx| input.set_content("alpha beta", cx));
            app.update_find_status(cx);
            let second_status = app.find.status.clone().expect("visible count");
            assert_ne!(first_status, second_status);
            assert_eq!(
                app.find.live_status.as_ref(),
                Some(&first_status),
                "only the polite live text is delayed"
            );
        });

        // The coalesced announcement arrives on the background timer without
        // any further visible-status work.
        cx.executor().advance_clock(RESULT_ANNOUNCE_INTERVAL);
        cx.run_until_parked();
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(
                app.find.live_status.as_deref(),
                app.find.status.as_deref(),
                "the delayed polite text catches up with the visible status"
            );
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn quick_open_live_text_coalesces_results_while_state_changes_stay_immediate() {
        let _lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let start = Instant::now();
        cx.update_window_entity(&view, |app, _, cx| {
            app.quick.visible = true;
            app.quick.test_now = Some(start);

            let first: SharedString = "1 result".into();
            app.announce_quick(AnnouncementKind::Results, first.clone(), cx);
            assert_eq!(app.quick.live_message.as_ref(), Some(&first));

            app.quick.test_now = Some(start + Duration::from_millis(20));
            app.announce_quick(AnnouncementKind::Results, "2 results".into(), cx);
            assert_eq!(
                app.quick.live_message.as_ref(),
                Some(&first),
                "a rapid second count does not flood the live region"
            );
        });

        // The coalesced result count still arrives after the quiet interval.
        cx.executor().advance_clock(RESULT_ANNOUNCE_INTERVAL);
        cx.run_until_parked();
        cx.update_window_entity(&view, |app, _, cx| {
            assert_eq!(
                app.quick.live_message.as_deref(),
                Some("2 results"),
                "the coalesced count is announced once the query settles"
            );

            // A loading transition is a state change and is delivered at once.
            app.quick.test_now = Some(start + Duration::from_millis(30));
            app.announce_quick(AnnouncementKind::Loading, "Searching…".into(), cx);
            assert_eq!(app.quick.live_message.as_deref(), Some("Searching…"));

            // Empty, mode, and save/recovery errors bypass throttling.
            for (kind, message) in [
                (AnnouncementKind::Empty, "No matching files"),
                (AnnouncementKind::Mode, "Recent Files"),
                (
                    AnnouncementKind::Error,
                    "Recovery copy could not be written",
                ),
            ] {
                app.announce_quick(kind, message.into(), cx);
                assert_eq!(app.quick.live_message.as_deref(), Some(message));
            }
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn quick_open_tree_exposes_complete_query_selection_placeholder_and_result_count() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let root = PathBuf::from("/tmp/inkling-quick-open-search-a11y-test");
        cx.update_window_entity(&view, |app, window, cx| {
            app.folder = Some(root.clone());
            app.entries = ["alpha.md", "alphabet.md"]
                .into_iter()
                .map(|name| Entry {
                    path: root.join(name),
                    relative: name.into(),
                    is_dir: false,
                })
                .collect::<Vec<_>>()
                .into();
            app.open_quick_open(QuickMode::Files, window, cx);
        });
        settle_app(&mut cx);

        // Use the same focused text path as a keyboard user. The two shifted
        // moves select the final two characters without changing the query.
        cx.simulate_input("alpha");
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        cx.simulate_keystrokes("shift-left shift-left");
        settle_app(&mut cx);

        let (content, selected_range, selection_reversed, role_label, placeholder) = view
            .read_with(&cx.cx, |app, cx| {
                let input = app.quick_input.read(cx);
                (
                    input.content.clone(),
                    input.selected_range.clone(),
                    input.selection_reversed,
                    input.role_label,
                    input.placeholder,
                )
            });
        assert_eq!(content, "alpha");
        assert_eq!(selected_range, 3..5);
        assert!(selection_reversed);
        let live_announcement = view.read_with(&cx.cx, |app, _| {
            quick_live_announcement(&app.quick, &content)
        });

        // GPUI's test platform does not activate its aggregate platform tree.
        // Build the same bounded AccessKit TreeUpdate from the exact keyboard
        // state and production helpers consumed by `SearchInput::render`, so
        // this asserts semantics rather than only focus.
        let root_id = gpui::accesskit::NodeId(1);
        let search_id = gpui::accesskit::NodeId(2);
        let run_id = gpui::accesskit::NodeId(3);
        let live_id = gpui::accesskit::NodeId(4);
        let mut root_node = gpui::accesskit::Node::new(Role::Application);
        root_node.set_children([search_id, live_id]);
        let mut search_node = gpui::accesskit::Node::new(Role::TextInput);
        search_node.set_label(role_label.to_owned());
        search_node.set_value(content.clone());
        search_node.set_placeholder(placeholder.to_owned());
        search_node.set_children([run_id]);
        search_node.set_text_selection(search_input_text_selection(
            &content,
            &selected_range,
            selection_reversed,
            run_id,
        ));
        let mut live_node = gpui::accesskit::Node::new(Role::Status);
        write_live_region_node(&mut live_node, &live_announcement);
        let update = gpui::accesskit::TreeUpdate {
            nodes: vec![
                (root_id, root_node),
                (search_id, search_node),
                (run_id, search_input_text_run(&content)),
                (live_id, live_node),
            ],
            tree: Some(gpui::accesskit::Tree::new(root_id)),
            tree_id: gpui::accesskit::TreeId::ROOT,
            focus: search_id,
        };
        let search = &update.nodes[1].1;
        assert_eq!(search.role(), Role::TextInput);
        assert_eq!(search.label(), Some(role_label));
        assert_eq!(search.value(), Some("alpha"));
        assert_eq!(search.placeholder(), Some(placeholder));
        let selection = search.text_selection().expect("selection");
        assert_eq!(selection.anchor.character_index, 5);
        assert_eq!(selection.focus.character_index, 3);
        assert_eq!(update.nodes[2].1.value(), Some("alpha"));
        assert_eq!(update.nodes[2].1.character_lengths(), [1, 1, 1, 1, 1]);
        let live = &update.nodes[3].1;
        assert_eq!(live.role(), Role::Status);
        assert_eq!(live.live(), Some(gpui::accesskit::Live::Polite));
        assert!(live.is_live_atomic());
        assert!(live.value().unwrap().contains("共 2 项"));
        assert!(live.value().unwrap().contains("alpha.md"));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn quick_open_keeps_its_selected_row_rendered() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let root = PathBuf::from("/tmp/inkling-quick-open-a11y-test");
        cx.update_window_entity(&view, |app, window, cx| {
            app.folder = Some(root.clone());
            app.entries = ["alpha.md", "beta.md"]
                .into_iter()
                .map(|name| Entry {
                    path: root.join(name),
                    relative: name.into(),
                    is_dir: false,
                })
                .collect::<Vec<_>>()
                .into();
            app.open_quick_open(QuickMode::Files, window, cx);
        });
        settle_app(&mut cx);

        assert!(cx.debug_bounds("quick-row-0").is_some());
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.quick.selection, 0);
            assert_eq!(app.quick.rows[0].label, "alpha.md");
        });
        cx.simulate_keystrokes("down");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert_eq!(app.quick.selection, 1);
            assert_eq!(app.quick.rows[app.quick.selection].label, "beta.md");
        });
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(
                app.quick_input.read(cx).focus_handle.is_focused(window),
                "changing the active result must keep focus and IME in SearchInput"
            );
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn table_return_button_stays_inside_a_narrow_document_pane_and_closes() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(440.), px(340.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.sidebar_width = Some(164.);
            let id = app
                .new_tab(
                    None,
                    None,
                    "| A | B |\n| --- | --- |\n| one | two |\n".into(),
                    false,
                    window,
                    cx,
                )
                .unwrap();
            let index = app.tab_index(id).unwrap();
            let editor = app.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| {
                editor.set_mode(Mode::Source, window, cx);
                editor.jump_to_line(2, window, cx);
            });
            app.open_table_editor(window, cx);
        });
        settle_app(&mut cx);

        let pane = cx.debug_bounds("document-pane").expect("document pane");
        let back = cx
            .debug_bounds("table-editor-close")
            .expect("table return button");
        assert!(back.size.width > px(0.) && back.size.height > px(0.));
        assert!(back.left() >= pane.left() && back.right() <= pane.right());
        assert!(back.top() >= pane.top() && back.bottom() <= pane.bottom());
        cx.simulate_click(back.center(), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(
                app.table_view.is_none(),
                "return button closes the table view"
            );
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn tab_navigation_moves_focus_to_a_control() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let before = cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.focus_handle.focus(window, cx);
            format!("{:?}", window.focused(cx))
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("tab");
        settle_app(&mut cx);
        let after = cx.update(|window, cx| format!("{:?}", window.focused(cx)));
        assert_ne!(after, "None", "Tab reaches a focusable control");
        assert_ne!(after, before, "Tab moves focus from the app root");
    }

    #[test]
    #[cfg(debug_assertions)]
    fn quick_open_modal_traps_tab_keeps_editing_and_restores_origin() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let (quick_input, quick_panel, editor_focus, sidebar_input, sidebar_focus, root) = cx
            .update_window_entity(&view, |app, window, cx| {
                app.sidebar_visible = true;
                let root = PathBuf::from("/tmp/inkling-quick-open-focus-test");
                app.folder = Some(root.clone());
                app.entries = ["alpha.md", "alphabet.md"]
                    .into_iter()
                    .map(|name| Entry {
                        path: root.join(name),
                        relative: name.into(),
                        is_dir: false,
                    })
                    .collect::<Vec<_>>()
                    .into();
                app.new_note(window, cx);
                let editor = app.active_tab().unwrap().editor.clone();
                editor.update(cx, |editor, cx| editor.focus(window, cx));
                (
                    app.quick_input.read(cx).focus_handle(cx),
                    app.quick_focus.clone(),
                    editor.read(cx).focus_handle(cx),
                    app.sidebar_search_input.read(cx).focus_handle(cx),
                    app.sidebar_focus.clone(),
                    app.focus_handle.clone(),
                )
            });
        let quick_shortcut = if cfg!(target_os = "macos") {
            "cmd-p"
        } else {
            "ctrl-p"
        };
        cx.simulate_keystrokes(quick_shortcut);
        settle_app(&mut cx);

        let assert_quick_focus = |cx: &mut VisualTestContext| {
            cx.update(|window, _| {
                assert!(quick_input.is_focused(window));
                assert!(!quick_panel.is_focused(window));
                assert!(!editor_focus.is_focused(window));
                assert!(!sidebar_input.is_focused(window));
                assert!(!sidebar_focus.is_focused(window));
                assert!(!root.is_focused(window));
            })
        };
        assert_quick_focus(&mut cx);
        for _ in 0..4 {
            cx.simulate_keystrokes("tab");
            settle_app(&mut cx);
            assert_quick_focus(&mut cx);
        }
        for _ in 0..4 {
            cx.simulate_keystrokes("shift-tab");
            settle_app(&mut cx);
            assert_quick_focus(&mut cx);
        }

        cx.simulate_input("alpha");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let input = app.quick_input.read(cx);
            assert_eq!(input.content, "alpha");
            assert_eq!(app.quick.rows.len(), 2);
            assert_eq!(app.quick.selection, 0);
        });
        cx.simulate_keystrokes("down");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert_eq!(app.quick.selection, 1));
        cx.simulate_keystrokes("up");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| assert_eq!(app.quick.selection, 0));

        cx.update_window_entity(&view, |app, window, cx| {
            app.quick_input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "中", Some(0..1), window, cx);
                assert_eq!(input.content, "alpha中");
                assert_eq!(input.marked_range, Some(5..8));
                input.unmark_text(window, cx);
            });
        });
        assert_quick_focus(&mut cx);
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        cx.update(|window, _| assert!(editor_focus.is_focused(window)));
        view.read_with(&cx.cx, |app, _| assert!(!app.quick.visible));

        cx.update_window_entity(&view, |app, window, cx| app.focus_search(window, cx));
        cx.update(|window, _| assert!(sidebar_input.is_focused(window)));
        cx.simulate_keystrokes(quick_shortcut);
        settle_app(&mut cx);
        assert_quick_focus(&mut cx);
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        cx.update(|window, _| assert!(sidebar_input.is_focused(window)));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn command_palette_uses_the_same_search_overlay_focus_contract() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let (palette_input, editor_focus, quick_input) =
            cx.update_window_entity(&view, |app, window, cx| {
                app.new_note(window, cx);
                let editor = app.active_tab().unwrap().editor.clone();
                editor.update(cx, |editor, cx| editor.focus(window, cx));
                (
                    app.search_input.read(cx).focus_handle(cx),
                    editor.read(cx).focus_handle(cx),
                    app.quick_input.read(cx).focus_handle(cx),
                )
            });
        let palette_shortcut = if cfg!(target_os = "macos") {
            "cmd-shift-p"
        } else {
            "ctrl-shift-p"
        };
        cx.simulate_keystrokes(palette_shortcut);
        settle_app(&mut cx);
        let assert_palette_focus = |cx: &mut VisualTestContext| {
            cx.update(|window, _| {
                assert!(palette_input.is_focused(window));
                assert!(!editor_focus.is_focused(window));
            })
        };
        assert_palette_focus(&mut cx);
        for _ in 0..4 {
            cx.simulate_keystrokes("tab");
            settle_app(&mut cx);
            assert_palette_focus(&mut cx);
        }
        for _ in 0..4 {
            cx.simulate_keystrokes("shift-tab");
            settle_app(&mut cx);
            assert_palette_focus(&mut cx);
        }
        cx.simulate_input("save");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.search_input.read(cx).content, "save");
            assert!(app.palette_visible);
        });
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        cx.update(|window, _| assert!(editor_focus.is_focused(window)));
        view.read_with(&cx.cx, |app, _| assert!(!app.palette_visible));

        // Running Quick Open from the palette must carry the original return
        // focus through the overlay handoff instead of restoring to the now
        // hidden palette input.
        cx.simulate_keystrokes(palette_shortcut);
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            app.search_input
                .update(cx, |input, cx| input.set_content("", cx));
            let commands = app.palette_commands("", cx);
            app.palette_selection = commands
                .iter()
                .position(|command| *command == Command::QuickOpen)
                .expect("Quick Open command is available");
            app.run_palette_command(window, cx);
            assert!(app.quick.visible);
            assert!(!app.palette_visible);
        });
        settle_app(&mut cx);
        cx.update(|window, _| assert!(quick_input.is_focused(window)));
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        cx.update(|window, _| assert!(editor_focus.is_focused(window)));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn search_overlays_fit_short_windows_and_keep_the_selected_row_visible() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));

        for (panel_id, preferred_width, mode) in [
            ("quick-open-panel", 660., Some(QuickMode::Files)),
            ("command-palette-panel", 580., None),
        ] {
            cx.simulate_resize(size(px(1080.), px(720.)));
            cx.update_window_entity(&view, |app, window, cx| match mode {
                Some(mode) => {
                    app.open_quick_open(mode, window, cx);
                    app.quick.rows = (0..24)
                        .map(|index| QuickRow {
                            label: format!("note-{index}.md"),
                            detail: "a very long folder name with a parent directory".into(),
                            path: None,
                            line: None,
                        })
                        .collect();
                }
                None => app.toggle_command_palette(window, cx),
            });
            settle_app(&mut cx);
            let wide = cx.debug_bounds(panel_id).unwrap();
            assert_eq!(wide.size.width, px(preferred_width));
            assert_eq!(wide.center().x, px(540.));

            cx.simulate_resize(size(px(440.), px(340.)));
            settle_app(&mut cx);
            let compact = cx.debug_bounds(panel_id).unwrap();
            assert_eq!(compact.center().x, px(220.));
            assert!(compact.left() >= px(16.) && compact.right() <= px(424.));
            assert!(compact.bottom() <= px(324.), "{panel_id}: {compact:?}");

            cx.simulate_event(gpui::ScrollEvent {
                position: compact.center(),
                delta: gpui::ScrollDelta::Pixels(point(px(0.), -px(100.))),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            settle_app(&mut cx);
            cx.update_window_entity(&view, |app, _, _| {
                let scroll = if mode.is_some() {
                    &app.quick.scroll
                } else {
                    &app.palette_scroll
                };
                assert!(scroll.offset().y < px(0.), "{panel_id} can scroll by mouse");
            });

            cx.simulate_keystrokes("up");
            settle_app(&mut cx);
            cx.update_window_entity(&view, |app, _, cx| {
                let (scroll, index, expected_last) = match mode {
                    Some(_) => (
                        &app.quick.scroll,
                        app.quick.selection,
                        app.quick.rows.len() - 1,
                    ),
                    None => (
                        &app.palette_scroll,
                        app.palette_selection,
                        app.palette_commands("", cx).len() - 1,
                    ),
                };
                assert!(expected_last > 18);
                assert_eq!(index, expected_last, "Up wraps to the final result");
                let viewport = scroll.bounds();
                let selected = scroll.bounds_for_item(index).unwrap();
                let offset = scroll.offset().y;
                assert!(offset < px(0.));
                assert!(selected.top() + offset >= viewport.top());
                assert!(selected.bottom() + offset <= viewport.bottom());
            });
            cx.simulate_keystrokes("escape");
            settle_app(&mut cx);
            assert!(cx.debug_bounds(panel_id).is_none());
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    fn document_find_and_replace_controls_remain_usable_in_a_narrow_editor() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);

        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(1080.), px(720.)));
        cx.update_window_entity(&view, |app, window, cx| {
            app.sidebar_visible = true;
            app.sidebar_width = Some(200.);
            app.new_note(window, cx);
            app.set_mode(Mode::Source, window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| {
                editor.load_for_mode("needle needle".into(), Mode::Source, window, cx);
                assert!(editor.native_index_is_dirty());
            });
            app.open_find(false, window, cx);
        });
        settle_app(&mut cx);
        assert!(cx.debug_bounds("document-find-field").is_some());
        assert!(cx.debug_bounds("document-replace-field").is_none());

        cx.update_window_entity(&view, |app, window, cx| {
            app.open_find(true, window, cx);
            app.find_input
                .update(cx, |input, cx| input.set_content("needle", cx));
            app.replace_input
                .update(cx, |input, cx| input.set_content("match", cx));
            app.update_find_status(cx);
        });
        settle_app(&mut cx);
        let wide_find = cx.debug_bounds("document-find-field").unwrap();
        let wide_replace = cx.debug_bounds("document-replace-field").unwrap();
        assert_eq!(wide_find.center().y, wide_replace.center().y);
        assert_eq!(
            wide_find.center().y,
            cx.debug_bounds("find-close").unwrap().center().y
        );

        cx.simulate_resize(size(px(440.), px(340.)));
        settle_app(&mut cx);
        let bar = cx.debug_bounds("document-find-bar").unwrap();
        let document = cx.debug_bounds("document-pane").unwrap();
        assert_eq!(bar.left(), document.left());
        assert_eq!(bar.right(), document.right());
        assert_eq!(bar.size.width, px(240.));
        for id in [
            "document-find-field",
            "document-replace-field",
            "find-previous",
            "find-next",
            "replace-one",
            "replace-all",
            "find-close",
            "document-find-status",
        ] {
            let control = cx.debug_bounds(id).unwrap();
            assert!(control.size.width > px(0.) && control.size.height > px(0.));
            assert!(control.left() >= bar.left() && control.right() <= bar.right());
            assert!(control.top() >= bar.top() && control.bottom() <= bar.bottom());
        }
        let compact_find = cx.debug_bounds("document-find-field").unwrap();
        let compact_replace = cx.debug_bounds("document-replace-field").unwrap();
        assert!(compact_find.bottom() <= compact_replace.top());

        let next = cx.debug_bounds("find-next").unwrap();
        cx.simulate_click(next.center(), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert!(
                app.active_tab()
                    .unwrap()
                    .editor
                    .read(cx)
                    .current_find_match()
                    .is_some()
            );
        });

        let replace_all = cx.debug_bounds("replace-all").unwrap();
        cx.simulate_click(replace_all.center(), Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.active_tab().unwrap().text(cx), "match match");
        });

        let close = cx.debug_bounds("find-close").unwrap();
        assert_eq!(close.size, size(px(26.), px(26.)));
        cx.simulate_click(close.center(), Default::default());
        settle_app(&mut cx);
        assert!(cx.debug_bounds("document-find-bar").is_none());
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(!app.find.open);
            let editor = app.active_tab().unwrap().editor.clone();
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
            app.open_find(false, window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("tab tab tab");
        press_activation_key(&mut cx, "enter");
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(!app.find.open, "Enter on find close closes it");
            let editor = app.active_tab().unwrap().editor.clone();
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
            app.open_find(false, window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("tab tab tab");
        press_activation_key(&mut cx, "space");
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            assert!(!app.find.open, "Space on find close closes it");
            let editor = app.active_tab().unwrap().editor.clone();
            assert!(editor.read(cx).focus_handle(cx).is_focused(window));
            app.open_find(false, window, cx);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, _| {
            assert!(!app.find.open, "Escape still closes find");
        });
    }

    #[test]
    fn editor_find_wraps_both_directions_and_clears_on_query_change_or_close() {
        let _lock = app_data_dir_guard();
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, "needle 中\n\nneedle".into(), false, window, cx)
                .unwrap();
            for mode in [Mode::Rich, Mode::Source] {
                app.set_mode(mode, window, cx);
                let editor = app.active_tab().unwrap().editor.clone();
                editor.update(cx, |editor, cx| editor.jump_to_line(1, window, cx));
                app.open_find(false, window, cx);
                app.find_input
                    .update(cx, |input, cx| input.set_content("needle", cx));
                app.update_find_status(cx);
                let mut node = gpui::accesskit::Node::new(Role::Status);
                let count_status = find_live_announcement(&app.find);
                write_live_region_node(&mut node, &count_status);
                assert_eq!(node.label(), Some(count_status.as_ref()));
                assert_eq!(node.value(), Some(count_status.as_ref()));
                assert_eq!(node.live(), Some(gpui::accesskit::Live::Polite));
                assert!(node.is_live_atomic());
                app.find_previous(window, cx);
                let location_status = find_live_announcement(&app.find);
                write_live_region_node(&mut node, &location_status);
                assert_ne!(count_status, location_status);
                assert_eq!(node.label(), Some(location_status.as_ref()));
                assert_eq!(node.value(), Some(location_status.as_ref()));
                assert_eq!(editor.read(cx).current_find_match().unwrap().start, 12);
                app.find_next(window, cx);
                assert_eq!(editor.read(cx).current_find_match(), Some(&(0..6)));
                app.find_input
                    .update(cx, |input, cx| input.set_content("missing", cx));
                app.update_find_status(cx);
                assert_eq!(editor.read(cx).current_find_match(), None);
                app.find_input
                    .update(cx, |input, cx| input.set_content("needle", cx));
                app.find_next(window, cx);
                assert!(editor.read(cx).current_find_match().is_some());
                app.close_find(window, cx);
                assert_eq!(editor.read(cx).current_find_match(), None);
            }
        });
    }

    #[test]
    fn reading_find_scrolls_the_rendered_match_and_cannot_replace_it() {
        let _lock = app_data_dir_guard();
        let mut test_app = TestAppContext::single();
        test_app.update(bind_keys);
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(size(px(740.), px(400.)));
        let source = format!(
            "{}\n\nRendered **搜索** item.\n\n```text\n搜索 inside code\n```\n",
            "paragraph\n\n".repeat(120)
        );
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, source.clone(), false, window, cx)
                .unwrap();
            app.set_mode(Mode::Reading, window, cx);
            app.open_find(true, window, cx);
            assert!(!app.find.replace_open);
            app.find_input
                .update(cx, |input, cx| input.set_content("搜索", cx));
            app.replace_input
                .update(cx, |input, cx| input.set_content("never", cx));
            app.update_find_status(cx);
            app.replace_current(window, cx);
            app.replace_all(window, cx);
            assert_eq!(app.active_tab().unwrap().text(cx), source);
        });
        settle_app(&mut cx);
        cx.simulate_keystrokes("enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(
                app.find_reader(cx)
                    .unwrap()
                    .read(cx)
                    .active_visible_find_row(),
                Some(120)
            );
        });
        cx.simulate_keystrokes("shift-enter");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(
                app.find_reader(cx)
                    .unwrap()
                    .read(cx)
                    .active_visible_find_row(),
                Some(121)
            );
        });
        cx.simulate_keystrokes("escape");
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert!(!app.find.open);
            assert_eq!(
                app.find_reader(cx)
                    .unwrap()
                    .read(cx)
                    .active_visible_find_row(),
                None
            );
        });
    }

    #[test]
    fn command_palette_only_exposes_table_operations_inside_a_table() {
        let _lock = app_data_dir_guard();
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let editor = cx.update_window_entity(&view, |app, window, cx| {
            app.new_note(window, cx);
            let editor = app.active_tab().unwrap().editor.clone();
            editor.update(cx, |editor, cx| {
                editor.load(
                    "lead\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n".into(),
                    window,
                    cx,
                );
            });
            editor
        });
        view.read_with(&cx.cx, |app, cx| {
            assert!(
                !app.palette_commands("表格", cx)
                    .contains(&Command::TableInsertRow)
            );
        });
        cx.update_window_entity(&view, |_, window, cx| {
            editor.update(cx, |editor, cx| editor.jump_to_line(3, window, cx));
        });
        view.read_with(&cx.cx, |app, cx| {
            assert!(
                app.palette_commands("表格", cx)
                    .contains(&Command::TableInsertRow)
            );
        });
    }

    #[test]
    fn save_copy_and_path_prompts_retain_supported_extensions() {
        assert_eq!(retained_extension(Some(Path::new("note.txt"))), "txt");
        assert_eq!(retained_extension(Some(Path::new("说明.TEXT"))), "TEXT");
        assert_eq!(
            retained_extension(Some(Path::new("note.markdown"))),
            "markdown"
        );
        assert_eq!(retained_extension(None), "md");
        assert_eq!(
            suggested_copy_name(Some(Path::new("/notes/记录.text"))),
            "记录-副本.text"
        );
        assert_eq!(suggested_copy_name(None), "新笔记.md");
    }

    #[test]
    fn heading_outline_keeps_explicit_anchor_ids_out_of_display_text() {
        let headings = parse_headings("# Intro {#start}\n\n## Details\n");
        assert_eq!(headings.len(), 2);
        assert_eq!(headings[0].text, "Intro");
        assert_eq!(headings[0].id.as_deref(), Some("start"));
        assert_eq!(headings[1].text, "Details");
        assert_eq!(headings[1].id, None);
    }

    #[test]
    fn quick_open_outline_reader_and_html_share_rendered_heading_anchors() {
        let text = concat!(
            "---\ntitle: Anchors\n---\n\n",
            "# **v1.2** 发布\n\n",
            "# v1.2 发布\n\n",
            "# Original {#v1-2-发布}\n\n",
            "# Explicit {#Custom-ID}\n\n",
            "**第一部分**、概述\n-\n\n",
            "```md\n# Hidden\n```\n",
        );
        let expected = [
            ("v1.2 发布", "v1-2-发布-2", 5),
            ("v1.2 发布", "v1-2-发布-3", 7),
            ("Original", "v1-2-发布", 9),
            ("Explicit", "Custom-ID", 11),
            ("第一部分、概述", "第一部分-概述", 13),
        ];
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("anchors.html");
        let _env_lock = app_data_dir_guard();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore_env = RestoreAppDataDir(previous);
        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(None, None, text.to_owned(), false, window, cx);
            app.open_quick_open(QuickMode::Files, window, cx);
            app.quick_input
                .update(cx, |input, cx| input.set_content("#", cx));
            app.request_quick_anchor_outline(window, cx);
            app.refresh_quick_rows(cx);
            assert!(app.quick.rows.is_empty());
            assert!(app.quick.anchor_loading);
            assert_eq!(
                quick_live_announcement(&app.quick, "#").as_ref(),
                tr!("正在搜索…", "Searching…")
            );
            app.run_quick_selection(window, cx);
            assert!(app.quick.visible);
        });
        cx.run_until_parked();
        let snapshot = cx.update_window_entity(&view, |app, window, cx| {
            assert!(!app.quick.anchor_loading);
            assert_eq!(app.quick.rows.len(), expected.len());
            for (row, (label, anchor, line)) in app.quick.rows.iter().zip(expected) {
                assert_eq!(row.label, label);
                assert_eq!(row.line, Some(line));
                assert!(row.detail.starts_with(&format!("#{anchor} ·")), "{row:?}");
            }
            app.close_quick_open(window, cx);
            app.set_mode(Mode::Reading, window, cx);
            let reader = app.reader.as_ref().unwrap().entity.read(cx);
            for (_, anchor, line) in expected {
                assert_eq!(reader.anchor_line(anchor), Some(line - 1));
            }
            assert_eq!(reader.anchor_line("#v1-2-%E5%8F%91%E5%B8%83-2"), Some(4));
            reader.semantic_snapshot().clone()
        });
        crate::rendering::export_semantic(
            &snapshot,
            None,
            &output,
            crate::rendering::ExportFormat::Html,
        )
        .unwrap();
        let html = fs::read_to_string(&output).unwrap();
        for (_, anchor, line) in expected {
            assert_eq!(find_semantic_heading(&snapshot, anchor), Some(line));
            assert_eq!(html.matches(&format!("id=\"{anchor}\"")).count(), 1);
        }
        let error = crate::rendering::export_semantic(
            &snapshot,
            None,
            &output,
            crate::rendering::ExportFormat::Html,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&output).unwrap(), html);
    }

    #[test]
    fn outline_handles_front_matter_fences_and_setext_headings() {
        let text = "---\ntitle: Demo\n---\n\nSetext one\n==========\n\n```\n# not a heading\n```\n\n  ## ATX 标题 {#atx}\n\nSetext two\n---\nbody\n";
        let headings = parse_headings(text);
        assert_eq!(headings.len(), 3);
        assert_eq!(
            headings
                .iter()
                .map(|heading| (heading.level, heading.text.as_str(), heading.line))
                .collect::<Vec<_>>(),
            vec![
                (1, "Setext one", 5),
                (2, "ATX 标题", 12),
                (2, "Setext two", 14),
            ]
        );
        assert_eq!(headings[1].id.as_deref(), Some("atx"));
        let bom_heading = parse_headings("\u{feff}# BOM 标题\n");
        assert_eq!(bom_heading.len(), 1);
        assert_eq!(bom_heading[0].text, "BOM 标题");
    }

    #[test]
    fn stale_image_imports_do_not_use_an_inactive_selection() {
        let text = "中文 note";
        assert_eq!(
            image_insertion_range(text, &(7..7), None, true).unwrap(),
            7..7
        );
        assert_eq!(
            image_insertion_range(text, &(0..0), Some(7..7), false).unwrap(),
            7..7
        );
        assert!(image_insertion_range(text, &(0..0), None, false).is_err());
        assert_eq!(
            image_insertion_range(text, &(1..4), None, true).unwrap(),
            0..3,
            "a stale non-boundary range is repaired instead of panicking"
        );
    }

    #[test]
    fn image_drop_position_snaps_to_complete_markdown_blocks() {
        let text = "前言\n续行\n\n> 引用一\n> 引用二\n\n```rs\nfn main() {}\n```\n\n| A |\n| --- |\n| B |\n\n- 甲\n- 乙\n\n结尾\n";
        let blocks = crate::editor::BlockIndex::new(text);
        for needle in ["续行", "引用二", "fn main", "| B |", "- 乙"] {
            let byte = text.find(needle).unwrap();
            let line = text[..byte].bytes().filter(|byte| *byte == b'\n').count();
            let root = blocks.root_at_line(line).unwrap();
            let range = image_drop_insertion_range(text, line);
            assert_eq!(
                range,
                root.source_range.end..root.source_range.end,
                "{needle}"
            );
            assert!(text.is_char_boundary(range.start));
        }

        let paragraph_line = text[..text.find("续行").unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let paragraph = blocks.root_at_line(paragraph_line).unwrap();
        let paragraph_drop = image_drop_insertion_range(text, paragraph_line);
        assert_eq!(&text[paragraph.source_range.clone()], "前言\n续行\n");
        assert_eq!(paragraph_drop.start, paragraph.source_range.end);
        assert!(!text[..paragraph_drop.start].ends_with("前言\n"));

        let blank_line = text[..text.find("> 引用一").unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            - 1;
        let blank_drop = image_drop_insertion_range(text, blank_line);
        assert!(text.is_char_boundary(blank_drop.start));
        assert_eq!(blank_drop.start, blocks.line_source_range(blank_line).end);
    }

    fn image_block_texts(source: &str) -> Vec<String> {
        let index = crate::editor::BlockIndex::new(source);
        index
            .blocks()
            .iter()
            .filter(|block| block.kind == crate::editor::BlockKind::Image)
            .map(|block| source[block.source_range.clone()].trim_end().to_owned())
            .collect()
    }

    fn splice(text: &str, range: Range<usize>, replacement: &str) -> String {
        let mut output = text.to_owned();
        output.replace_range(range, replacement);
        output
    }

    #[test]
    fn explicit_image_insertion_creates_separate_standalone_blocks() {
        let text = "相邻正文";
        let links = [
            "![第一张](assets/one.png)".to_owned(),
            "![第二张](assets/two.png)".to_owned(),
        ];
        let range = text.len()..text.len();
        let replacement = image_insertion_replacement(text, &range, &links);
        assert_eq!(
            replacement,
            "\n\n![第一张](assets/one.png)\n\n![第二张](assets/two.png)"
        );

        let edited = splice(text, range, &replacement);
        assert_eq!(
            edited,
            "相邻正文\n\n![第一张](assets/one.png)\n\n![第二张](assets/two.png)"
        );
        assert_eq!(
            image_block_texts(&edited),
            links.iter().map(|link| link.as_str()).collect::<Vec<_>>()
        );
        let index = crate::editor::BlockIndex::new(&edited);
        assert_eq!(
            index.root_at_line(0).unwrap().kind,
            crate::editor::BlockKind::Paragraph
        );
        assert_eq!(
            index.root_at_line(2).unwrap().kind,
            crate::editor::BlockKind::Image
        );
        assert_eq!(
            index.root_at_line(4).unwrap().kind,
            crate::editor::BlockKind::Image
        );
    }

    #[test]
    fn image_insertion_reuses_an_existing_blank_line_only_when_needed() {
        let text = "before\n\nafter";
        let links = ["![图](assets/p.png)".to_owned()];
        let range = 7..7;
        let replacement = image_insertion_replacement(text, &range, &links);
        assert_eq!(replacement, "\n![图](assets/p.png)\n");

        let edited = splice(text, range, &replacement);
        assert_eq!(edited, "before\n\n![图](assets/p.png)\n\nafter");
        assert!(!edited.contains("\n\n\n"));
        assert_eq!(image_block_texts(&edited), vec!["![图](assets/p.png)"]);

        let selected = "before\nselected\nafter";
        let range = 7..15;
        let replacement = image_insertion_replacement(selected, &range, &links);
        assert_eq!(replacement, "\n![图](assets/p.png)\n");
        let edited = splice(selected, range, &replacement);
        assert_eq!(edited, "before\n\n![图](assets/p.png)\n\nafter");
        assert_eq!(image_block_texts(&edited), vec!["![图](assets/p.png)"]);
    }

    #[test]
    fn image_insertion_at_document_edges_and_crlf_stays_minimal() {
        let links = ["![edge](assets/e.png)".to_owned()];
        assert_eq!(
            image_insertion_replacement("", &(0..0), &links),
            "![edge](assets/e.png)"
        );
        assert_eq!(
            image_insertion_replacement("正文\n", &(7..7), &links),
            "\n![edge](assets/e.png)"
        );
        assert_eq!(
            image_insertion_replacement("正文\r\n", &(8..8), &links),
            "\r\n![edge](assets/e.png)"
        );
        assert_eq!(
            image_insertion_replacement("正文\n\n", &(8..8), &links),
            "![edge](assets/e.png)"
        );
    }

    #[test]
    fn regular_markdown_links_to_images_never_become_image_blocks() {
        let source = "[测试图片](/absolute/path/截图.png)\n";
        assert_eq!(image_block_texts(source), Vec::<String>::new());
        let index = crate::editor::BlockIndex::new(source);
        assert_eq!(
            index.root_at_line(0).unwrap().kind,
            crate::editor::BlockKind::Paragraph
        );
    }

    #[test]
    fn editor_open_supports_markdown_and_plain_text_and_labels_unsupported_formats() {
        for path in [
            "notes/a.md",
            "notes/A.MARKDOWN",
            "notes/深.Mkd",
            "notes/a.txt",
        ] {
            assert!(
                editor_document_path(path.into()).is_ok(),
                "{path} must open"
            );
        }
        for path in [
            "notes/图片.PNG",
            "notes/README",
            "notes/样例.docx",
            "notes/a.json",
        ] {
            assert!(
                editor_document_path(path.into()).is_err(),
                "{path} must stay on the read-only page"
            );
        }
        assert_eq!(unsupported_format_label(Path::new("x/photo.png")), "PNG");
        assert_eq!(unsupported_format_label(Path::new("x/README")), "无扩展名");
    }

    #[test]
    fn quick_anchor_and_image_drop_helpers_are_bounded_and_local() {
        assert!(fuzzy_contains("rdme", "README.md"));
        assert!(fuzzy_contains("中文", "我的 中文 笔记.md"));
        assert!(!fuzzy_contains("xyz", "README.md"));
        assert!(is_image_path(Path::new("截图.PNG")));
        assert!(!is_image_path(Path::new("note.md")));
    }

    #[test]
    fn reading_task_events_require_the_rendered_line_and_state() {
        let text = "- [ ] todo\n- [x] done\n";
        let first = text.find('[').unwrap() + 1;
        let second = text.rfind('[').unwrap() + 1;
        let first_line = text.lines().next().unwrap();
        let second_line = text.lines().nth(1).unwrap();
        assert_eq!(
            validated_task_edit(text, first, false, first_line),
            Some((first..first + 1, "x"))
        );
        assert_eq!(
            validated_task_edit(text, second, true, second_line),
            Some((second..second + 1, " "))
        );
        assert!(validated_task_edit(text, first, true, first_line).is_none());
        assert!(validated_task_edit(text, first, false, "- [ ] changed").is_none());
        assert!(validated_task_edit(text, text.len() + 1, false, first_line).is_none());
    }

    #[test]
    fn reading_heading_click_toggles_the_section_and_preserves_source() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe {
            std::env::set_var("INKLING_DATA_DIR", data_dir.path());
        }
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let source = concat!(
            "---\ntitle: Example\n---\n\n",
            "## **Section** *one*\n\n",
            "Body of the section.\n\n",
            "### Nested title\n\nNested body.\n\n",
            "## Next section\n\nStill visible.\n"
        );
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        let (tab_id, editor) = cx.update_window_entity(&view, |app, window, cx| {
            let tab_id = app
                .new_tab(None, None, source.to_owned(), false, window, cx)
                .expect("new Markdown tab");
            app.set_mode(Mode::Reading, window, cx);
            (tab_id, app.active_tab().unwrap().editor.clone())
        });
        settle_app(&mut cx);
        let reader = view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.active_tab().unwrap().id, tab_id);
            app.find_reader(cx)
                .expect("background publication installed the current Reader")
        });
        let visible = |cx: &VisualTestContext, line| {
            reader.read_with(&cx.cx, |reader, _| {
                (0..reader.row_count()).any(|row| reader.source_line(row) == Some(line))
            })
        };
        let heading_line = 4;
        let nested_line = 8;
        let editor_selection_before =
            editor.read_with(&cx.cx, |editor, _| editor.mode_entry_selection());
        let click_heading = |cx: &mut VisualTestContext| {
            let point = reader.read_with(&cx.cx, |reader, _| {
                reader
                    .heading_click_point(heading_line)
                    .expect("visible interactive heading")
            });
            cx.simulate_click(point, Default::default());
            settle_app(cx);
        };
        assert!(visible(&cx, nested_line));
        click_heading(&mut cx);
        assert!(!visible(&cx, nested_line));
        assert!(visible(&cx, 12));
        editor.read_with(&cx.cx, |editor, app| {
            assert!(editor.heading_folded(heading_line));
            assert_eq!(editor.text(app), source);
            assert_eq!(editor.mode_entry_selection(), editor_selection_before);
        });
        cx.update_window_entity(&view, |_app, window, cx| {
            editor.read_with(cx, |editor, app| {
                assert!(!editor.focus_handle(app).is_focused(window));
                assert!(!editor.caret_blink_visible());
            });
        });
        click_heading(&mut cx);
        assert!(visible(&cx, nested_line));
        editor.read_with(&cx.cx, |editor, app| {
            assert!(!editor.heading_folded(heading_line));
            assert_eq!(editor.text(app), source);
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn pending_reading_keeps_task_edits_and_tab_switches_with_their_documents() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        let first_id = cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(None, None, "- [ ] Alpha\n".into(), false, window, cx)
                .unwrap();
            app.set_mode(Mode::Reading, window, cx);
            assert!(app.find_reader(cx).is_none());
            id
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert!(cx.debug_bounds("reader-pending").is_some());
        assert!(cx.debug_bounds("reader-task-0").is_none());

        settle_app(&mut cx);
        let point = cx
            .debug_bounds("reader-task-0")
            .expect("the published Reader paints Alpha's task")
            .center();
        cx.simulate_click(point, Default::default());
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(
                app.active_tab().unwrap().persistable_text(cx),
                "- [x] Alpha\n"
            );
            assert_eq!(
                app.find_reader(cx).unwrap().read(cx).source(),
                "- [x] Alpha\n"
            );
        });

        let second_id = cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(None, None, "- [ ] Beta\n".into(), false, window, cx)
                .unwrap();
            app.set_mode(Mode::Reading, window, cx);
            assert!(
                app.find_reader(cx).is_none(),
                "Alpha's task must not be active in Beta"
            );
            app.activate_tab(app.tab_index(first_id).unwrap(), window, cx);
            id
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.active_tab().unwrap().id, first_id);
            assert_eq!(
                app.find_reader(cx).unwrap().read(cx).source(),
                "- [x] Alpha\n"
            );
        });
        cx.update_window_entity(&view, |app, window, cx| {
            app.activate_tab(app.tab_index(second_id).unwrap(), window, cx);
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            assert_eq!(app.active_tab().unwrap().id, second_id);
            assert_eq!(
                app.find_reader(cx).unwrap().read(cx).source(),
                "- [ ] Beta\n"
            );
        });
    }

    #[test]
    fn cold_reading_replays_the_latest_explicit_line_after_publishing() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let path = data_dir.path().join("links.md");
        fs::write(
            &path,
            "# Start\n\nFirst.\n\n# Earlier\n\nSecond.\n\n# Latest\n",
        )
        .unwrap();
        let (document, text) = Document::open(&path).unwrap();
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        let id = cx.update_window_entity(&view, |app, window, cx| {
            let id = app
                .new_tab(Some(document), None, text, false, window, cx)
                .unwrap();
            app.set_mode(Mode::Reading, window, cx);
            assert!(app.find_reader(cx).is_none());
            app.open_path(path.clone(), Some(5), window, cx);
            app.open_path(path.clone(), Some(9), window, cx);
            assert!(
                app.find_reader(cx).is_none(),
                "both line requests started cold"
            );
            id
        });
        settle_app(&mut cx);
        view.read_with(&cx.cx, |app, cx| {
            let tab = app.active_tab().unwrap();
            assert_eq!(tab.id, id);
            assert!(tab.reader_pending_jump.is_none());
            let reader = app.find_reader(cx).unwrap();
            let reader = reader.read(cx);
            assert_eq!(
                reader
                    .current_anchor_row()
                    .and_then(|row| reader.source_line(row)),
                Some(8)
            );
        });
    }

    #[test]
    fn cold_reading_find_waits_then_counts_the_latest_query_without_stepping_old_rows() {
        let _env_lock = app_data_dir_guard();
        let data_dir = tempfile::tempdir().unwrap();
        let previous_data_dir = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", data_dir.path()) };
        let _restore_env = RestoreAppDataDir(previous_data_dir);
        let mut test_app = TestAppContext::single();
        let (view, mut cx) = test_app.add_window_view(|window, cx| Inkling::new(window, cx));
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(
                None,
                None,
                "goal in the old document\n".into(),
                false,
                window,
                cx,
            );
            app.set_mode(Mode::Reading, window, cx);
        });
        settle_app(&mut cx);
        let old = view.read_with(&cx.cx, |app, cx| app.find_reader(cx).unwrap());
        cx.update_window_entity(&view, |app, window, cx| {
            app.new_tab(
                None,
                None,
                "# New\n\ngoal in this document\n".into(),
                false,
                window,
                cx,
            );
            app.set_mode(Mode::Reading, window, cx);
            assert!(app.find_reader(cx).is_none());
            app.open_find(false, window, cx);
            for query in ["missing", "goal"] {
                app.find_input
                    .update(cx, |input, cx| input.set_content(query, cx));
                app.update_find_status(cx);
                assert_eq!(
                    app.find.status.as_deref(),
                    Some(tr!("正在查找…", "Finding…"))
                );
            }
            app.find_next(window, cx);
            assert_eq!(
                app.find.status.as_deref(),
                Some(tr!("正在查找…", "Finding…"))
            );
            assert_eq!(old.read(cx).active_visible_find_row(), None);
        });
        settle_app(&mut cx);
        cx.update_window_entity(&view, |app, window, cx| {
            let reader = app.find_reader(cx).unwrap();
            assert_eq!(reader.read(cx).source(), "# New\n\ngoal in this document\n");
            assert_eq!(app.find.status.as_deref(), Some(tr!("1 处匹配", "1 match")));
            app.find_next(window, cx);
            assert_eq!(reader.read(cx).active_visible_find_row(), Some(1));
        });
    }

    #[test]
    fn external_link_helpers_accept_web_and_mail_schemes_only() {
        assert_eq!(
            normalized_external_url("https://example.com/a").unwrap(),
            "https://example.com/a"
        );
        assert_eq!(
            normalized_external_url("//example.com/a").unwrap(),
            "https://example.com/a"
        );
        assert!(normalized_external_url("mailto:a@example.com").is_ok());
        assert!(normalized_external_url("javascript:alert(1)").is_err());
        assert!(normalized_external_url("file:///tmp/x").is_err());
    }

    #[test]
    fn stale_table_patch_is_rejected_without_mutating_source() {
        let original = "before\n\n| H |\n| --- |\n| old |\n\nafter\n";
        let base_offset = find_table(original, original.find("H").unwrap())
            .unwrap()
            .range
            .start;
        let table = &original[find_table(original, base_offset).unwrap().range];
        let offset = original.find("old").unwrap();
        let mut patch = patch_for(
            original,
            offset,
            TableOp::SetCell {
                row: 1,
                column: 0,
                text: "new".into(),
            },
        );
        patch.expected = "different".into();
        assert!(checked_table_patch(original, base_offset, table, &patch).is_err());
        assert_eq!(original, "before\n\n| H |\n| --- |\n| old |\n\nafter\n");
    }

    #[test]
    fn image_cleanup_retries_after_imports_settle_without_real_trash() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let root = temp.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let sidecar = root.join("note.assets");
        fs::create_dir(&sidecar).unwrap();
        let asset = sidecar.join("photo.png");
        fs::write(&note, "").unwrap();
        fs::write(&asset, b"image bytes").unwrap();
        let trash = root.join("fake-trash");
        fs::create_dir(&trash).unwrap();
        let moved = Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(Inkling::new);
        let moved_once = moved.clone();
        let trash_once = trash.clone();
        let note_once = note.clone();
        let asset_once = asset.clone();
        cx.update_window_entity(&view, move |app, window, cx| {
            let (document, text) = Document::open(&note_once).unwrap();
            let id = app
                .new_tab(
                    Some(document),
                    Some(note_once.clone()),
                    text,
                    false,
                    window,
                    cx,
                )
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.tabs[index].revision = 1;
            app.tabs[index].committed_disk_revision = 1;
            app.queue_image_deletion(index, "note.assets/photo.png", cx);
            let plan = app.image_deletion_plan(index).expect("candidate snapshot");
            let scan = plan.scan("");
            // A durable save completes while an import is still running:
            // cleanup must wait instead of dropping the candidate.
            app.image_imports_inflight = 1;
            app.finish_image_deletions_with(index, 1, scan, window, cx, |path| {
                let destination = trash_once.join(path.file_name().unwrap());
                fs::rename(path, &destination)?;
                moved_once.borrow_mut().push(destination);
                Ok(())
            });
            assert!(asset_once.is_file());
            assert!(moved_once.borrow().is_empty());
            assert!(app.retry_image_deletion_plans().is_empty());
        });
        let moved_retry = moved.clone();
        let trash_retry = trash.clone();
        cx.update_window_entity(&view, move |app, window, cx| {
            app.image_imports_inflight = 0;
            let (id, plan) = app
                .retry_image_deletion_plans()
                .into_iter()
                .next()
                .expect("import completion enables the retry");
            let index = app.tab_index(id).unwrap();
            let scan = plan.scan_disk();
            app.finish_image_deletions_with(index, 1, scan, window, cx, |path| {
                let destination = trash_retry.join(path.file_name().unwrap());
                fs::rename(path, &destination)?;
                moved_retry.borrow_mut().push(destination);
                Ok(())
            });
        });
        assert!(!asset.exists());
        assert_eq!(moved.borrow().len(), 1);
        view.read_with(&cx.cx, |app, _| {
            assert!(
                app.tabs
                    .iter()
                    .all(|tab| tab.image_deletions.pending_for(&note).is_empty())
            );
        });
    }

    #[test]
    fn force_save_as_leaves_the_previous_image_base_alone() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let root = temp.path().canonicalize().unwrap();
        let note = root.join("old.md");
        let sidecar = root.join("old.assets");
        fs::create_dir(&sidecar).unwrap();
        let asset = sidecar.join("photo.png");
        fs::write(&note, "").unwrap();
        fs::write(&asset, b"image bytes").unwrap();
        let destination = root.join("saved-as.md");
        fs::write(&destination, "keep\n").unwrap();

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, window, cx| {
            let (document, text) = Document::open(&note).unwrap();
            let id = app
                .new_tab(Some(document), Some(note.clone()), text, false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.tabs[index].revision = 1;
            app.tabs[index].committed_disk_revision = 1;
            app.tabs[index].force_save_as = true;
            app.queue_image_deletion(index, "old.assets/photo.png", cx);
            assert!(app.image_deletion_plan(index).is_none());

            let scan = super::image_delete::ImageCleanupPlan {
                note: note.clone(),
                root: app.folder.clone(),
                candidates: app.tabs[index].image_deletions.pending_for(&note),
            }
            .scan("");
            app.finish_image_deletions_with(index, 1, scan, window, cx, |path| {
                fs::rename(path, root.join("wrong.png"))
            });
            assert!(asset.is_file());
            assert!(app.retry_image_deletion_plans().is_empty());

            // The current Force Save As path must still refuse to replace an
            // existing file; the old base's image remains with the old note.
            let (document, _) = Document::open(&destination).unwrap();
            let error = match Document::save_as(&destination, "replacement\n", document.format) {
                Ok(_) => panic!("Save As stays no-clobber"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read_to_string(&destination).unwrap(), "keep\n");
            app.tabs[index].force_save_as = false;
            app.tabs[index].document = Some(Document::open(&destination).unwrap().0);
            app.retain_image_deletion_base(index);
            assert!(
                app.tabs[index]
                    .image_deletions
                    .pending_for(&note)
                    .is_empty()
            );
            assert!(app.retry_image_deletion_plans().is_empty());
            assert!(asset.is_file());
        });
    }

    #[test]
    fn uncertain_save_revokes_durable_image_proof_until_a_later_durable_save() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let root = temp.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let sidecar = root.join("note.assets");
        fs::create_dir(&sidecar).unwrap();
        let asset = sidecar.join("photo.png");
        fs::write(&note, "").unwrap();
        fs::write(&asset, b"image bytes").unwrap();
        let trash = root.join("fake-trash");
        fs::create_dir(&trash).unwrap();

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, window, cx| {
            let (document, text) = Document::open(&note).unwrap();
            let id = app
                .new_tab(Some(document), Some(note.clone()), text, false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.tabs[index].revision = 1;
            app.tabs[index].committed_disk_revision = 1;
            app.queue_image_deletion(index, "note.assets/photo.png", cx);

            let plan = app.image_deletion_plan(index).expect("candidate snapshot");
            app.image_imports_inflight = 1;
            app.finish_image_deletions_with(index, 1, plan.scan(""), window, cx, |_| {
                panic!("a durable save must wait while an import is running")
            });
            assert!(asset.is_file());

            app.image_imports_inflight = 0;
            assert!(
                !app.retry_image_deletion_plans().is_empty(),
                "the durable save leaves a safe retry"
            );

            // An uncertain save commits revision 2 but cannot prove the
            // directory entry durable. Its completion keeps the candidate
            // pending while revoking the old retry proof.
            app.tabs[index].committed_disk_revision = 2;
            app.tabs[index].image_deletions.invalidate_durable(&note);
            app.retain_image_deletion_base(index);
            assert!(
                app.tabs[index]
                    .image_deletions
                    .pending_for(&note)
                    .contains(&asset),
                "the uncertain save preserves the pending candidate"
            );
            assert!(
                app.retry_image_deletion_plans().is_empty(),
                "an uncertain save cannot authorize a retry"
            );

            // A retry plan bound to revision 1 can still complete after the
            // uncertain save. It must not recreate durable proof.
            let stale_scan = super::image_delete::ImageCleanupPlan {
                note: note.clone(),
                root: app.folder.clone(),
                candidates: app.tabs[index].image_deletions.pending_for(&note),
            }
            .scan("");
            app.finish_image_deletions_with(index, 1, stale_scan, window, cx, |_| {
                panic!("a stale scan must not recycle after an uncertain save")
            });
            assert!(app.retry_image_deletion_plans().is_empty());
            assert!(asset.is_file());

            // A later durable save proves the snapshot again and may recycle.
            let plan = app.image_deletion_plan(index).expect("candidate snapshot");
            app.finish_image_deletions_with(index, 2, plan.scan(""), window, cx, |path| {
                fs::rename(path, trash.join(path.file_name().unwrap()))
            });
            assert!(!asset.exists());
            assert!(
                app.tabs[index]
                    .image_deletions
                    .pending_for(&note)
                    .is_empty()
            );
        });
    }

    #[test]
    fn pre_commit_save_error_still_recognizes_an_external_conflict() {
        let _lock = app_data_dir_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("INKLING_DATA_DIR");
        unsafe { std::env::set_var("INKLING_DATA_DIR", temp.path().join("state")) };
        let _restore = RestoreAppDataDir(previous);
        let root = temp.path().canonicalize().unwrap();
        let note = root.join("conflict.md");
        fs::write(&note, "base\n").unwrap();

        let mut test_app = TestAppContext::single();
        let (view, cx) = test_app.add_window_view(Inkling::new);
        cx.update_window_entity(&view, |app, window, cx| {
            let (document, text) = Document::open(&note).unwrap();
            let id = app
                .new_tab(Some(document), Some(note.clone()), text, false, window, cx)
                .unwrap();
            let index = app.tab_index(id).unwrap();
            app.tabs[index].revision = 1;
            app.tabs[index].committed_disk_revision = 1;
            app.tabs[index].editor.update(cx, |editor, cx| {
                editor.load("local\n".into(), window, cx);
            });
            app.mark_tab_changed(index, window, cx);
            fs::write(&note, "external\n").unwrap();
            // Keep the tab inactive so the completion records the conflict
            // without opening its resolution prompt during this test.
            app.active = None;
            app.start_save(id, false, None, window, cx);
        });
        cx.run_until_parked();
        view.read_with(&cx.cx, |app, _| {
            let tab = app
                .tabs
                .iter()
                .find(|tab| tab.path() == Some(note.as_path()))
                .expect("the saved note remains open");
            assert!(tab.external_changed, "the pre-commit error is a conflict");
            assert!(tab.write_blocked);
            assert!(!tab.saving);
        });
        assert_eq!(fs::read_to_string(&note).unwrap(), "external\n");
    }
}
