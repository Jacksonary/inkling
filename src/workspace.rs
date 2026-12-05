//! Filesystem-facing workspace support.
//!
//! `scan` and `search` perform blocking filesystem work. Callers should run them
//! on a background executor. All traversal is bounded and never follows
//! symlinks or hidden entries.

mod recycle;

use std::{
    cmp::{Ordering as CmpOrdering, Reverse},
    collections::{BinaryHeap, HashSet},
    env,
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{document::Format, durability::sync_directory};

pub fn recycle_action_label() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("移到废纸篓…", "Move to Trash…")
    } else {
        tr!("移到回收站…", "Move to Recycle Bin…")
    }
}

pub fn recycle_confirm_label() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("移到废纸篓", "Move to Trash")
    } else {
        tr!("移到回收站", "Move to Recycle Bin")
    }
}

pub fn recycle_destination() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!("废纸篓", "Trash")
    } else {
        tr!("回收站", "Recycle Bin")
    }
}

const MAX_SCAN_ENTRIES: usize = 50_000;
const MAX_SCAN_DEPTH: usize = 64;
const MAX_SEARCH_FILES: usize = 20_000;
const MAX_SEARCH_RESULTS: usize = 20_000;
const MAX_SEARCH_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PREVIEW_CHARS: usize = 240;
const MAX_STORED_PATH_BYTES: usize = 64 * 1024;
const MAX_SESSION_RECENT: usize = 100;
const MAX_RECENT_WORKSPACES: usize = 10;
const MAX_SESSION_OPEN_FILES: usize = 100;
const MAX_QUICK_OPEN_RESULTS: usize = 5_000;
const MAX_RECOVERY_DOCUMENTS: usize = 100;
const MAX_RECOVERY_BYTES: usize = 64 * 1024 * 1024;
const MAX_SEARCH_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const SEARCH_TIME_BUDGET: Duration = Duration::from_secs(3);
const MAX_ACTION_DEPTH: usize = 64;
const DATA_DIR_ENV: &str = "INKLING_DATA_DIR";
const RESERVED_DIR: &str = ".inkling";
const SESSION_FILE: &str = "session.recover";
const RECENT_WORKSPACES_FILE: &str = "workspaces.recent";
const PREFERENCES_FILE: &str = "preferences.config";
const RECOVERY_FILE: &str = "recovery.recover";
const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
const MAX_PREFERENCES_BYTES: usize = 1024;
const SESSION_FORMAT_PREFIX: &[u8] = b"\0inkling-session";
// v1 and v2 predate the current window-posture payload. They remain readable
// so an installed session can be restored and upgraded by the next normal v3
// write. Unknown later versions stay unsupported and are never overwritten.
const SESSION_VERSION_V1: u8 = 1;
const SESSION_VERSION_V2: u8 = 2;
const SESSION_VERSION: u8 = 3;
const SESSION_MAGIC_V1: &[u8] = b"\0inkling-session\x01";
const SESSION_MAGIC_V2: &[u8] = b"\0inkling-session\x02";
const SESSION_MAGIC: &[u8] = b"\0inkling-session\x03";
const RECENT_WORKSPACES_MAGIC: &[u8] = b"\0inkling-workspaces\x01";
const PREFERENCES_FORMAT_PREFIX: &[u8] = b"\0inkling-preferences";
const PREFERENCES_VERSION: u8 = 2;
const PREFERENCES_MAGIC: &[u8] = b"\0inkling-preferences\x02";
const RECOVERY_MAGIC: &[u8] = b"\0inkling-recovery\x02";
static NEXT_UNIQUE: AtomicU64 = AtomicU64::new(0);
static STATE_WRITE_LOCK: Mutex<()> = Mutex::new(());
static RUNTIME_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub path: PathBuf,
    pub line: usize,
    pub preview: String,
}

/// One ranked workspace quick-open candidate. Highlight offsets index
/// `entry.relative` as UTF-8 bytes after path separators are normalized to `/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickOpenMatch {
    pub entry: Entry,
    pub score: i32,
    pub highlights: Vec<usize>,
}

/// A cooperative cancellation token for blocking scan and search workers.
/// Clones share the same flag, so the UI thread can cancel a background task.
#[derive(Clone, Debug, Default)]
pub struct SearchCancel {
    flag: Arc<AtomicBool>,
}

impl SearchCancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

/// A partial or complete content-search result. `truncated` means that at
/// least one internal bound stopped traversal before the workspace was
/// exhausted; `cancelled` distinguishes a user cancellation from those bounds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchOutcome {
    pub matches: Vec<Match>,
    pub cancelled: bool,
    pub truncated: bool,
    pub files_searched: usize,
}

struct QuickCandidate {
    display: String,
    item: QuickOpenMatch,
}

impl PartialEq for QuickCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == CmpOrdering::Equal
    }
}

impl Eq for QuickCandidate {}

impl PartialOrd for QuickCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for QuickCandidate {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Natural order is ascending quality so `BinaryHeap<Reverse<_>>` keeps
        // the current worst candidate at its peak for bounded top-K selection.
        self.item
            .score
            .cmp(&other.item.score)
            .then_with(|| other.display.cmp(&self.display))
            .then_with(|| other.item.entry.path.cmp(&self.item.entry.path))
    }
}

/// A small persisted workspace session for restoring the last folder and
/// recently opened files.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub workspace: Option<PathBuf>,
    /// Documents that were open as tabs, in tab order, when the session was
    /// last saved. An empty list means no restorable tabs.
    pub open_files: Vec<PathBuf>,
    /// The document tab that was active at the last save, when it was a saved
    /// file rather than an unsaved draft.
    pub active_file: Option<PathBuf>,
    /// Most-recently-used documents for the Recent menu. Closed documents stay
    /// here even though they are no longer restored as tabs.
    pub recent_files: Vec<PathBuf>,
    /// Focus and typewriter are window posture, not durable application
    /// preferences. They are restored with the session alongside sidebar
    /// visibility.
    pub focus_mode: bool,
    pub typewriter_mode: bool,
    pub sidebar_visible: bool,
    /// Last directly adjusted sidebar width. The viewport policy clamps it.
    pub sidebar_width: Option<f32>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            workspace: None,
            open_files: Vec::new(),
            active_file: None,
            recent_files: Vec::new(),
            focus_mode: false,
            typewriter_mode: false,
            sidebar_visible: true,
            sidebar_width: None,
        }
    }
}

/// One unsaved tab in an atomic, multi-document crash snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryDocument {
    pub path: Option<PathBuf>,
    pub text: String,
    pub format: Format,
}

/// A complete restorable set of tabs. The active index is checked when read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub workspace: Option<PathBuf>,
    pub active: Option<usize>,
    pub documents: Vec<RecoveryDocument>,
}

/// Result of checking an application state file on launch.
#[derive(Debug)]
pub(crate) enum StartupState<T> {
    Loaded(Option<T>),
    Preserved { path: PathBuf, error: io::Error },
}

pub(crate) type RecoveryStartup = StartupState<Recovery>;
pub(crate) type SessionStartup = StartupState<Session>;

/// The single startup restoration choice shown in Settings. The nested levels
/// make the old parent/child switches impossible to represent inconsistently.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestoreStartup {
    None,
    Workspace,
    #[default]
    WorkspaceAndTabs,
}

impl RestoreStartup {
    const fn bits(self) -> u8 {
        match self {
            Self::None => 0b00,
            Self::Workspace => 0b01,
            Self::WorkspaceAndTabs => 0b10,
        }
    }

    fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            0b00 => Some(Self::None),
            0b01 => Some(Self::Workspace),
            0b10 => Some(Self::WorkspaceAndTabs),
            _ => None,
        }
    }
}

/// Durable application preferences. Window posture and sidebar visibility live
/// in `Session`; autosave is a fixed product policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub restore_startup: RestoreStartup,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            restore_startup: RestoreStartup::WorkspaceAndTabs,
        }
    }
}

/// Pure path changes produced when a workspace root is moved or reopened at a
/// new location. Counts are diagnostic and may include duplicates removed by a
/// helper.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg(test)]
pub struct RerootReport {
    pub workspace_updated: bool,
    pub recent_updated: usize,
    pub documents_updated: usize,
}

/// The path mapping for one completed move. Callers should pass open document
/// paths through `rebase` before refreshing tabs or saved sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveNotice {
    pub root: PathBuf,
    pub from: PathBuf,
    pub to: PathBuf,
    pub is_dir: bool,
}

impl MoveNotice {
    /// Rebases an absolute path that is the moved entry or is below it.
    #[cfg(test)]
    pub fn rebase(&self, path: &Path) -> Option<PathBuf> {
        reroot_path(path, &self.root.join(&self.from), &self.root.join(&self.to))
    }

    #[cfg(test)]
    pub fn summary(&self) -> String {
        if self.is_dir {
            format!(
                "已移动文件夹 {} → {}；请同步已打开文档与图片资源路径",
                self.from.display(),
                self.to.display()
            )
        } else {
            format!("已移动 {} → {}", self.from.display(), self.to.display())
        }
    }
}

/// Which ordinary files a workspace scan should return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanFiles {
    /// Supported Markdown and plain-text documents only. Content search and
    /// quick open use this so unsupported files never enter their inputs or
    /// budgets.
    DocumentsOnly,
    /// Every ordinary file. The workspace explorer uses this to show
    /// ordinary attachments and other unsupported files without opening them.
    AllOrdinary,
}

/// Returns visible directories and supported documents beneath `root`, in
/// stable depth-first order. The result is capped at 50,000 entries and depth
/// 64.
pub fn scan(root: &Path) -> io::Result<Vec<Entry>> {
    scan_cancellable(root, &SearchCancel::new())
}

/// Cancellable variant of `scan`. If cancelled, a valid partial entry list is
/// returned; callers should discard it when their UI generation is stale.
pub fn scan_cancellable(root: &Path, cancel: &SearchCancel) -> io::Result<Vec<Entry>> {
    scan_with_files(root, ScanFiles::DocumentsOnly, cancel)
}

/// Returns every visible ordinary file plus visible directories beneath `root`
/// for the workspace explorer. Hidden entries, symlinks, the 50,000 entry cap,
/// the depth cap and canonical path checks follow the same policy as [`scan`].
/// Both scans omit the managed asset directories beside Markdown documents.
pub fn scan_file_tree(root: &Path) -> io::Result<Vec<Entry>> {
    scan_file_tree_cancellable(root, &SearchCancel::new())
}

/// Cancellable file-tree scan for the workspace explorer.
pub fn scan_file_tree_cancellable(root: &Path, cancel: &SearchCancel) -> io::Result<Vec<Entry>> {
    scan_with_files(root, ScanFiles::AllOrdinary, cancel)
}

fn scan_with_files(root: &Path, files: ScanFiles, cancel: &SearchCancel) -> io::Result<Vec<Entry>> {
    let root = canonical_directory(root)?;
    let mut entries = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![root.clone()];

    visited.insert(root.clone());
    while let Some(directory) = stack.pop() {
        if entries.len() >= MAX_SCAN_ENTRIES || cancel.is_cancelled() {
            break;
        }

        let is_root = directory == root;
        let mut children = match read_sorted_children(&directory) {
            Ok(children) => children,
            Err(error) if !is_root && is_transient(&error) => continue,
            Err(error) => return Err(error),
        };
        let managed_assets = if children
            .iter()
            .any(|child| child.file_name().as_encoded_bytes().ends_with(b".assets"))
        {
            children
                .iter()
                .filter_map(|child| {
                    let name = child.file_name();
                    let filename = Path::new(&name);
                    let kind = crate::document::DocumentKind::from_path(filename)?;
                    (kind == crate::document::DocumentKind::Markdown
                        && name.to_str().is_some_and(is_safe_name)
                        && child.file_type().is_ok_and(|kind| kind.is_file()))
                    .then(|| crate::assets::asset_directory_name(filename))
                })
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        children.reverse();

        for child in children {
            if entries.len() >= MAX_SCAN_ENTRIES || cancel.is_cancelled() {
                break;
            }
            let child_name = child.file_name();
            let Some(name) = child_name.to_str().filter(|name| is_safe_name(name)) else {
                continue;
            };
            let file_type = match child.file_type() {
                Ok(file_type) => file_type,
                Err(error) if is_transient(&error) => continue,
                Err(error) => return Err(error),
            };
            if file_type.is_symlink() {
                continue;
            }
            #[cfg(windows)]
            if child
                .metadata()
                .is_ok_and(|metadata| metadata_has_windows_hidden_attribute(&metadata))
            {
                continue;
            }

            let path = child.path();
            let relative = match path.strip_prefix(&root) {
                Ok(relative) if is_safe_relative(relative) => relative.to_path_buf(),
                _ => continue,
            };
            if file_type.is_dir() {
                if managed_assets.contains(name) || relative.components().count() > MAX_SCAN_DEPTH {
                    continue;
                }
                let canonical = match path.canonicalize() {
                    Ok(canonical) => canonical,
                    Err(error) if is_transient(&error) => continue,
                    Err(error) => return Err(error),
                };
                // This also catches a directory replaced by a symlink between
                // `file_type` and canonicalization.
                if !canonical.starts_with(&root)
                    || !visited.insert(canonical.clone())
                    || !fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_dir())
                {
                    continue;
                }
                entries.push(Entry {
                    path: canonical.clone(),
                    relative,
                    is_dir: true,
                });
                stack.push(canonical);
            } else if file_type.is_file()
                && (files == ScanFiles::AllOrdinary || is_supported_document(&path))
            {
                entries.push(Entry {
                    path,
                    relative,
                    is_dir: false,
                });
            }
        }
    }

    Ok(entries)
}

/// Returns whether `path` uses one of the Markdown or plain-text extensions
/// accepted by the workspace scanner. The allowlist is case-insensitive and is
/// shared by the explorer tree, quick open, drop-open, and content search so a
/// supported selection is opened exactly when the document scanner lists it.
pub fn is_supported_document(path: &Path) -> bool {
    crate::document::is_supported_document(path)
}

/// Searches supported document content beneath `root` without following
/// symlinks. Matches are returned in workspace traversal order. `line` is one
/// based. Empty queries return no results. At most `limit` (and 20,000) results
/// are returned.
pub fn search(root: &Path, query: &str, limit: usize) -> io::Result<Vec<Match>> {
    Ok(search_cancellable(root, query, limit, &SearchCancel::new())?.matches)
}

/// Cancellable content search. The token is checked while scanning and between
/// lines, so closing or superseding a search stops filesystem work promptly.
pub fn search_cancellable(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &SearchCancel,
) -> io::Result<SearchOutcome> {
    let root = canonical_directory(root)?;
    let query = query.trim();
    if query.is_empty() || limit == 0 {
        return Ok(SearchOutcome::default());
    }
    let query_lower = query.to_lowercase();
    let limit = limit.min(MAX_SEARCH_RESULTS);
    let entries = scan_cancellable(&root, cancel)?;
    let mut outcome = SearchOutcome::default();
    if cancel.is_cancelled() {
        outcome.cancelled = true;
        return Ok(outcome);
    }
    let mut remaining_bytes = MAX_SEARCH_TOTAL_BYTES;
    let deadline = Instant::now() + SEARCH_TIME_BUDGET;

    for entry in entries {
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        if outcome.matches.len() >= limit
            || outcome.files_searched >= MAX_SEARCH_FILES
            || remaining_bytes == 0
            || Instant::now() >= deadline
        {
            outcome.truncated = true;
            break;
        }
        if entry.is_dir {
            continue;
        }
        outcome.files_searched += 1;
        let consumed = search_file(
            &entry.path,
            query,
            &query_lower,
            limit,
            remaining_bytes,
            deadline,
            cancel,
            &mut outcome.matches,
        )?;
        remaining_bytes = remaining_bytes.saturating_sub(consumed);
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        if outcome.matches.len() >= limit {
            outcome.truncated = true;
            break;
        }
    }
    Ok(outcome)
}

/// Fuzzy-ranks supported Markdown and plain-text files for a workspace
/// quick-open palette. The empty query returns the first `limit` files in stable
/// scan order.
pub fn quick_open(entries: &[Entry], query: &str, limit: usize) -> Vec<QuickOpenMatch> {
    let query = query.trim();
    let limit = limit.min(MAX_QUICK_OPEN_RESULTS);
    if limit == 0 {
        return Vec::new();
    }
    if query.is_empty() {
        return entries
            .iter()
            .filter(|entry| !entry.is_dir && is_supported_document(&entry.path))
            .take(limit)
            .map(|entry| QuickOpenMatch {
                entry: entry.clone(),
                score: 0,
                highlights: Vec::new(),
            })
            .collect();
    }
    let query_lower = query.to_lowercase();
    let mut best = BinaryHeap::with_capacity(limit.min(256));
    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir && is_supported_document(&entry.path))
    {
        let display = display_relative(&entry.relative);
        let Some((score, highlights)) = fuzzy_match(&display, &query_lower) else {
            continue;
        };
        let candidate = QuickCandidate {
            display,
            item: QuickOpenMatch {
                entry: entry.clone(),
                score,
                highlights,
            },
        };
        if best.len() < limit {
            best.push(Reverse(candidate));
        } else if best.peek().is_some_and(|worst| candidate > worst.0) {
            best.pop();
            best.push(Reverse(candidate));
        }
    }
    best.into_sorted_vec()
        .into_iter()
        .map(|Reverse(candidate)| candidate.item)
        .collect()
}

/// Owns the private application-state directory and its serialized access.
///
/// The directory is intentionally private. Callers exchange typed session,
/// preference, recent-workspace, and recovery values; this type owns path
/// resolution, bounded reads, atomic replacement, and in-process write order.
#[derive(Clone, Debug)]
pub(crate) struct StateStore {
    directory: PathBuf,
}

impl StateStore {
    pub(crate) fn discover() -> io::Result<Self> {
        Ok(Self::at(app_data_dir()?))
    }

    pub(crate) fn at(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub(crate) fn write_session(&self, session: &Session) -> io::Result<()> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_session_in(&self.directory, session)
    }

    pub(crate) fn read_session(&self) -> io::Result<Option<Session>> {
        read_session_in(&self.directory)
    }

    pub(crate) fn read_session_for_startup(&self) -> io::Result<SessionStartup> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_state_startup(
            &self.directory,
            SESSION_FILE,
            read_session_in(&self.directory),
        )
    }

    pub(crate) fn clear_session(&self) -> io::Result<()> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_session_in(&self.directory)
    }

    pub(crate) fn read_recent_workspaces(&self) -> io::Result<Vec<PathBuf>> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read_recent_workspaces_in(&self.directory)
    }

    pub(crate) fn remember_recent_workspace(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        remember_recent_workspace_in(&self.directory, path)
    }

    pub(crate) fn write_preferences(&self, preferences: &Preferences) -> io::Result<()> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_preferences_in(&self.directory, preferences)
    }

    pub(crate) fn read_preferences(&self) -> io::Result<Option<Preferences>> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read_preferences_in(&self.directory)
    }

    pub(crate) fn write_recovery(&self, recovery: &Recovery) -> io::Result<()> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_recovery_in(&self.directory, recovery)
    }

    pub(crate) fn read_recovery_for_startup(&self) -> io::Result<RecoveryStartup> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read_recovery_for_startup_in(&self.directory)
    }

    pub(crate) fn clear_recovery(&self) -> io::Result<()> {
        let _guard = STATE_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_recovery_in(&self.directory)
    }
}

/// Persists the last workspace and recent file list.
pub fn write_session(session: &Session) -> io::Result<()> {
    StateStore::discover()?.write_session(session)
}

/// Reads the persisted workspace session.
pub fn read_session() -> io::Result<Option<Session>> {
    StateStore::discover()?.read_session()
}

pub(crate) fn read_session_for_startup() -> io::Result<SessionStartup> {
    StateStore::discover()?.read_session_for_startup()
}

/// Removes the saved workspace layout without touching unsaved recovery data.
///
/// A record with an unknown version marker is left byte-for-byte intact so a
/// newer build can still use it after this build's explicit opt-out.
pub fn clear_session() -> io::Result<()> {
    StateStore::discover()?.clear_session()
}

/// Reads up to ten recently opened workspace directories, newest first.
/// Stored entries are canonical absolute paths; missing directories remain in
/// history so the caller can report a clear error if one is selected.
pub fn read_recent_workspaces() -> io::Result<Vec<PathBuf>> {
    StateStore::discover()?.read_recent_workspaces()
}

/// Moves an existing workspace directory to the front of recent history and
/// returns the updated list. Canonicalization makes symlink aliases deduplicate
/// to the same workspace. Reads and writes are serialized within this process.
pub fn remember_recent_workspace(path: &Path) -> io::Result<Vec<PathBuf>> {
    StateStore::discover()?.remember_recent_workspace(path)
}

/// Persists optional application preferences separate from the workspace
/// session.
pub fn write_preferences(preferences: &Preferences) -> io::Result<()> {
    StateStore::discover()?.write_preferences(preferences)
}

/// Reads durable preferences. `None` means the user has never saved them.
pub fn read_preferences() -> io::Result<Option<Preferences>> {
    StateStore::discover()?.read_preferences()
}

/// Moves `path` to the front of the recent file list, removes duplicates, and
/// truncates the list to `limit`.
pub fn remember_recent(session: &mut Session, path: &Path, limit: usize) {
    session.recent_files.retain(|existing| existing != path);
    session.recent_files.insert(0, path.to_path_buf());
    session.recent_files.truncate(limit.min(MAX_SESSION_RECENT));
}

/// Records the documents open at the end of a session. `paths` is in tab
/// order; `active` is the tab that should be selected after restore. Preview
/// and forced Save As tabs must already be filtered out by the caller.
pub fn update_session_files(session: &mut Session, paths: &[PathBuf], active: Option<&Path>) {
    let mut open_files = Vec::with_capacity(paths.len());
    for path in paths {
        if !open_files.contains(path) {
            open_files.push(path.clone());
        }
    }
    session.active_file = active
        .filter(|active| open_files.iter().any(|path| path.as_path() == *active))
        .map(Path::to_path_buf);
    session.open_files = open_files;
    // `remember_recent` inserts at the front, so walk in reverse to keep the
    // stored tab order as the MRU order.
    for path in paths.iter().rev() {
        remember_recent(session, path, MAX_SESSION_RECENT);
    }
}

/// Paths to reopen on the next launch, in tab order, limited to supported
/// documents that still exist.
pub fn session_restore_files(session: &Session, exists: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    session
        .open_files
        .iter()
        .filter(|path| is_supported_document(path) && exists(path))
        .cloned()
        .collect()
}

/// Removes one path from recents. Returns whether an entry was removed.
#[cfg(test)]
pub fn forget_recent(session: &mut Session, path: &Path) -> bool {
    let before = session.recent_files.len();
    session.recent_files.retain(|existing| existing != path);
    session.recent_files.len() != before
}

/// Returns supported document recents in most-recent order, skipping missing
/// paths and symlinks. `workspace` annotates entries below the open root.
/// Run this helper off the UI thread.
pub fn available_recent_files(
    session: &Session,
    workspace: Option<&Path>,
    limit: usize,
) -> Vec<PathBuf> {
    let limit = limit.min(MAX_SESSION_RECENT);
    let mut seen = HashSet::new();
    let mut files = session
        .recent_files
        .iter()
        .filter(|path| is_supported_document(path))
        .filter(|path| {
            fs::symlink_metadata(path)
                .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_file())
        })
        .filter(|path| seen.insert((*path).clone()))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(workspace) = workspace {
        files.sort_by_key(|path| !path.starts_with(workspace));
    }
    files.truncate(limit);
    files
}

/// Rebases `path` from one root to another without touching the filesystem.
/// Only exact descendants are rebased; unrelated paths return `None`.
pub fn reroot_path(path: &Path, old_root: &Path, new_root: &Path) -> Option<PathBuf> {
    path.strip_prefix(old_root).ok().map(|relative| {
        if relative.as_os_str().is_empty() {
            new_root.to_path_buf()
        } else {
            new_root.join(relative)
        }
    })
}

/// Rebases the persisted workspace and recent file paths after a workspace
/// folder is moved or renamed. Duplicate recent paths are removed while order
/// is preserved.
#[cfg(test)]
pub fn reroot_session(session: &mut Session, old_root: &Path, new_root: &Path) -> RerootReport {
    let mut report = RerootReport::default();
    if let Some(rebased) = session
        .workspace
        .as_deref()
        .and_then(|path| reroot_path(path, old_root, new_root))
    {
        session.workspace = Some(rebased);
        report.workspace_updated = true;
    }
    for path in &mut session.open_files {
        if let Some(rebased) = reroot_path(path, old_root, new_root) {
            *path = rebased;
        }
    }
    if let Some(rebased) = session
        .active_file
        .as_deref()
        .and_then(|path| reroot_path(path, old_root, new_root))
    {
        session.active_file = Some(rebased);
    }
    let mut seen = HashSet::new();
    session.recent_files = session
        .recent_files
        .drain(..)
        .filter_map(|path| {
            let rebased = reroot_path(&path, old_root, new_root);
            let path = rebased.clone().unwrap_or(path);
            if seen.insert(path.clone()) {
                report.recent_updated += usize::from(rebased.is_some());
                Some(path)
            } else {
                None
            }
        })
        .collect();
    report
}

/// Rebases document and workspace paths inside an unreviewed recovery snapshot.
/// The snapshot text is never changed; callers still choose recovery or discard.
#[cfg(test)]
pub fn reroot_recovery(recovery: &mut Recovery, old_root: &Path, new_root: &Path) -> RerootReport {
    let mut report = RerootReport::default();
    if let Some(rebased) = recovery
        .workspace
        .as_deref()
        .and_then(|path| reroot_path(path, old_root, new_root))
    {
        recovery.workspace = Some(rebased);
        report.workspace_updated = true;
    }
    for document in &mut recovery.documents {
        if let Some(rebased) = document
            .path
            .as_deref()
            .and_then(|path| reroot_path(path, old_root, new_root))
        {
            document.path = Some(rebased);
            report.documents_updated += 1;
        }
    }
    report
}

/// Creates an empty note below `root` without replacing an existing entry.
/// Missing parent folders are created one component at a time, rejecting
/// symlinks and revalidating every canonical path against the root.
pub fn create_note(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let root = canonical_directory(root)?;
    validate_action_relative(relative)?;
    let parent = ensure_directory_path(&root, relative.parent().unwrap_or(Path::new("")))?;
    let name = relative
        .file_name()
        .ok_or_else(|| invalid(tr!("请指定笔记文件名", "Specify a note file name")))?;
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(already_exists(tr!(
                "目标文件已存在",
                "The destination file already exists"
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(map_create_error)?;
    file.sync_all()?;
    drop(file);
    sync_directory(&parent)?;
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(&root) {
        return Err(invalid(tr!(
            "新建文件不在工作区中",
            "The new file is not inside the workspace"
        )));
    }
    Ok(canonical)
}

/// Creates one folder below `root` without recursively creating the final
/// component and without replacing an existing entry.
pub fn create_folder(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let root = canonical_directory(root)?;
    validate_action_relative(relative)?;
    let parent = ensure_directory_path(&root, relative.parent().unwrap_or(Path::new("")))?;
    let name = relative
        .file_name()
        .ok_or_else(|| invalid(tr!("文件夹路径缺少名称", "The folder path has no name")))?;
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(already_exists(tr!(
                "目标文件夹已存在",
                "The destination folder already exists"
            )));
        }
        Err(error) => return Err(error),
    }
    sync_directory(&parent)?;
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(&root) || !fs::metadata(&canonical)?.is_dir() {
        return Err(invalid(tr!(
            "新建文件夹不在工作区中",
            "The new folder is not inside the workspace"
        )));
    }
    Ok(canonical)
}

/// Moves or renames an entry and returns the path mapping for open tabs,
/// sessions, and recovery snapshots. Existing destinations are never replaced.
pub fn rename_entry_with_notice(root: &Path, from: &Path, to: &Path) -> io::Result<MoveNotice> {
    let root = canonical_directory(root)?;
    validate_action_relative(from)?;
    validate_action_relative(to)?;
    if from == to {
        let source = existing_entry(&root, from)?;
        let metadata = fs::symlink_metadata(&source)?;
        if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
            return Err(invalid(tr!(
                "只能移动文件或文件夹",
                "Only files and folders can be moved"
            )));
        }
        return Ok(MoveNotice {
            root,
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            is_dir: metadata.is_dir(),
        });
    }
    let source = existing_entry(&root, from)?;
    let source_metadata = fs::symlink_metadata(&source)?;
    if source_metadata.file_type().is_symlink()
        || !(source_metadata.is_file() || source_metadata.is_dir())
    {
        return Err(invalid(tr!(
            "只能移动文件或文件夹",
            "Only files and folders can be moved"
        )));
    }
    let prospective_destination = root.join(to);
    if source_metadata.is_dir() && prospective_destination.starts_with(&source) {
        return Err(invalid(tr!(
            "不能把文件夹移动到自身内部",
            "A folder cannot be moved inside itself"
        )));
    }
    let destination_parent = ensure_directory_path(&root, to.parent().unwrap_or(Path::new("")))?;
    let destination_name = to
        .file_name()
        .ok_or_else(|| invalid(tr!("目标路径缺少名称", "The destination path has no name")))?;
    let destination = destination_parent.join(destination_name);
    match fs::symlink_metadata(&destination) {
        Ok(_) => {
            return Err(already_exists(tr!(
                "目标位置已有同名文件或文件夹",
                "A file or folder with that name already exists at the destination"
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if source_metadata.is_dir() && destination.starts_with(&source) {
        return Err(invalid(tr!(
            "不能把文件夹移动到自身内部",
            "A folder cannot be moved inside itself"
        )));
    }
    let source_parent = source.parent().unwrap_or(&root).to_path_buf();
    move_no_clobber(&source, &destination)?;
    sync_directory(&source_parent)?;
    if destination_parent != source_parent {
        sync_directory(&destination_parent)?;
    }
    Ok(MoveNotice {
        root,
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        is_dir: source_metadata.is_dir(),
    })
}

/// Copy one workspace entry without following symlinks or replacing anything.
/// A copy pasted next to its source gets a fresh name, as in the file tree.
pub fn copy_entry(root: &Path, from: &Path, directory: &Path) -> io::Result<PathBuf> {
    let root = canonical_directory(root)?;
    validate_action_relative(from)?;
    let source = existing_entry(&root, from)?;
    let parent = if directory.as_os_str().is_empty() {
        root.clone()
    } else {
        validate_action_relative(directory)?;
        let path = existing_entry(&root, directory)?;
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(invalid(tr!(
                "粘贴位置不是文件夹",
                "The paste destination is not a folder"
            )));
        }
        path
    };
    if parent.starts_with(&source) {
        return Err(invalid(tr!(
            "不能把文件夹复制到自身内部",
            "A folder cannot be copied inside itself"
        )));
    }
    let name = source
        .file_name()
        .ok_or_else(|| invalid(tr!("缺少复制源名称", "The copy source has no name")))?;
    let destination = parent.join(name);
    if destination != source {
        copy_tree_entry(&source, &destination, 0)?;
        return Ok(destination);
    }
    let metadata = fs::symlink_metadata(&source)?;
    let (stem, ext) = if metadata.is_dir() {
        (name.to_string_lossy(), None)
    } else {
        (
            source.file_stem().unwrap_or(name).to_string_lossy(),
            source.extension(),
        )
    };
    for number in 1..=99 {
        let suffix = if number == 1 {
            tr!("副本", "copy").into()
        } else {
            trf!("副本 {number}", "copy {number}", number = number)
        };
        let mut name = std::ffi::OsString::from(format!("{stem} ({suffix})"));
        if let Some(ext) = ext {
            name.push(".");
            name.push(ext);
        }
        let candidate = parent.join(name);
        match copy_tree_entry(&source, &candidate, 0) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(already_exists(tr!(
        "同名副本过多，请重命名后再试",
        "Too many copies with the same name; rename one and try again"
    )))
}

fn copy_tree_entry(source: &Path, target: &Path, depth: usize) -> io::Result<()> {
    if depth > MAX_ACTION_DEPTH {
        return Err(invalid(tr!("文件操作路径过深", "The path is too deep")));
    }
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_file() {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        let result = io::copy(&mut input, &mut output).and_then(|_| output.sync_all());
        drop(output);
        if result.is_err() {
            let _ = fs::remove_file(target);
        }
        result
    } else if metadata.is_dir() {
        fs::create_dir(target)?;
        let result = (|| {
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                copy_tree_entry(&entry.path(), &target.join(entry.file_name()), depth + 1)?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(target);
        }
        result
    } else {
        Err(invalid(tr!(
            "不能复制链接文件或特殊文件",
            "Links and special files cannot be copied"
        )))
    }
}

/// Sends a workspace entry to the system recycle bin. No permanent removal
/// or fallback to an app-managed trash is attempted on failure.
pub fn recycle_entry(root: &Path, relative: &Path) -> io::Result<()> {
    let root = canonical_directory(root)?;
    validate_action_relative(relative)?;
    let source = existing_entry(&root, relative)?;
    let targets = recycle_targets(&root, &source)?;
    let targets = targets
        .iter()
        .map(|(path, is_dir)| (path.as_path(), *is_dir))
        .collect::<Vec<_>>();
    recycle::move_to_system_trash(&targets)
}

pub(crate) fn recycle_image_file(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(invalid(tr!(
            "只能移动图片文件",
            "Only image files can be moved"
        )));
    }
    recycle::move_to_system_trash(&[(path, false)])
}

fn recycle_targets(root: &Path, source: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
        return Err(invalid(tr!(
            "只能移动文件或文件夹",
            "Only files and folders can be moved"
        )));
    }
    let mut targets = vec![(source.to_path_buf(), metadata.is_dir())];
    if metadata.is_file()
        && crate::document::DocumentKind::from_path(source)
            == Some(crate::document::DocumentKind::Markdown)
    {
        let assets = source
            .parent()
            .unwrap_or(root)
            .join(crate::assets::asset_directory_name(source));
        match fs::symlink_metadata(&assets) {
            Ok(asset_metadata) if asset_metadata.file_type().is_symlink() => {
                return Err(invalid(tr!(
                    "图片目录是链接文件，出于安全考虑未移动",
                    "The image folder is a link; it was not moved for safety"
                )));
            }
            Ok(asset_metadata) if asset_metadata.is_dir() => {
                if !has_ambiguous_asset_owner(source, &assets)? {
                    targets.push((assets, true));
                }
            }
            Ok(_) => {
                return Err(invalid(tr!(
                    "图片文件夹名称已被其他文件占用，已跳过移动",
                    "The image folder name is already used by another file; the move was skipped"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(targets)
}

fn has_ambiguous_asset_owner(source: &Path, assets: &Path) -> io::Result<bool> {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let target = assets.canonicalize()?;
    let mut owners = 0;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| is_safe_name(name)) else {
            continue;
        };
        let path = Path::new(name);
        if crate::document::DocumentKind::from_path(path)
            != Some(crate::document::DocumentKind::Markdown)
            || entry.file_type()?.is_symlink()
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let candidate = parent.join(crate::assets::asset_directory_name(path));
        let candidate_metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if candidate_metadata.file_type().is_symlink()
            || !candidate_metadata.is_dir()
            || candidate.canonicalize()? != target
        {
            continue;
        }
        owners += 1;
        if owners > 1 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Atomically stores one complete multi-document recovery snapshot.
pub fn write_recovery(recovery: &Recovery) -> io::Result<()> {
    StateStore::discover()?.write_recovery(recovery)
}

/// Reads recovery data, reporting I/O errors and preserving malformed files.
pub(crate) fn read_recovery_for_startup() -> io::Result<RecoveryStartup> {
    StateStore::discover()?.read_recovery_for_startup()
}

/// Removes the recovery snapshot.
pub fn clear_recovery() -> io::Result<()> {
    StateStore::discover()?.clear_recovery()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn already_exists(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

fn map_create_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::AlreadyExists {
        already_exists(tr!("目标文件已存在", "The destination file already exists"))
    } else {
        error
    }
}

fn validate_action_relative(relative: &Path) -> io::Result<()> {
    if relative.as_os_str().is_empty() || relative.is_absolute() || !is_safe_relative(relative) {
        return Err(invalid(tr!(
            "文件操作只接受工作区内的相对路径",
            "File operations only accept paths inside the workspace"
        )));
    }
    let mut depth = 0usize;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid(tr!(
                "路径中包含无法识别的字符",
                "The path contains characters that cannot be recognized"
            )));
        };
        depth += 1;
        if depth > MAX_ACTION_DEPTH {
            return Err(invalid(tr!("文件操作路径过深", "The path is too deep")));
        }
        let name = name.to_str().ok_or_else(|| {
            invalid(tr!(
                "文件操作路径必须是 UTF-8",
                "The file path must be UTF-8"
            ))
        })?;
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(invalid(tr!(
                "文件名无效，请检查是否包含特殊字符",
                "The file name is invalid; check for special characters"
            )));
        }
        if depth == 1 && name.eq_ignore_ascii_case(RESERVED_DIR) {
            return Err(invalid(tr!(
                "该名称由轻墨保留，请换一个名称",
                "That name is reserved by Inkling; choose another name"
            )));
        }
    }
    Ok(())
}

fn ensure_directory_path(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    if relative.as_os_str().is_empty() {
        return Ok(root.to_path_buf());
    }
    validate_action_relative(relative)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid(tr!(
                "文件夹路径包含无效组件",
                "The folder path contains an invalid component"
            )));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(invalid(tr!(
                        "路径中包含的不是文件夹",
                        "The path contains something that is not a folder"
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => {
                        // Another workspace action may have created it after our
                        // metadata probe. Validate that result below.
                    }
                    Err(create_error) => return Err(create_error),
                }
                sync_directory(current.parent().unwrap_or(root))?;
                let created = fs::symlink_metadata(&current)?;
                if created.file_type().is_symlink() || !created.is_dir() {
                    return Err(invalid(tr!(
                        "路径中包含的不是文件夹",
                        "The path contains something that is not a folder"
                    )));
                }
            }
            Err(error) => return Err(error),
        }
        let canonical = current.canonicalize()?;
        if !canonical.starts_with(root) || !fs::metadata(&canonical)?.is_dir() {
            return Err(invalid(tr!(
                "文件夹路径超出工作区",
                "The folder path is outside the workspace"
            )));
        }
    }
    Ok(current)
}

fn existing_entry(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid(tr!(
                "路径包含无效组件",
                "The path contains an invalid component"
            )));
        };
        current.push(name);
        let metadata = fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() {
            return Err(invalid(tr!("不会跟随链接文件", "Links are not followed")));
        }
    }
    let canonical = current.canonicalize()?;
    if !canonical.starts_with(root) {
        return Err(invalid(tr!(
            "路径超出工作区",
            "The path is outside the workspace"
        )));
    }
    Ok(current)
}

/// An exclusive filesystem rename is required: copying or linking and then
/// unlinking could delete a new source written by another program in between.
pub(crate) fn move_no_clobber(source: &Path, destination: &Path) -> io::Result<()> {
    match rename_exclusive(source, destination) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(already_exists(tr!(
            "目标位置已有同名文件或文件夹",
            "A file or folder with that name already exists at the destination"
        ))),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            tr!(
                "无法在不同磁盘之间移动，请复制到目标位置后检查文件。",
                "Cannot move between disks. Copy the file to the destination and check it there."
            ),
        )),
        result => result,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(windows)]
fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW},
        core::PCWSTR,
    };

    fn nul_terminated(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(invalid(tr!(
                "路径包含空字符",
                "The path contains a null character"
            )));
        }
        wide.push(0);
        Ok(wide)
    }

    let source = nul_terminated(source)?;
    let destination = nul_terminated(destination)?;
    // No replacement or cross-volume copy flags. The call does not retain the
    // two null-terminated buffers past its return.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|error| {
        let code = error.code().0 as u32;
        if code & 0xffff_0000 == 0x8007_0000 {
            io::Error::from_raw_os_error((code & 0xffff) as i32)
        } else {
            io::Error::other(error)
        }
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn rename_exclusive(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        tr!(
            "此平台不支持安全移动文件",
            "This platform does not support safely moving files"
        ),
    ))
}

fn canonical_directory(root: &Path) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;
    if !fs::metadata(&root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("工作区必须是文件夹", "A workspace must be a folder"),
        ));
    }
    Ok(root)
}

fn read_sorted_children(directory: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut children = Vec::new();
    for child in fs::read_dir(directory)? {
        match child {
            Ok(child) => children.push(child),
            Err(error) if is_transient(&error) => {}
            Err(error) => return Err(error),
        }
    }
    children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(children)
}

fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.chars().any(|character| character.is_control())
}

fn is_safe_relative(relative: &Path) -> bool {
    !relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::NotADirectory
    )
}

fn display_relative(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn fuzzy_match(text: &str, query_lower: &str) -> Option<(i32, Vec<usize>)> {
    let query_chars = query_lower.chars().collect::<Vec<_>>();
    if query_chars.is_empty() {
        return Some((0, Vec::new()));
    }
    let units = text
        .char_indices()
        .flat_map(|(byte, original)| {
            original
                .to_lowercase()
                .map(move |lower| (byte, original, lower))
        })
        .collect::<Vec<_>>();
    let basename_start = text.rfind('/').map_or(0, |index| index + 1);
    let mut query_index = 0usize;
    let mut first = None;
    let mut last = None;
    let mut score = 0i32;
    let mut highlights = Vec::with_capacity(query_chars.len());

    for (unit_index, &(byte, original, lower)) in units.iter().enumerate() {
        if lower != query_chars[query_index] {
            continue;
        }
        let previous_original = unit_index
            .checked_sub(1)
            .and_then(|index| units.get(index))
            .map(|unit| unit.1);
        score += 12;
        if previous_original.is_none_or(|previous| is_fuzzy_boundary(previous, original)) {
            score += 14;
        }
        if last == Some(unit_index.saturating_sub(1)) {
            score += 9;
        }
        if byte >= basename_start {
            score += 5;
        }
        first.get_or_insert(unit_index);
        last = Some(unit_index);
        highlights.push(byte);
        query_index += 1;
        if query_index == query_chars.len() {
            break;
        }
    }
    if query_index != query_chars.len() {
        return None;
    }

    let first = first?;
    let last = last?;
    let span = last.saturating_sub(first) + 1;
    score = score.saturating_sub((span.saturating_sub(query_chars.len()) * 3) as i32);
    score = score.saturating_sub(first.min(48) as i32);
    score = score.saturating_sub((text.chars().count() / 8) as i32);

    let basename = text.get(basename_start..).unwrap_or(text);
    let basename_lower = basename.to_lowercase();
    if basename_lower.starts_with(query_lower) {
        score += 40;
    }
    if basename_lower == query_lower {
        score += 80;
    }
    let stem = basename
        .rsplit_once('.')
        .map_or(basename, |(stem, _extension)| stem)
        .to_lowercase();
    if stem == query_lower {
        score += 100;
    }
    highlights.dedup();
    Some((score, highlights))
}

fn is_fuzzy_boundary(previous: char, current: char) -> bool {
    matches!(previous, '/' | '\\' | '-' | '_' | '.' | ' ' | '\t')
        || (current.is_uppercase() && !previous.is_uppercase())
}

#[cfg(windows)]
fn metadata_has_windows_hidden_attribute(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

fn search_file(
    path: &Path,
    query: &str,
    query_lower: &str,
    limit: usize,
    budget_bytes: u64,
    deadline: Instant,
    cancel: &SearchCancel,
    matches: &mut Vec<Match>,
) -> io::Result<u64> {
    if budget_bytes == 0 || Instant::now() >= deadline || cancel.is_cancelled() {
        return Ok(0);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_transient(&error) => return Ok(0),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_SEARCH_FILE_BYTES
    {
        return Ok(0);
    }
    let max_bytes = metadata.len().min(budget_bytes);
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if is_transient(&error) => return Ok(0),
        Err(error) => return Err(error),
    };
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() != metadata.len() {
        return Ok(0);
    }
    if !fs::symlink_metadata(path).is_ok_and(|current| {
        !current.file_type().is_symlink() && current.is_file() && current.len() == metadata.len()
    }) {
        return Ok(0);
    }
    let mut reader = BufReader::new(file.take(max_bytes));
    let mut consumed = 0u64;
    let mut line_number = 0usize;
    let mut bytes = Vec::new();
    let matches_before_file = matches.len();

    loop {
        if line_number % 64 == 0 && (Instant::now() >= deadline || cancel.is_cancelled()) {
            break;
        }
        bytes.clear();
        let read = match reader.read_until(b'\n', &mut bytes) {
            Ok(read) => read,
            Err(error) if is_transient(&error) => return Ok(consumed),
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }
        consumed = consumed.saturating_add(read as u64);
        line_number += 1;
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        if line_number == 1 {
            if let Some(rest) = bytes.strip_prefix(b"\xef\xbb\xbf") {
                bytes = rest.to_vec();
            }
        }
        let line = match std::str::from_utf8(&bytes) {
            Ok(line) => line,
            // The editor only opens UTF-8 documents, so do not return matches
            // from a binary or differently encoded file.
            Err(_) => {
                matches.truncate(matches_before_file);
                return Ok(consumed);
            }
        };
        if line.contains(query) || line.to_lowercase().contains(query_lower) {
            matches.push(Match {
                path: path.to_path_buf(),
                line: line_number,
                preview: preview_text(line),
            });
            if matches.len() >= limit {
                break;
            }
        }
    }
    Ok(consumed)
}

fn preview_text(line: &str) -> String {
    let mut preview = String::new();
    let mut pending_space = false;
    let mut chars = 0usize;
    let mut truncated = false;

    for character in line.chars() {
        if character.is_whitespace() || character.is_control() {
            if !preview.is_empty() {
                pending_space = true;
            }
            continue;
        }
        let needed = usize::from(pending_space) + 1;
        if chars + needed > MAX_PREVIEW_CHARS {
            truncated = true;
            break;
        }
        if pending_space {
            preview.push(' ');
            chars += 1;
            pending_space = false;
        }
        preview.push(character);
        chars += 1;
    }
    if truncated {
        preview.push('…');
    }
    preview
}

struct AppDataDirEnvironment<'a> {
    configured: Option<&'a OsStr>,
    #[cfg(all(unix, not(target_os = "macos")))]
    xdg_data_home: Option<&'a OsStr>,
    #[cfg(windows)]
    local_app_data: Option<&'a OsStr>,
    #[cfg(windows)]
    app_data: Option<&'a OsStr>,
    home: Option<&'a OsStr>,
}

pub(crate) fn app_data_dir() -> io::Result<PathBuf> {
    if let Some(path) = RUNTIME_DATA_DIR.get() {
        return Ok(path.clone());
    }
    let configured = env::var_os(DATA_DIR_ENV);
    #[cfg(all(unix, not(target_os = "macos")))]
    let xdg_data_home = env::var_os("XDG_DATA_HOME");
    #[cfg(windows)]
    let local_app_data = env::var_os("LOCALAPPDATA");
    #[cfg(windows)]
    let app_data = env::var_os("APPDATA");
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    resolve_app_data_dir(&AppDataDirEnvironment {
        configured: configured.as_deref(),
        #[cfg(all(unix, not(target_os = "macos")))]
        xdg_data_home: xdg_data_home.as_deref(),
        #[cfg(windows)]
        local_app_data: local_app_data.as_deref(),
        #[cfg(windows)]
        app_data: app_data.as_deref(),
        home: home.as_deref(),
    })
}

/// Pin all state reads/writes in this process to the directory claimed at
/// startup, or to the private directory allocated for a diagnostic window.
pub(crate) fn set_runtime_data_dir(path: PathBuf) {
    RUNTIME_DATA_DIR
        .set(path)
        .expect("runtime data directory set twice");
}

fn resolve_app_data_dir(directories: &AppDataDirEnvironment<'_>) -> io::Result<PathBuf> {
    if let Some(configured) = non_empty_path(directories.configured) {
        return Ok(configured);
    }

    #[cfg(target_os = "macos")]
    {
        return Ok(required_home(directories.home)?.join("Library/Application Support/Inkling"));
    }
    #[cfg(windows)]
    {
        if let Some(base) = non_empty_path(directories.local_app_data)
            .or_else(|| non_empty_path(directories.app_data))
        {
            return Ok(base.join("Inkling"));
        }
        return Ok(required_home(directories.home)?.join("AppData/Local/Inkling"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(base) = non_empty_path(directories.xdg_data_home) {
            return Ok(base.join("Inkling"));
        }
        return Ok(required_home(directories.home)?.join(".local/share/Inkling"));
    }
    #[cfg(not(any(unix, windows)))]
    {
        return Ok(required_home(directories.home)?.join(".inkling"));
    }
}

fn non_empty_path(value: Option<&OsStr>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn required_home(home: Option<&OsStr>) -> io::Result<PathBuf> {
    non_empty_path(home).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            tr!("找不到用户目录", "Could not find the home folder"),
        )
    })
}

fn ensure_data_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_recovery_in(data_dir: &Path, recovery: &Recovery) -> io::Result<()> {
    let bytes = encode_recovery(recovery)?;
    write_atomic(data_dir, RECOVERY_FILE, &bytes)
}

#[cfg(test)]
fn read_recovery_in(data_dir: &Path) -> io::Result<Option<Recovery>> {
    read_recovery_snapshot_in(data_dir)
}

fn read_recovery_for_startup_in(data_dir: &Path) -> io::Result<RecoveryStartup> {
    finish_state_startup(data_dir, RECOVERY_FILE, read_recovery_snapshot_in(data_dir))
}

fn finish_state_startup<T>(
    data_dir: &Path,
    name: &str,
    result: io::Result<Option<T>>,
) -> io::Result<StartupState<T>> {
    match result {
        Ok(state) => Ok(StartupState::Loaded(state)),
        Err(error)
            if error.kind() == io::ErrorKind::InvalidData && error.raw_os_error().is_none() =>
        {
            match preserve_state_artifact(data_dir, &data_dir.join(name), name)? {
                Some(path) => Ok(StartupState::Preserved { path, error }),
                None => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn read_recovery_snapshot_in(data_dir: &Path) -> io::Result<Option<Recovery>> {
    let bytes = match read_limited(
        data_dir.join(RECOVERY_FILE),
        RECOVERY_MAGIC.len()
            + 8 // Active index and document count.
            + (5 + MAX_STORED_PATH_BYTES) // Optional workspace path.
            + MAX_RECOVERY_DOCUMENTS * (5 + MAX_STORED_PATH_BYTES + 1 + 8)
            + MAX_RECOVERY_BYTES,
    )? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    decode_recovery(&bytes).map(Some)
}

/// Moves an invalid recovery artifact to a new, never-before-used name. A hard
/// link first makes the destination allocation no-clobber; rename is only a
/// fallback for filesystems that cannot hard-link the artifact type.
fn preserve_state_artifact(
    data_dir: &Path,
    path: &Path,
    stem: &str,
) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(invalid(tr!(
                "无法备份应用状态：该路径不是普通文件",
                "Could not back up application state: the path is not a regular file"
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    ensure_data_dir(data_dir)?;
    for _ in 0..128 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let sequence = NEXT_UNIQUE.fetch_add(1, Ordering::Relaxed);
        let alternate = data_dir.join(format!(
            "{stem}.preserved-{:020}-{:08x}-{:016x}",
            now.as_nanos(),
            std::process::id(),
            sequence
        ));
        match fs::hard_link(path, &alternate) {
            Ok(()) => {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                sync_directory(data_dir)?;
                return Ok(Some(alternate));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => match fs::rename(path, &alternate) {
                Ok(()) => {
                    sync_directory(data_dir)?;
                    return Ok(Some(alternate));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            },
        }
    }
    Err(io::Error::other(tr!(
        "无法备份损坏的应用状态，请检查应用数据目录权限",
        "Could not back up damaged application state; check application data folder permissions"
    )))
}

fn clear_recovery_in(data_dir: &Path) -> io::Result<()> {
    clear_named_in(data_dir, RECOVERY_FILE)
}

fn encode_recovery(recovery: &Recovery) -> io::Result<Vec<u8>> {
    if recovery.documents.is_empty() || recovery.documents.len() > MAX_RECOVERY_DOCUMENTS {
        return Err(invalid(tr!(
            "恢复副本的文档数量异常",
            "The recovery copy has an invalid document count"
        )));
    }
    if recovery
        .active
        .is_some_and(|index| index >= recovery.documents.len())
    {
        return Err(invalid(tr!(
            "恢复副本记录的当前标签页无效",
            "The recovery copy records an invalid active tab"
        )));
    }
    let workspace = match &recovery.workspace {
        Some(path) => Some(path_to_bytes(path)?),
        None => None,
    };
    let mut documents = Vec::with_capacity(recovery.documents.len());
    let mut total_text = 0usize;
    for document in &recovery.documents {
        let path = match &document.path {
            Some(path) => Some(path_to_bytes(path)?),
            None => None,
        };
        total_text = total_text
            .checked_add(document.text.len())
            .ok_or_else(|| invalid(tr!("恢复副本过大", "The recovery copy is too large")))?;
        if total_text > MAX_RECOVERY_BYTES {
            return Err(invalid(tr!(
                "恢复副本超过 64 MiB，无法保存",
                "The recovery copy exceeds 64 MiB and could not be saved"
            )));
        }
        documents.push((path, document.format, document.text.as_bytes()));
    }
    let mut bytes = Vec::with_capacity(RECOVERY_MAGIC.len() + 16 + total_text);
    bytes.extend_from_slice(RECOVERY_MAGIC);
    append_optional_path(&mut bytes, workspace.as_deref())?;
    bytes.extend_from_slice(
        &recovery
            .active
            .map_or(u32::MAX, |index| index as u32)
            .to_le_bytes(),
    );
    bytes.extend_from_slice(&(documents.len() as u32).to_le_bytes());
    for (path, format, text) in documents {
        append_optional_path(&mut bytes, path.as_deref())?;
        bytes.push(format.recovery_bits());
        bytes.extend_from_slice(&(text.len() as u64).to_le_bytes());
        bytes.extend_from_slice(text);
    }
    Ok(bytes)
}

fn append_optional_path(bytes: &mut Vec<u8>, path: Option<&[u8]>) -> io::Result<()> {
    let path = path.unwrap_or_default();
    if path.len() > MAX_STORED_PATH_BYTES {
        return Err(invalid(tr!(
            "恢复副本中的路径过长",
            "A path in the recovery copy is too long"
        )));
    }
    bytes.push(u8::from(!path.is_empty()));
    bytes.extend_from_slice(&(path.len() as u32).to_le_bytes());
    bytes.extend_from_slice(path);
    Ok(())
}

fn decode_recovery(bytes: &[u8]) -> io::Result<Recovery> {
    let mut cursor = Cursor::new(bytes);
    cursor.expect(RECOVERY_MAGIC)?;
    let workspace = decode_optional_path(&mut cursor)?;
    let active = cursor.u32()?;
    let count = cursor.u32()? as usize;
    if count == 0 || count > MAX_RECOVERY_DOCUMENTS {
        return Err(corrupt(tr!(
            "恢复副本的文件数量无效",
            "The recovery copy has an invalid file count"
        )));
    }
    let active = if active == u32::MAX {
        None
    } else if (active as usize) < count {
        Some(active as usize)
    } else {
        return Err(corrupt(tr!(
            "恢复副本的当前标签页无效",
            "The recovery copy has an invalid active tab"
        )));
    };
    let mut documents = Vec::with_capacity(count);
    let mut total_text = 0usize;
    for _ in 0..count {
        let path = decode_optional_path(&mut cursor)?;
        let format = Format::from_recovery_bits(cursor.u8()?).ok_or_else(|| {
            corrupt(tr!(
                "恢复副本的文本格式无效",
                "The recovery copy has an invalid text format"
            ))
        })?;
        let length = usize::try_from(cursor.u64()?)
            .map_err(|_| corrupt(tr!("恢复副本过大", "The recovery copy is too large")))?;
        total_text = total_text
            .checked_add(length)
            .ok_or_else(|| corrupt(tr!("恢复副本过大", "The recovery copy is too large")))?;
        if total_text > MAX_RECOVERY_BYTES {
            return Err(corrupt(tr!(
                "恢复副本超过 64 MiB",
                "The recovery copy exceeds 64 MiB"
            )));
        }
        let text = std::str::from_utf8(cursor.take(length)?)
            .map_err(|_| {
                corrupt(tr!(
                    "恢复副本文本不是 UTF-8",
                    "The recovery copy is not valid UTF-8"
                ))
            })?
            .to_owned();
        documents.push(RecoveryDocument { path, text, format });
    }
    if cursor.remaining() != 0 {
        return Err(corrupt(tr!(
            "恢复副本有多余内容",
            "The recovery copy has trailing data"
        )));
    }
    Ok(Recovery {
        workspace,
        active,
        documents,
    })
}

fn decode_optional_path(cursor: &mut Cursor<'_>) -> io::Result<Option<PathBuf>> {
    let present = cursor.u8()?;
    if present > 1 {
        return Err(corrupt(tr!(
            "恢复副本路径标记无效",
            "The recovery copy has an invalid path marker"
        )));
    }
    let length = cursor.u32()? as usize;
    if length > MAX_STORED_PATH_BYTES || (present == 0 && length != 0) {
        return Err(corrupt(tr!(
            "恢复副本路径长度无效",
            "The recovery copy has an invalid path length"
        )));
    }
    if present == 0 {
        Ok(None)
    } else {
        if length == 0 {
            return Err(corrupt(tr!(
                "恢复副本路径为空",
                "The recovery copy contains an empty path"
            )));
        }
        path_from_bytes(cursor.take(length)?).map(Some)
    }
}

fn clear_named_in(data_dir: &Path, name: &str) -> io::Result<()> {
    match fs::remove_file(data_dir.join(name)) {
        Ok(()) => sync_directory(data_dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Clears only layouts this build understands. Reading just the format marker
/// and version byte keeps the check bounded even when a newer writer leaves a
/// large session file behind.
fn clear_session_in(data_dir: &Path) -> io::Result<()> {
    if session_has_unknown_version(data_dir)? {
        return Ok(());
    }
    clear_named_in(data_dir, SESSION_FILE)
}

fn session_has_unknown_version(data_dir: &Path) -> io::Result<bool> {
    let path = data_dir.join(SESSION_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        // Preserve the previous remove behavior for unusual entries without
        // following a symlink while inspecting a possible future record.
        return Ok(false);
    }
    let version_end = SESSION_FORMAT_PREFIX.len() + 1;
    let mut prefix = Vec::with_capacity(version_end);
    fs::File::open(path)?
        .take(version_end as u64)
        .read_to_end(&mut prefix)?;
    Ok(encoded_version(&prefix, SESSION_FORMAT_PREFIX)
        .is_some_and(|version| !supported_session_version(version)))
}

fn write_session_in(data_dir: &Path, session: &Session) -> io::Result<()> {
    let bytes = encode_session(session)?;
    ensure_replaceable_session(data_dir)?;
    write_atomic(data_dir, SESSION_FILE, &bytes)
}

fn ensure_replaceable_session(data_dir: &Path) -> io::Result<()> {
    let Some(existing) = read_limited(data_dir.join(SESSION_FILE), MAX_SESSION_BYTES)? else {
        return Ok(());
    };
    match encoded_version(&existing, SESSION_FORMAT_PREFIX) {
        Some(version) if supported_session_version(version) => {
            decode_session(&existing).map(|_| ())
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            tr!(
                "上次会话文件版本与当前应用不兼容",
                "The previous session was saved by an incompatible version"
            ),
        )),
        None => Err(corrupt(tr!(
            "上次会话文件无法识别，未覆盖原文件",
            "The previous session file is invalid; the original was not overwritten"
        ))),
    }
}

fn encoded_version(bytes: &[u8], prefix: &[u8]) -> Option<u8> {
    bytes.strip_prefix(prefix)?.first().copied()
}

fn read_session_in(data_dir: &Path) -> io::Result<Option<Session>> {
    let bytes = match read_limited(data_dir.join(SESSION_FILE), MAX_SESSION_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) => return Err(error),
    };
    if let Some(version) = encoded_version(&bytes, SESSION_FORMAT_PREFIX)
        && !supported_session_version(version)
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            tr!(
                "上次会话文件版本与当前应用不兼容",
                "The previous session was saved by an incompatible version"
            ),
        ));
    }
    decode_session(&bytes).map(Some)
}

/// Versions the current build can restore. Only the exact known version bytes
/// are admitted; anything newer keeps the file untouched and reports
/// `Unsupported` instead of treating it as corruption.
fn supported_session_version(version: u8) -> bool {
    matches!(
        version,
        SESSION_VERSION_V1 | SESSION_VERSION_V2 | SESSION_VERSION
    )
}

fn remember_recent_workspace_in(data_dir: &Path, path: &Path) -> io::Result<Vec<PathBuf>> {
    let canonical = fs::canonicalize(path)?;
    if !canonical.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "最近工作区路径不是目录",
                "A recent workspace path is not a folder"
            ),
        ));
    }
    let mut paths = read_recent_workspaces_in(data_dir)?;
    paths.retain(|existing| existing != &canonical);
    paths.insert(0, canonical);
    paths.truncate(MAX_RECENT_WORKSPACES);
    let bytes = encode_recent_workspaces(&paths)?;
    write_atomic(data_dir, RECENT_WORKSPACES_FILE, &bytes)?;
    Ok(paths)
}

fn read_recent_workspaces_in(data_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let bytes = match read_limited(data_dir.join(RECENT_WORKSPACES_FILE), 1024 * 1024) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    decode_recent_workspaces(&bytes)
}

fn encode_recent_workspaces(paths: &[PathBuf]) -> io::Result<Vec<u8>> {
    if paths.len() > MAX_RECENT_WORKSPACES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("最近工作区数量过多", "Too many recent workspaces"),
        ));
    }
    let mut bytes = Vec::new();
    bytes.extend_from_slice(RECENT_WORKSPACES_MAGIC);
    bytes.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    for path in paths {
        push_path(&mut bytes, path)?;
    }
    Ok(bytes)
}

fn decode_recent_workspaces(bytes: &[u8]) -> io::Result<Vec<PathBuf>> {
    let mut cursor = Cursor::new(bytes);
    cursor.expect(RECENT_WORKSPACES_MAGIC)?;
    let paths = read_path_list(
        &mut cursor,
        MAX_RECENT_WORKSPACES,
        tr!("最近工作区列表无效", "The recent workspace list is invalid"),
    )?;
    if cursor.remaining() != 0 {
        return Err(corrupt(tr!(
            "最近工作区记录有多余内容",
            "The recent workspace record has trailing data"
        )));
    }
    Ok(paths)
}

fn write_preferences_in(data_dir: &Path, preferences: &Preferences) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(PREFERENCES_MAGIC.len() + 1);
    bytes.extend_from_slice(PREFERENCES_MAGIC);
    bytes.push(preferences.restore_startup.bits());
    ensure_replaceable_preferences(data_dir)?;
    write_atomic(data_dir, PREFERENCES_FILE, &bytes)
}

fn ensure_replaceable_preferences(data_dir: &Path) -> io::Result<()> {
    let Some(existing) = read_limited(data_dir.join(PREFERENCES_FILE), MAX_PREFERENCES_BYTES)?
    else {
        return Ok(());
    };
    match encoded_version(&existing, PREFERENCES_FORMAT_PREFIX) {
        Some(PREFERENCES_VERSION) => decode_preferences(&existing).map(|_| ()),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            tr!(
                "启动设置的版本与当前应用不兼容",
                "The startup setting was saved by an incompatible version"
            ),
        )),
        None => Err(corrupt(tr!(
            "启动设置文件格式无效，已保留原文件",
            "The startup settings file is invalid; the original was preserved"
        ))),
    }
}

fn read_preferences_in(data_dir: &Path) -> io::Result<Option<Preferences>> {
    let bytes = match read_limited(data_dir.join(PREFERENCES_FILE), MAX_PREFERENCES_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) => return Err(error),
    };
    decode_preferences(&bytes).map(Some)
}

fn decode_preferences(bytes: &[u8]) -> io::Result<Preferences> {
    let payload = bytes
        .strip_prefix(PREFERENCES_MAGIC)
        .ok_or_else(|| corrupt(tr!("设置文件格式无效", "The settings file is invalid")))?;
    if payload.len() != 1 {
        return Err(corrupt(tr!(
            "设置文件长度无效",
            "The settings file has an invalid length"
        )));
    }
    let flags = payload[0];
    if flags & !0b0011 != 0 {
        return Err(corrupt(tr!(
            "设置文件包含未知选项",
            "The settings file contains an unknown option"
        )));
    }
    let restore_startup = RestoreStartup::from_bits(flags).ok_or_else(|| {
        corrupt(tr!(
            "启动恢复策略无效",
            "The startup restoration strategy is invalid"
        ))
    })?;
    Ok(Preferences { restore_startup })
}

fn push_path(bytes: &mut Vec<u8>, path: &Path) -> io::Result<()> {
    let path = path_to_bytes(path)?;
    bytes.extend_from_slice(&(path.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&path);
    Ok(())
}

fn push_optional_path(bytes: &mut Vec<u8>, path: Option<&Path>) -> io::Result<()> {
    bytes.push(u8::from(path.is_some()));
    match path {
        Some(path) => push_path(bytes, path),
        None => {
            bytes.extend_from_slice(&0u32.to_le_bytes());
            Ok(())
        }
    }
}

fn push_path_list(bytes: &mut Vec<u8>, paths: &[PathBuf], max: usize) -> io::Result<()> {
    let paths = &paths[..paths.len().min(max)];
    bytes.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    for path in paths {
        push_path(bytes, path)?;
    }
    Ok(())
}

fn read_path_list(
    cursor: &mut Cursor<'_>,
    max: usize,
    label: &'static str,
) -> io::Result<Vec<PathBuf>> {
    let count = cursor.u32()? as usize;
    // Every path has at least a four-byte length prefix. Reject impossible or
    // oversized counts before allocating or iterating.
    if count > max || count > cursor.remaining() / 4 {
        return Err(corrupt(label));
    }
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        let len = cursor.u32()? as usize;
        if len == 0 || len > MAX_STORED_PATH_BYTES {
            return Err(corrupt(label));
        }
        let path = path_from_bytes(cursor.take(len)?)?;
        paths.push(path);
    }
    Ok(paths)
}

fn read_optional_path(cursor: &mut Cursor<'_>, label: &'static str) -> io::Result<Option<PathBuf>> {
    let has_path = cursor.u8()?;
    if has_path > 1 {
        return Err(corrupt(label));
    }
    let len = cursor.u32()? as usize;
    if len > MAX_STORED_PATH_BYTES {
        return Err(corrupt(label));
    }
    if has_path == 0 {
        if len != 0 {
            return Err(corrupt(label));
        }
        return Ok(None);
    }
    if len == 0 {
        return Err(corrupt(label));
    }
    Ok(Some(path_from_bytes(cursor.take(len)?)?))
}

fn encode_session(session: &Session) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(SESSION_MAGIC);
    push_optional_path(&mut bytes, session.workspace.as_deref())?;
    let open_files = &session.open_files[..session.open_files.len().min(MAX_SESSION_OPEN_FILES)];
    let active_file = session
        .active_file
        .as_deref()
        .filter(|active| open_files.iter().any(|path| path.as_path() == *active));
    push_path_list(&mut bytes, open_files, MAX_SESSION_OPEN_FILES)?;
    push_optional_path(&mut bytes, active_file)?;
    push_path_list(&mut bytes, &session.recent_files, MAX_SESSION_RECENT)?;
    let mut window_flags = 0u8;
    window_flags |= u8::from(session.focus_mode) << 0;
    window_flags |= u8::from(session.typewriter_mode) << 1;
    window_flags |= u8::from(session.sidebar_visible) << 2;
    bytes.push(window_flags);
    let sidebar_width = session
        .sidebar_width
        .filter(|width| width.is_finite() && *width > 0.);
    bytes.push(u8::from(sidebar_width.is_some()));
    bytes.extend_from_slice(&sidebar_width.unwrap_or_default().to_le_bytes());
    Ok(bytes)
}

fn decode_session(bytes: &[u8]) -> io::Result<Session> {
    if bytes.starts_with(SESSION_MAGIC) {
        decode_current_session(bytes)
    } else if bytes.starts_with(SESSION_MAGIC_V2) {
        decode_v2_session(bytes)
    } else if bytes.starts_with(SESSION_MAGIC_V1) {
        decode_v1_session(bytes)
    } else {
        Err(corrupt(tr!(
            "工作区恢复文件格式无效",
            "The workspace restoration file is invalid"
        )))
    }
}

fn decode_current_session(bytes: &[u8]) -> io::Result<Session> {
    let mut cursor = Cursor::new(bytes);
    cursor.expect(SESSION_MAGIC)?;
    let workspace = read_optional_path(
        &mut cursor,
        tr!(
            "工作区恢复标记无效",
            "The workspace restoration marker is invalid"
        ),
    )?;
    let open_files = read_path_list(
        &mut cursor,
        MAX_SESSION_OPEN_FILES,
        tr!("打开文件路径无效", "An open file path is invalid"),
    )?;
    let active_file = read_optional_path(
        &mut cursor,
        tr!("活动文件标记无效", "The active file marker is invalid"),
    )?;
    let recent_files = read_path_list(
        &mut cursor,
        MAX_SESSION_RECENT,
        tr!("最近文件路径无效", "A recent file path is invalid"),
    )?;
    let window_flags = cursor.u8()?;
    let has_sidebar_width = cursor.u8()?;
    let sidebar_width_bits = cursor.u32()?;
    expect_session_end(&cursor)?;
    if window_flags & !0b111 != 0 {
        return Err(corrupt(tr!(
            "工作区窗口状态包含未知选项",
            "The workspace window state contains an unknown option"
        )));
    }
    if has_sidebar_width > 1 || (has_sidebar_width == 0 && sidebar_width_bits != 0) {
        return Err(corrupt(tr!(
            "工作区侧边栏宽度标记无效",
            "The workspace sidebar width marker is invalid"
        )));
    }
    let sidebar_width = (has_sidebar_width == 1).then(|| f32::from_bits(sidebar_width_bits));
    if sidebar_width.is_some_and(|width| !width.is_finite() || width <= 0.) {
        return Err(corrupt(tr!(
            "工作区侧边栏宽度无效",
            "The workspace sidebar width is invalid"
        )));
    }
    Ok(Session {
        workspace,
        open_files,
        active_file,
        recent_files,
        focus_mode: window_flags & 0b001 != 0,
        typewriter_mode: window_flags & 0b010 != 0,
        sidebar_visible: window_flags & 0b100 != 0,
        sidebar_width,
    })
}

/// Decodes the v2 layout that shipped before window posture was added:
/// optional workspace, open tabs, optional active tab, then recents. The
/// path helpers keep the same length, NUL, count, and platform rules used by
/// the current reader.
fn decode_v2_session(bytes: &[u8]) -> io::Result<Session> {
    let mut cursor = Cursor::new(bytes);
    cursor.expect(SESSION_MAGIC_V2)?;
    let workspace = read_optional_path(
        &mut cursor,
        tr!(
            "工作区恢复标记无效",
            "The workspace restoration marker is invalid"
        ),
    )?;
    let open_files = read_path_list(
        &mut cursor,
        MAX_SESSION_OPEN_FILES,
        tr!("打开文件路径无效", "An open file path is invalid"),
    )?;
    let active_file = read_optional_path(
        &mut cursor,
        tr!("活动文件标记无效", "The active file marker is invalid"),
    )?;
    let recent_files = read_path_list(
        &mut cursor,
        MAX_SESSION_RECENT,
        tr!("最近文件路径无效", "A recent file path is invalid"),
    )?;
    expect_session_end(&cursor)?;
    Ok(legacy_session(
        workspace,
        open_files,
        active_file,
        recent_files,
    ))
}

/// v1 only stored the workspace and recents. Historical restore reopened the
/// recent list when no open-tab snapshot existed, so normalize that legacy
/// option into the current concrete tab list.
fn decode_v1_session(bytes: &[u8]) -> io::Result<Session> {
    let mut cursor = Cursor::new(bytes);
    cursor.expect(SESSION_MAGIC_V1)?;
    let workspace = read_optional_path(
        &mut cursor,
        tr!(
            "工作区恢复标记无效",
            "The workspace restoration marker is invalid"
        ),
    )?;
    let recent_files = read_path_list(
        &mut cursor,
        MAX_SESSION_RECENT,
        tr!("最近文件路径无效", "A recent file path is invalid"),
    )?;
    expect_session_end(&cursor)?;
    let open_files = recent_files.clone();
    Ok(legacy_session(workspace, open_files, None, recent_files))
}

/// Maps a legacy snapshot onto the current `Session` shape. Legacy files
/// carry no window posture, so the same defaults as a fresh session apply.
fn legacy_session(
    workspace: Option<PathBuf>,
    mut open_files: Vec<PathBuf>,
    active_file: Option<PathBuf>,
    mut recent_files: Vec<PathBuf>,
) -> Session {
    open_files.truncate(MAX_SESSION_OPEN_FILES);
    recent_files.truncate(MAX_SESSION_RECENT);
    Session {
        workspace,
        open_files,
        active_file,
        recent_files,
        ..Session::default()
    }
}

fn expect_session_end(cursor: &Cursor<'_>) -> io::Result<()> {
    if cursor.remaining() != 0 {
        return Err(corrupt(tr!(
            "工作区恢复数据有多余内容",
            "The workspace restoration data has trailing content"
        )));
    }
    Ok(())
}

fn write_atomic(data_dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    ensure_data_dir(data_dir)?;
    let mut temporary = tempfile::NamedTempFile::new_in(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(data_dir.join(name))?;
    sync_directory(data_dir)?;
    Ok(())
}

fn read_limited(path: PathBuf, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(corrupt(tr!(
            "恢复副本不是文件",
            "The recovery copy is not a file"
        )));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(corrupt(tr!(
            "恢复文件过大",
            "The recovery file is too large"
        )));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    fs::File::open(path)?
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(corrupt(tr!(
            "恢复文件读取时超过限制",
            "The recovery file exceeded the read limit"
        )));
    }
    Ok(Some(bytes))
}

fn corrupt(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> io::Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    validate_path_bytes(bytes)?;
    Ok(bytes.to_vec())
}

#[cfg(windows)]
fn path_to_bytes(path: &Path) -> io::Result<Vec<u8>> {
    use std::os::windows::ffi::OsStrExt;

    let mut bytes = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    validate_path_bytes(&bytes)?;
    Ok(bytes)
}

#[cfg(not(any(unix, windows)))]
fn path_to_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let bytes = path
        .to_str()
        .ok_or_else(|| corrupt(tr!("文件路径不是 UTF-8", "The file path is not UTF-8")))?
        .as_bytes();
    validate_path_bytes(bytes)?;
    Ok(bytes.to_vec())
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    validate_path_bytes(bytes)?;
    Ok(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    validate_path_bytes(bytes)?;
    let units = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&units)))
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: &[u8]) -> io::Result<PathBuf> {
    validate_path_bytes(bytes)?;
    std::str::from_utf8(bytes).map(PathBuf::from).map_err(|_| {
        corrupt(tr!(
            "恢复文件中的路径不是 UTF-8",
            "A path in the recovery file is not UTF-8"
        ))
    })
}

#[cfg(not(windows))]
fn validate_path_bytes(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(corrupt(tr!(
            "恢复文件中的路径为空",
            "A path in the recovery file is empty"
        )));
    }
    if bytes.len() > MAX_STORED_PATH_BYTES {
        return Err(corrupt(tr!(
            "恢复文件中的路径过长",
            "A path in the recovery file is too long"
        )));
    }
    if bytes.contains(&0) {
        return Err(corrupt(tr!(
            "恢复文件中的路径包含 NUL",
            "A path in the recovery file contains NUL"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn validate_path_bytes(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(corrupt(tr!(
            "恢复文件中的路径为空",
            "A path in the recovery file is empty"
        )));
    }
    if bytes.len() > MAX_STORED_PATH_BYTES {
        return Err(corrupt(tr!(
            "恢复文件中的路径过长",
            "A path in the recovery file is too long"
        )));
    }
    if bytes.len() % 2 != 0 {
        return Err(corrupt(tr!(
            "恢复文件中的路径无效",
            "A path in the recovery file is invalid"
        )));
    }
    if bytes
        .chunks_exact(2)
        .any(|pair| u16::from_le_bytes([pair[0], pair[1]]) == 0)
    {
        return Err(corrupt(tr!(
            "恢复文件中的路径包含 NUL",
            "A path in the recovery file contains NUL"
        )));
    }
    Ok(())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    fn expect(&mut self, expected: &[u8]) -> io::Result<()> {
        if self.take(expected.len())? != expected {
            return Err(corrupt(tr!(
                "恢复文件格式无效",
                "The recovery file is invalid"
            )));
        }
        Ok(())
    }

    fn take(&mut self, length: usize) -> io::Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(length)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| corrupt(tr!("恢复文件被截断", "The recovery file is truncated")))?;
        let bytes = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("exactly four bytes"),
        ))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("exactly eight bytes"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preserved_artifacts(data_dir: &Path, stem: &str) -> Vec<PathBuf> {
        let prefix = format!("{stem}.preserved-");
        fs::read_dir(data_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.starts_with(&prefix))
            })
            .collect()
    }

    #[test]
    fn scan_is_stable_bounded_and_excludes_hidden_symlinks_and_unsupported_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("notes/deep")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".private")).unwrap();
        fs::write(root.join("b.md"), "b").unwrap();
        fs::write(root.join("a.MD"), "a").unwrap();
        fs::write(root.join("notes/中文.markdown"), "中文").unwrap();
        fs::write(root.join("notes/deep/plain.txt"), "plain").unwrap();
        fs::write(root.join("notes/deep/ignored.docx"), "ignored").unwrap();
        fs::write(root.join(".git/secret.md"), "secret").unwrap();
        fs::write(root.join(".private/secret.md"), "secret").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root, root.join("notes/loop")).unwrap();
            std::os::unix::fs::symlink(root.join("a.MD"), root.join("linked.md")).unwrap();
        }

        let entries = scan(root).unwrap();
        let relative = entries
            .iter()
            .map(|entry| entry.relative.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(relative.contains(&"a.MD".to_owned()));
        assert!(relative.contains(&"notes".to_owned()));
        assert!(relative.contains(&"notes/中文.markdown".to_owned()));
        assert!(relative.contains(&"notes/deep/plain.txt".to_owned()));
        assert!(!relative.iter().any(|path| path.contains(".git")));
        assert!(!relative.iter().any(|path| path.contains(".private")));
        assert!(!relative.iter().any(|path| path.ends_with("ignored.docx")));
        #[cfg(unix)]
        {
            assert!(!relative.iter().any(|path| path.contains("loop")));
            assert!(!relative.iter().any(|path| path == "linked.md"));
        }
        let canonical_root = root.canonicalize().unwrap();
        assert!(
            entries
                .iter()
                .all(|entry| entry.path.starts_with(&canonical_root))
        );
        let dir_position = entries
            .iter()
            .position(|entry| entry.relative == Path::new("notes") && entry.is_dir)
            .unwrap();
        let child_position = entries
            .iter()
            .position(|entry| entry.relative == Path::new("notes/中文.markdown"))
            .unwrap();
        assert!(dir_position < child_position);
    }

    #[test]
    fn search_reports_one_based_lines_bom_crlf_and_respects_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(
            root.join("note.md"),
            "\u{feff}第一行\r\n目标内容\r\n目标内容二\r\n  more\tTARGET  \r\n",
        )
        .unwrap();
        fs::write(root.join(".git/secret.md"), "目标内容\n").unwrap();
        fs::write(root.join("readme.txt"), "目标内容\n").unwrap();

        let results = search(root, "目标", 20).unwrap();
        assert_eq!(results.len(), 3);
        let markdown = results
            .iter()
            .filter(|result| result.path.ends_with("note.md"))
            .collect::<Vec<_>>();
        assert_eq!(markdown.len(), 2);
        assert_eq!(markdown[0].line, 2);
        assert_eq!(markdown[0].preview, "目标内容");
        assert_eq!(markdown[1].line, 3);
        let plain = results
            .iter()
            .find(|result| result.path.ends_with("readme.txt"))
            .unwrap();
        assert_eq!(plain.line, 1);
        assert!(results[0].path.starts_with(root.canonicalize().unwrap()));

        let results = search(root, "目标", 1).unwrap();
        assert_eq!(results.len(), 1);
        let results = search(root, "target", 1).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, 4);
        assert_eq!(results[0].preview, "more TARGET");
        assert!(search(root, "   ", 10).unwrap().is_empty());
    }

    #[test]
    fn search_skips_invalid_utf8_and_previews_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("binary.md"), b"needle\xff\n").unwrap();
        fs::write(
            root.join("partly-binary.md"),
            b"needle first\nneedle \xff\n",
        )
        .unwrap();
        fs::write(
            root.join("long.md"),
            format!("needle {}\n", "字".repeat(500)),
        )
        .unwrap();

        let results = search(root, "needle", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].path,
            root.join("long.md").canonicalize().unwrap()
        );
        assert!(results[0].preview.chars().count() <= MAX_PREVIEW_CHARS + 1);
        assert!(results[0].preview.ends_with('…'));
    }

    #[test]
    fn session_restore_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("recovery");
        let mut session = Session {
            workspace: Some(PathBuf::from("/tmp/我的工作区")),
            open_files: vec![PathBuf::from("/tmp/b.md"), PathBuf::from("/tmp/a.md")],
            active_file: Some(PathBuf::from("/tmp/a.md")),
            recent_files: vec![PathBuf::from("/tmp/a.md")],
            ..Session::default()
        };
        remember_recent(&mut session, Path::new("/tmp/b.md"), 2);
        remember_recent(&mut session, Path::new("/tmp/a.md"), 2);
        remember_recent(&mut session, Path::new("/tmp/c.md"), 2);
        assert_eq!(
            session.recent_files,
            vec![PathBuf::from("/tmp/c.md"), PathBuf::from("/tmp/a.md")]
        );
        write_session_in(&data, &session).unwrap();
        assert!(
            fs::read(data.join(SESSION_FILE))
                .unwrap()
                .starts_with(SESSION_MAGIC)
        );
        assert_eq!(read_session_in(&data).unwrap(), Some(session));
    }

    #[test]
    fn app_data_dir_resolution_uses_one_environment_contract() {
        let home = OsStr::new("test-home");
        let configured = OsStr::new("test-configured");
        let directories = AppDataDirEnvironment {
            configured: Some(configured),
            #[cfg(all(unix, not(target_os = "macos")))]
            xdg_data_home: Some(OsStr::new("test-xdg")),
            #[cfg(windows)]
            local_app_data: Some(OsStr::new("test-local")),
            #[cfg(windows)]
            app_data: Some(OsStr::new("test-roaming")),
            home: Some(home),
        };
        assert_eq!(
            resolve_app_data_dir(&directories).unwrap(),
            PathBuf::from(configured)
        );

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let xdg = AppDataDirEnvironment {
                configured: Some(OsStr::new("")),
                xdg_data_home: Some(OsStr::new("test-xdg")),
                home: Some(home),
            };
            assert_eq!(
                resolve_app_data_dir(&xdg).unwrap(),
                PathBuf::from("test-xdg").join("Inkling")
            );
        }
        #[cfg(windows)]
        {
            let local = AppDataDirEnvironment {
                configured: Some(OsStr::new("")),
                local_app_data: Some(OsStr::new("test-local")),
                app_data: Some(OsStr::new("test-roaming")),
                home: Some(home),
            };
            assert_eq!(
                resolve_app_data_dir(&local).unwrap(),
                PathBuf::from("test-local").join("Inkling")
            );
        }

        let fallback = AppDataDirEnvironment {
            configured: Some(OsStr::new("")),
            #[cfg(all(unix, not(target_os = "macos")))]
            xdg_data_home: Some(OsStr::new("")),
            #[cfg(windows)]
            local_app_data: Some(OsStr::new("")),
            #[cfg(windows)]
            app_data: None,
            home: Some(home),
        };
        #[cfg(target_os = "macos")]
        assert_eq!(
            resolve_app_data_dir(&fallback).unwrap(),
            PathBuf::from(home).join("Library/Application Support/Inkling")
        );
        #[cfg(windows)]
        assert_eq!(
            resolve_app_data_dir(&fallback).unwrap(),
            PathBuf::from(home).join("AppData/Local/Inkling")
        );
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(
            resolve_app_data_dir(&fallback).unwrap(),
            PathBuf::from(home).join(".local/share/Inkling")
        );

        let missing_home = AppDataDirEnvironment {
            configured: Some(OsStr::new("")),
            #[cfg(all(unix, not(target_os = "macos")))]
            xdg_data_home: None,
            #[cfg(windows)]
            local_app_data: None,
            #[cfg(windows)]
            app_data: None,
            home: None,
        };
        assert_eq!(
            resolve_app_data_dir(&missing_home).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn session_round_trip_preserves_tab_and_window_state() {
        let empty_snapshot = Session {
            open_files: Vec::new(),
            ..Session::default()
        };
        assert_eq!(
            decode_session(&encode_session(&empty_snapshot).unwrap()).unwrap(),
            empty_snapshot
        );

        let populated = Session {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            open_files: vec![
                PathBuf::from("/tmp/workspace/a.md"),
                PathBuf::from("/tmp/workspace/b.md"),
            ],
            active_file: Some(PathBuf::from("/tmp/workspace/b.md")),
            recent_files: vec![PathBuf::from("/tmp/workspace/a.md")],
            focus_mode: true,
            typewriter_mode: true,
            sidebar_visible: false,
            sidebar_width: Some(204.5),
        };
        assert_eq!(
            decode_session(&encode_session(&populated).unwrap()).unwrap(),
            populated
        );
    }

    fn push_legacy_path(bytes: &mut Vec<u8>, path: &Path) {
        let encoded = path_to_bytes(path).unwrap();
        bytes.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&encoded);
    }

    fn push_legacy_optional_path(bytes: &mut Vec<u8>, path: Option<&Path>) {
        match path {
            Some(path) => {
                bytes.push(1);
                push_legacy_path(bytes, path);
            }
            None => {
                bytes.push(0);
                bytes.extend_from_slice(&0u32.to_le_bytes());
            }
        }
    }

    fn push_legacy_path_list(bytes: &mut Vec<u8>, paths: &[PathBuf]) {
        bytes.extend_from_slice(&(paths.len() as u32).to_le_bytes());
        for path in paths {
            push_legacy_path(bytes, path);
        }
    }

    /// Serializes the historical v2 wire layout directly instead of deriving
    /// it from the current v3 encoder.
    fn legacy_v2_bytes(
        workspace: Option<&Path>,
        open_files: &[PathBuf],
        active_file: Option<&Path>,
        recent_files: &[PathBuf],
    ) -> Vec<u8> {
        let mut bytes = SESSION_MAGIC_V2.to_vec();
        push_legacy_optional_path(&mut bytes, workspace);
        push_legacy_path_list(&mut bytes, open_files);
        push_legacy_optional_path(&mut bytes, active_file);
        push_legacy_path_list(&mut bytes, recent_files);
        bytes
    }

    fn legacy_v1_bytes(workspace: Option<&Path>, recent_files: &[PathBuf]) -> Vec<u8> {
        let mut bytes = SESSION_MAGIC_V1.to_vec();
        push_legacy_optional_path(&mut bytes, workspace);
        push_legacy_path_list(&mut bytes, recent_files);
        bytes
    }

    #[cfg(unix)]
    fn hex_bytes(text: &str) -> Vec<u8> {
        let digits = text
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect::<Vec<_>>();
        assert_eq!(digits.len() % 2, 0, "hex fixture has an odd digit count");
        digits
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn legacy_v2_fixture_session() -> Session {
        let workspace = PathBuf::from("/Users/ada/Notes");
        Session {
            workspace: Some(workspace.clone()),
            open_files: vec![workspace.join("daily.md"), workspace.join("ideas.md")],
            active_file: Some(workspace.join("ideas.md")),
            recent_files: vec![
                workspace.join("ideas.md"),
                workspace.join("daily.md"),
                workspace.join("project-weekly-summary-2026-12.md"),
                workspace.join("archive.md"),
            ],
            ..Session::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn session_v2_golden_fixture_decodes_exact_macos_layout() {
        // Exact 277-byte payload matching the installed pre-v3 state size:
        // magic, workspace, two open tabs, active tab, four recents.
        let fixture = hex_bytes(concat!(
            "00696e6b6c696e672d73657373696f6e0201100000002f55736572732f6164612f4e6f746573020000001900",
            "00002f55736572732f6164612f4e6f7465732f6461696c792e6d64190000002f55736572732f6164612f4e6f",
            "7465732f69646561732e6d6401190000002f55736572732f6164612f4e6f7465732f69646561732e6d640400",
            "0000190000002f55736572732f6164612f4e6f7465732f69646561732e6d64190000002f55736572732f6164",
            "612f4e6f7465732f6461696c792e6d64320000002f55736572732f6164612f4e6f7465732f70726f6a656374",
            "2d7765656b6c792d73756d6d6172792d323032362d31322e6d641b0000002f55736572732f6164612f4e6f74",
            "65732f617263686976652e6d64",
        ));
        assert_eq!(fixture.len(), 277);
        assert_eq!(
            decode_session(&fixture).unwrap(),
            legacy_v2_fixture_session()
        );
    }

    #[test]
    fn session_v2_independent_fixture_restores_and_upgrades_after_successful_write() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let expected = legacy_v2_fixture_session();
        let legacy = legacy_v2_bytes(
            expected.workspace.as_deref(),
            &expected.open_files,
            expected.active_file.as_deref(),
            &expected.recent_files,
        );
        let session_path = data.join(SESSION_FILE);
        fs::write(&session_path, &legacy).unwrap();

        let store = StateStore::at(&data);
        let SessionStartup::Loaded(Some(restored)) = store.read_session_for_startup().unwrap()
        else {
            panic!("expected the legacy session to load at startup");
        };
        assert_eq!(restored, expected);
        assert_eq!(
            fs::read(&session_path).unwrap(),
            legacy,
            "startup restore must not rewrite the legacy bytes"
        );

        store.write_session(&expected).unwrap();
        let upgraded = fs::read(&session_path).unwrap();
        assert!(upgraded.starts_with(SESSION_MAGIC));
        assert!(!upgraded.starts_with(SESSION_MAGIC_V2));
        assert_eq!(read_session_in(&data).unwrap(), Some(expected));
    }

    #[test]
    fn session_v2_upgrade_failure_preserves_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let expected = legacy_v2_fixture_session();
        let legacy = legacy_v2_bytes(
            expected.workspace.as_deref(),
            &expected.open_files,
            expected.active_file.as_deref(),
            &expected.recent_files,
        );
        let session_path = data.join(SESSION_FILE);
        fs::write(&session_path, &legacy).unwrap();

        let unencodable = Session {
            recent_files: vec![PathBuf::from("bad\0path.md")],
            ..Session::default()
        };
        let error = write_session_in(&data, &unencodable).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            fs::read(&session_path).unwrap(),
            legacy,
            "a failed v3 upgrade must leave the v2 snapshot intact"
        );
        assert!(
            fs::read(&session_path)
                .unwrap()
                .starts_with(SESSION_MAGIC_V2)
        );
    }

    #[test]
    fn session_v2_corruption_is_rejected_and_quarantined() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        ensure_data_dir(&data).unwrap();
        let session_path = data.join(SESSION_FILE);
        let truncated = [SESSION_MAGIC_V2, b"\x01\x05\x00".as_slice()].concat();
        fs::write(&session_path, &truncated).unwrap();
        assert_eq!(
            read_session_in(&data).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let store = StateStore::at(&data);
        let SessionStartup::Preserved { path, error } = store.read_session_for_startup().unwrap()
        else {
            panic!("expected the damaged v2 session to be backed up");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), truncated);
        assert!(!session_path.exists());

        fs::write(&session_path, &truncated).unwrap();
        let error = write_session_in(&data, &Session::default()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&session_path).unwrap(), truncated);
    }

    #[test]
    fn session_v2_rejects_oversized_lists_paths_and_trailing_data() {
        let mut too_many = SESSION_MAGIC_V2.to_vec();
        push_legacy_optional_path(&mut too_many, None);
        too_many.extend_from_slice(&((MAX_SESSION_OPEN_FILES as u32) + 1).to_le_bytes());
        assert!(decode_session(&too_many).is_err());

        let mut too_long = SESSION_MAGIC_V2.to_vec();
        push_legacy_optional_path(&mut too_long, None);
        too_long.extend_from_slice(&1u32.to_le_bytes());
        too_long.extend_from_slice(&((MAX_STORED_PATH_BYTES as u32) + 1).to_le_bytes());
        assert!(decode_session(&too_long).is_err());

        let expected = legacy_v2_fixture_session();
        let mut trailing = legacy_v2_bytes(
            expected.workspace.as_deref(),
            &expected.open_files,
            expected.active_file.as_deref(),
            &expected.recent_files,
        );
        trailing.push(0);
        assert!(decode_session(&trailing).is_err());
    }

    #[test]
    fn session_v1_fixture_normalizes_missing_tabs_to_recents() {
        let workspace = PathBuf::from("/Users/ada/Notes");
        let recents = vec![workspace.join("daily.md"), workspace.join("ideas.md")];
        let legacy = legacy_v1_bytes(Some(&workspace), &recents);
        let decoded = decode_session(&legacy).unwrap();
        assert_eq!(decoded.workspace.as_deref(), Some(workspace.as_path()));
        assert_eq!(decoded.open_files, recents);
        assert_eq!(decoded.active_file, None);
        assert_eq!(decoded.recent_files, recents);
        assert_eq!(decoded.focus_mode, Session::default().focus_mode);
        assert_eq!(decoded.typewriter_mode, Session::default().typewriter_mode);
        assert_eq!(decoded.sidebar_visible, Session::default().sidebar_visible);
        assert_eq!(decoded.sidebar_width, Session::default().sidebar_width);
    }

    #[test]
    fn session_v2_empty_tabs_stay_empty_instead_of_falling_back_to_recents() {
        let recents = vec![
            PathBuf::from("/Users/ada/Notes/daily.md"),
            PathBuf::from("/Users/ada/Notes/ideas.md"),
        ];
        let legacy = legacy_v2_bytes(None, &[], None, &recents);
        let decoded = decode_session(&legacy).unwrap();
        assert!(decoded.open_files.is_empty());
        assert_eq!(decoded.active_file, None);
        assert_eq!(decoded.recent_files, recents);
    }

    #[test]
    fn session_writes_preserve_newer_and_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("session versions");
        ensure_data_dir(&data).unwrap();
        let path = data.join(SESSION_FILE);
        let session = Session::default();

        let cases = [
            (
                [SESSION_FORMAT_PREFIX, &[SESSION_VERSION + 1]].concat(),
                io::ErrorKind::Unsupported,
            ),
            (
                [SESSION_MAGIC, b"truncated".as_slice()].concat(),
                io::ErrorKind::InvalidData,
            ),
            (b"foreign session data".to_vec(), io::ErrorKind::InvalidData),
        ];
        for (existing, expected) in cases {
            fs::write(&path, &existing).unwrap();
            let error = write_session_in(&data, &session).unwrap_err();
            assert_eq!(error.kind(), expected);
            assert_eq!(fs::read(&path).unwrap(), existing);
        }
    }

    #[test]
    fn startup_backs_up_corrupt_session_and_preserves_unsupported_version() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        let session_path = data.join(SESSION_FILE);
        let store = StateStore::at(data);
        let incompatible = [SESSION_FORMAT_PREFIX, &[SESSION_VERSION + 1]].concat();
        fs::write(&session_path, &incompatible).unwrap();
        assert_eq!(
            store.read_session_for_startup().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(fs::read(&session_path).unwrap(), incompatible);

        let corrupt = [SESSION_MAGIC, b"truncated"].concat();
        fs::write(&session_path, &corrupt).unwrap();
        let SessionStartup::Preserved { path, .. } = store.read_session_for_startup().unwrap()
        else {
            panic!("expected the damaged session to be backed up");
        };
        assert_eq!(fs::read(path).unwrap(), corrupt);
        assert!(!session_path.exists());
        let session = Session::default();
        store.write_session(&session).unwrap();
        assert_eq!(store.read_session().unwrap(), Some(session));
    }

    #[test]
    fn session_rejects_invalid_sidebar_width_payloads() {
        let mut missing = encode_session(&Session::default()).unwrap();
        let width_start = missing.len() - 5;
        missing[width_start] = 0;
        missing[width_start + 1] = 1;
        assert!(decode_session(&missing).is_err());

        let mut non_finite = encode_session(&Session::default()).unwrap();
        let width_start = non_finite.len() - 5;
        non_finite[width_start] = 1;
        non_finite[width_start + 1..].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode_session(&non_finite).is_err());
    }

    #[test]
    fn session_lists_are_truncated_on_write() {
        let paths = (0..=MAX_SESSION_OPEN_FILES)
            .map(|index| PathBuf::from(format!("/tmp/open-{index}.md")))
            .collect::<Vec<_>>();
        let recents = (0..=MAX_SESSION_RECENT)
            .map(|index| PathBuf::from(format!("/tmp/recent-{index}.md")))
            .collect::<Vec<_>>();
        let session = Session {
            open_files: paths.clone(),
            active_file: paths.last().cloned(),
            recent_files: recents,
            ..Session::default()
        };

        let bytes = encode_session(&session).unwrap();
        let decoded = decode_session(&bytes).unwrap();
        assert_eq!(decoded.open_files, paths[..MAX_SESSION_OPEN_FILES]);
        assert_eq!(decoded.active_file, None);
        assert_eq!(decoded.recent_files.len(), MAX_SESSION_RECENT);
        assert_eq!(decoded.recent_files[0], PathBuf::from("/tmp/recent-0.md"));
    }

    #[test]
    fn recent_workspaces_persist_mru_order_with_canonical_dedup_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("app data");
        let roots = (0..12)
            .map(|index| {
                let path = dir.path().join(format!("workspace-{index}"));
                fs::create_dir(&path).unwrap();
                path
            })
            .collect::<Vec<_>>();

        for root in &roots {
            remember_recent_workspace_in(&data, root).unwrap();
        }
        let mut expected = roots[2..]
            .iter()
            .rev()
            .map(|path| path.canonicalize().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(read_recent_workspaces_in(&data).unwrap(), expected);

        let most_recent = roots[5].canonicalize().unwrap();
        expected.retain(|path| path != &most_recent);
        expected.insert(0, most_recent);
        let updated = remember_recent_workspace_in(&data, &roots[5]).unwrap();
        assert_eq!(updated, expected);
        assert_eq!(read_recent_workspaces_in(&data).unwrap(), expected);
        assert_eq!(updated.len(), MAX_RECENT_WORKSPACES);
        assert!(!data.join(SESSION_FILE).exists());
    }

    #[test]
    fn recent_workspaces_keep_missing_paths_for_clear_switch_errors() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("app data");
        let root = dir.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let stored = remember_recent_workspace_in(&data, &root).unwrap();
        fs::remove_dir(&root).unwrap();

        assert_eq!(read_recent_workspaces_in(&data).unwrap(), stored);
    }

    #[cfg(unix)]
    #[test]
    fn recent_workspaces_deduplicate_symlink_aliases_and_reject_non_directories() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("app data");
        let root = dir.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let alias = dir.path().join("workspace alias");
        symlink(&root, &alias).unwrap();

        remember_recent_workspace_in(&data, &root).unwrap();
        let paths = remember_recent_workspace_in(&data, &alias).unwrap();
        assert_eq!(paths, vec![root.canonicalize().unwrap()]);

        let file = dir.path().join("note.md");
        fs::write(&file, "note").unwrap();
        assert_eq!(
            remember_recent_workspace_in(&data, &file)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(read_recent_workspaces_in(&data).unwrap(), paths);
    }

    #[test]
    fn recent_workspace_record_rejects_corruption_without_touching_session() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("app data");
        let session = Session {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            open_files: vec![PathBuf::from("/tmp/workspace/note.md")],
            active_file: Some(PathBuf::from("/tmp/workspace/note.md")),
            ..Session::default()
        };
        let session_bytes = encode_session(&session).unwrap();
        ensure_data_dir(&data).unwrap();
        fs::write(data.join(SESSION_FILE), &session_bytes).unwrap();
        fs::write(data.join(RECENT_WORKSPACES_FILE), b"broken").unwrap();

        assert_eq!(
            read_recent_workspaces_in(&data).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(read_session_in(&data).unwrap(), Some(session));
    }

    #[test]
    fn session_round_trip_reopens_only_tabs_with_their_order_and_active() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("session");
        let root = dir.path().join("workspace");
        fs::create_dir_all(root.join("notes")).unwrap();
        let home = root.join("home.zh-en.md");
        let reference = root.join("notes/reference-and-anchors.md");
        let readme = root.join("README.md");
        let closed = root.join("ime-long.md");
        for path in [&home, &reference, &readme, &closed] {
            fs::write(path, "note").unwrap();
        }

        let mut session = Session::default();
        session.workspace = Some(root.clone());
        // ime-long.md was opened earlier and closed, so it remains a recent.
        session.recent_files.push(closed.clone());
        update_session_files(
            &mut session,
            &[home.clone(), reference.clone(), readme.clone()],
            Some(&reference),
        );
        write_session_in(&data, &session).unwrap();
        let restored = read_session_in(&data).unwrap().unwrap();

        assert_eq!(
            session_restore_files(&restored, |path| path.is_file()),
            vec![home, reference.clone(), readme],
            "closed ime-long.md stays closed and tab order survives"
        );
        assert_eq!(restored.active_file.as_deref(), Some(reference.as_path()));
        assert!(
            restored.recent_files.contains(&closed),
            "a closed file remains available in the Recent menu"
        );
    }

    #[test]
    fn session_save_leaves_unsaved_recovery_snapshot_intact() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("session-and-recovery");
        let unsaved = PathBuf::from("/workspace/README.md");
        let recovery = Recovery {
            workspace: Some(PathBuf::from("/workspace")),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: Some(unsaved.clone()),
                text: "# 未保存的修改".to_owned(),
                format: Format::default(),
            }],
        };
        write_recovery_in(&data, &recovery).unwrap();

        let mut session = Session::default();
        session.workspace = Some(PathBuf::from("/workspace"));
        update_session_files(&mut session, &[unsaved.clone()], Some(&unsaved));
        write_session_in(&data, &session).unwrap();

        assert_eq!(read_recovery_in(&data).unwrap(), Some(recovery));
        assert_eq!(
            session_restore_files(&read_session_in(&data).unwrap().unwrap(), |_| true),
            vec![unsaved]
        );
    }

    #[test]
    fn workspace_paste_copies_file_and_directory_without_overwriting() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        fs::create_dir_all(p.join("docs/nested")).unwrap();
        fs::create_dir(p.join("destination")).unwrap();
        fs::write(p.join("docs/nested/notes.md"), b"notes").unwrap();
        fs::write(p.join("destination/notes.md"), b"keep").unwrap();
        let before = p.join("docs/nested/notes.md");
        let duplicate = copy_entry(
            p,
            Path::new("docs/nested/notes.md"),
            Path::new("docs/nested"),
        )
        .unwrap();
        assert_ne!(before.file_name(), duplicate.file_name());
        assert_eq!(fs::read(duplicate).unwrap(), b"notes");
        assert_eq!(
            copy_entry(
                p,
                Path::new("docs/nested/notes.md"),
                Path::new("destination")
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(p.join("destination/notes.md")).unwrap(), b"keep");
        assert!(copy_entry(p, Path::new("docs"), Path::new("docs/nested")).is_err());
        let tree = copy_entry(p, Path::new("docs"), Path::new("destination")).unwrap();
        assert_eq!(fs::read(tree.join("nested/notes.md")).unwrap(), b"notes");
        let root_copy = copy_entry(p, Path::new("docs/nested/notes.md"), Path::new("")).unwrap();
        assert_eq!(fs::read(root_copy).unwrap(), b"notes");
        assert!(copy_entry(p, Path::new(""), Path::new("")).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn workspace_paste_rejects_symlinks_and_cleans_partial_directory() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        fs::create_dir(p.join("docs")).unwrap();
        fs::create_dir(p.join("destination")).unwrap();
        fs::write(p.join("docs/a.md"), b"note").unwrap();
        std::os::unix::fs::symlink(p.join("docs/a.md"), p.join("docs/c.md")).unwrap();
        assert!(copy_entry(p, Path::new("docs"), Path::new("destination")).is_err());
        assert!(!p.join("destination/docs").exists());
        assert_eq!(fs::read(p.join("docs/a.md")).unwrap(), b"note");
    }

    #[test]
    fn file_actions_are_no_clobber_and_move_reversibly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("notes/archive")).unwrap();
        fs::write(root.join("notes/archive/original.md"), "原始内容").unwrap();

        let created = create_note(root, Path::new("notes/新笔记.md")).unwrap();
        assert_eq!(
            created,
            root.join("notes/新笔记.md").canonicalize().unwrap()
        );
        assert_eq!(fs::read(&created).unwrap(), b"");
        assert!(create_note(root, Path::new("notes/新笔记.md")).is_err());
        assert_eq!(fs::read(&created).unwrap(), b"");

        create_folder(root, Path::new("drafts/2026")).unwrap();
        assert!(create_folder(root, Path::new("drafts/2026")).is_err());
        rename_entry_with_notice(
            root,
            Path::new("notes/新笔记.md"),
            Path::new("drafts/2026/已移动.md"),
        )
        .unwrap();
        assert!(!root.join("notes/新笔记.md").exists());
        assert!(root.join("drafts/2026/已移动.md").is_file());

        rename_entry_with_notice(
            root,
            Path::new("notes/archive"),
            Path::new("drafts/archive"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("drafts/archive/original.md")).unwrap(),
            "原始内容"
        );
        assert!(!root.join("notes/archive").exists());

        fs::write(root.join("drafts/occupied"), "keep").unwrap();
        assert!(
            rename_entry_with_notice(
                root,
                Path::new("drafts/archive"),
                Path::new("drafts/occupied")
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(root.join("drafts/archive/original.md")).unwrap(),
            "原始内容"
        );
        assert_eq!(
            fs::read_to_string(root.join("drafts/occupied")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_actions_reject_symlinks_escape_and_reserved_state_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.md"), "outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();

        assert!(create_note(root, Path::new("linked/new.md")).is_err());
        assert!(create_note(root, Path::new("../escape.md")).is_err());
        assert!(create_note(root, Path::new("/absolute.md")).is_err());
        assert!(create_note(root, Path::new(".inkling/new.md")).is_err());
        assert!(rename_entry_with_notice(root, Path::new("linked"), Path::new("moved")).is_err());
        assert!(recycle_entry(root, Path::new("")).is_err());
        assert!(recycle_entry(root, Path::new("linked")).is_err());
        assert!(recycle_entry(root, Path::new("linked/outside.md")).is_err());
        assert!(recycle_entry(root, Path::new(".inkling")).is_err());
        assert!(fs::exists(outside.path().join("outside.md")).unwrap());
        assert!(!outside.path().join("new.md").exists());
        assert!(root.join("linked").exists());
    }

    #[test]
    fn multi_document_recovery_is_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("recovery");
        let first = Recovery {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active: Some(1),
            documents: vec![
                RecoveryDocument {
                    path: Some(PathBuf::from("/tmp/workspace/a.md")),
                    text: "# A".into(),
                    format: Format::from_recovery_bits(3).unwrap(),
                },
                RecoveryDocument {
                    path: None,
                    text: "未命名 B".into(),
                    format: Format::default(),
                },
            ],
        };
        write_recovery_in(&data, &first).unwrap();
        assert_eq!(read_recovery_in(&data).unwrap(), Some(first.clone()));

        let second = Recovery {
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: None,
                text: "newer complete snapshot".into(),
                format: Format::default(),
            }],
            ..first
        };
        write_recovery_in(&data, &second).unwrap();
        assert_eq!(read_recovery_in(&data).unwrap(), Some(second));
        assert!(!data.join(RECOVERY_FILE).with_extension("tmp").exists());

        clear_recovery_in(&data).unwrap();
        assert_eq!(read_recovery_in(&data).unwrap(), None);
    }

    #[test]
    fn startup_restores_valid_recovery_and_quarantines_corrupt_files_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("recovery");
        let valid = Recovery {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: Some(PathBuf::from("/tmp/workspace/a.md")),
                text: "safe snapshot".into(),
                format: Format::default(),
            }],
        };
        write_recovery_in(&data, &valid).unwrap();
        assert!(matches!(
            read_recovery_for_startup_in(&data).unwrap(),
            RecoveryStartup::Loaded(Some(recovery)) if recovery == valid
        ));
        assert!(preserved_artifacts(&data, RECOVERY_FILE).is_empty());

        let first_corrupt = b"not an inkling recovery snapshot; preserve these bytes";
        fs::write(data.join(RECOVERY_FILE), first_corrupt).unwrap();
        let RecoveryStartup::Preserved { path, error } =
            read_recovery_for_startup_in(&data).unwrap()
        else {
            panic!("expected the corrupt copy to be preserved and reported");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!data.join(RECOVERY_FILE).exists());
        let first_backups = preserved_artifacts(&data, RECOVERY_FILE);
        assert_eq!(first_backups.len(), 1);
        assert_eq!(first_backups[0], path);
        assert_eq!(fs::read(&first_backups[0]).unwrap(), first_corrupt);

        let second_corrupt = b"a second damaged snapshot";
        fs::write(data.join(RECOVERY_FILE), second_corrupt).unwrap();
        assert!(matches!(
            read_recovery_for_startup_in(&data).unwrap(),
            RecoveryStartup::Preserved { .. }
        ));
        let backups = preserved_artifacts(&data, RECOVERY_FILE);
        assert_eq!(backups.len(), 2, "each damaged file keeps a unique name");
        let preserved = backups
            .iter()
            .map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>();
        assert!(preserved.contains(&first_corrupt.to_vec()));
        assert!(preserved.contains(&second_corrupt.to_vec()));

        let next = Recovery {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: None,
                text: "autosave can continue".into(),
                format: Format::default(),
            }],
        };
        write_recovery_in(&data, &next).unwrap();
        assert_eq!(read_recovery_in(&data).unwrap(), Some(next.clone()));
        assert!(matches!(
            read_recovery_for_startup_in(&data).unwrap(),
            RecoveryStartup::Loaded(Some(recovery)) if recovery == next
        ));
        assert_eq!(preserved_artifacts(&data, RECOVERY_FILE).len(), 2);
    }

    #[test]
    fn startup_io_error_does_not_move_a_valid_recovery_file() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let snapshot = Recovery {
            workspace: None,
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: None,
                text: "valid draft".into(),
                format: Format::default(),
            }],
        };
        write_recovery_in(data, &snapshot).unwrap();
        let read_error =
            Err::<Option<Recovery>, _>(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(
            finish_state_startup(data, RECOVERY_FILE, read_error)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(read_recovery_in(data).unwrap(), Some(snapshot));
        assert!(preserved_artifacts(data, RECOVERY_FILE).is_empty());
    }

    #[test]
    fn recovery_rejects_invalid_active_and_counts_without_touching_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("recovery");
        let invalid = Recovery {
            workspace: None,
            active: Some(1),
            documents: vec![RecoveryDocument {
                path: None,
                text: "one".into(),
                format: Format::default(),
            }],
        };
        assert!(write_recovery_in(&data, &invalid).is_err());
        assert!(!data.join(RECOVERY_FILE).exists());
        assert!(
            write_recovery_in(
                &data,
                &Recovery {
                    workspace: None,
                    active: None,
                    documents: Vec::new(),
                }
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_rejects_non_utf8_names_for_ui_safety() {
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("normal.md"), "ok").unwrap();
        if fs::write(
            root.join(std::ffi::OsString::from_vec(b"bad\xff.md".to_vec())),
            "no",
        )
        .is_err()
        {
            // Some macOS configurations refuse non-UTF-8 names at the VFS
            // layer. There is then no unsafe name for `scan` to expose.
            return;
        }
        let entries = scan(root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative, Path::new("normal.md"));
    }

    #[test]
    fn fuzzy_quick_open_prefers_basename_and_reports_highlights() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("notes/archive")).unwrap();
        fs::write(root.join("notes/alpha-guide.md"), "a").unwrap();
        fs::write(root.join("guide.md"), "g").unwrap();
        fs::write(root.join("reference.md"), "r").unwrap();
        fs::write(root.join("notes/archive/old.md"), "o").unwrap();

        let entries = scan(root).unwrap();
        let results = quick_open(&entries, "GUIDE", 10);
        assert_eq!(
            results[0].entry.relative,
            Path::new("guide.md"),
            "exact basename should outrank a path segment"
        );
        assert!(results.iter().all(|result| !result.entry.is_dir));
        assert_eq!(
            results[0]
                .highlights
                .iter()
                .map(|&offset| &"guide.md"[offset..offset + 1])
                .collect::<String>(),
            "guide"
        );
        assert_eq!(
            quick_open(&entries, "guide", 1)[0].entry.relative,
            Path::new("guide.md")
        );
        assert_eq!(quick_open(&entries, "", 1).len(), 1);
        assert!(quick_open(&entries, "no-such-note", 10).is_empty());
    }

    #[test]
    fn cancellable_search_and_scan_stop_before_returning_stale_results() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("note.md"), "needle\n").unwrap();
        let cancel = SearchCancel::new();
        cancel.cancel();

        assert!(scan_cancellable(dir.path(), &cancel).unwrap().is_empty());
        let outcome = search_cancellable(dir.path(), "needle", 10, &cancel).unwrap();
        assert!(outcome.cancelled);
        assert!(outcome.matches.is_empty());
        assert_eq!(search(dir.path(), "needle", 10).unwrap().len(), 1);
    }

    #[test]
    fn state_store_owns_the_private_directory_for_all_typed_state() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("owned state");
        let store = StateStore::at(&data);
        let session = Session {
            workspace: Some(PathBuf::from("/tmp/owned-workspace")),
            open_files: vec![PathBuf::from("/tmp/owned-workspace/a.md")],
            active_file: Some(PathBuf::from("/tmp/owned-workspace/a.md")),
            recent_files: vec![PathBuf::from("/tmp/owned-workspace/a.md")],
            ..Session::default()
        };
        let preferences = Preferences {
            restore_startup: RestoreStartup::None,
        };
        store.write_session(&session).unwrap();
        store.write_preferences(&preferences).unwrap();
        assert_eq!(store.read_session().unwrap(), Some(session));
        assert_eq!(store.read_preferences().unwrap(), Some(preferences));
        assert!(data.join(SESSION_FILE).is_file());
        assert!(data.join(PREFERENCES_FILE).is_file());
    }

    #[test]
    fn clear_session_keeps_unknown_versions_and_clears_known_or_malformed_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let path = data.join(SESSION_FILE);

        let workspace = Path::new("/tmp/workspace");
        let known = [
            encode_session(&Session::default()).unwrap(),
            legacy_v2_bytes(Some(workspace), &[], None, &[]),
            legacy_v1_bytes(Some(workspace), &[]),
        ];
        for existing in known {
            fs::write(&path, &existing).unwrap();
            clear_session_in(&data).unwrap();
            assert!(!path.exists(), "a supported layout should be cleared");
        }

        // A missing or incomplete version marker is malformed, not a format
        // owned by a newer build. Clearing it preserves the previous opt-out
        // behavior instead of leaving unusable private state behind.
        let malformed = [
            SESSION_FORMAT_PREFIX.to_vec(),
            SESSION_FORMAT_PREFIX[..SESSION_FORMAT_PREFIX.len() - 1].to_vec(),
            b"foreign session data".to_vec(),
        ];
        for existing in malformed {
            fs::write(&path, &existing).unwrap();
            clear_session_in(&data).unwrap();
            assert!(!path.exists(), "a malformed layout should be cleared");
        }

        for version in [0, SESSION_VERSION + 1, u8::MAX] {
            let existing = [SESSION_FORMAT_PREFIX, &[version], b"future payload"].concat();
            fs::write(&path, &existing).unwrap();
            clear_session_in(&data).unwrap();
            assert_eq!(
                fs::read(&path).unwrap(),
                existing,
                "unknown version {version} must remain byte-exact"
            );
        }
    }

    #[test]
    fn clear_session_inspects_only_the_prefix_of_an_oversized_unknown_record() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let path = data.join(SESSION_FILE);
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&[SESSION_FORMAT_PREFIX, &[SESSION_VERSION + 1]].concat())
            .unwrap();
        file.set_len(MAX_SESSION_BYTES as u64 + 1).unwrap();

        clear_session_in(&data).unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            MAX_SESSION_BYTES as u64 + 1
        );
        assert!(fs::read(&path).unwrap().starts_with(SESSION_FORMAT_PREFIX));
    }

    #[test]
    fn explicit_restore_none_preserves_newer_session_and_unsaved_recovery_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let store = StateStore::at(&data);
        let session_path = data.join(SESSION_FILE);
        let recovery_path = data.join(RECOVERY_FILE);
        let future_session = [
            SESSION_FORMAT_PREFIX,
            &[SESSION_VERSION + 1],
            b"session written by a newer build",
        ]
        .concat();
        let recovery = Recovery {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: Some(PathBuf::from("/tmp/workspace/private-draft.md")),
                text: "unreviewed private text".into(),
                format: Format::default(),
            }],
        };
        store.write_recovery(&recovery).unwrap();
        let recovery_bytes = fs::read(&recovery_path).unwrap();
        fs::write(&session_path, &future_session).unwrap();

        store
            .write_preferences(&Preferences {
                restore_startup: RestoreStartup::None,
            })
            .unwrap();
        store.clear_session().unwrap();

        assert_eq!(
            store.read_preferences().unwrap(),
            Some(Preferences {
                restore_startup: RestoreStartup::None,
            })
        );
        assert_eq!(
            fs::read(&session_path).unwrap(),
            future_session,
            "opting out on an older build must not unlink a newer session"
        );
        assert_eq!(
            fs::read(&recovery_path).unwrap(),
            recovery_bytes,
            "clearing the saved layout must not rewrite unsaved recovery bytes"
        );
    }

    #[test]
    fn clearing_session_preserves_unsaved_recovery_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let store = StateStore::at(&data);
        let session = Session {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            open_files: vec![PathBuf::from("/tmp/workspace/a.md")],
            ..Session::default()
        };
        let recovery = Recovery {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: Some(PathBuf::from("/tmp/workspace/a.md")),
                text: "unsaved draft".into(),
                format: Format::default(),
            }],
        };
        store.write_session(&session).unwrap();
        store.write_recovery(&recovery).unwrap();

        store.clear_session().unwrap();

        assert_eq!(store.read_session().unwrap(), None);
        assert!(matches!(
            store.read_recovery_for_startup().unwrap(),
            RecoveryStartup::Loaded(Some(loaded)) if loaded == recovery
        ));
    }

    #[test]
    fn preference_writes_preserve_newer_and_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("preference versions");
        ensure_data_dir(&data).unwrap();
        let path = data.join(PREFERENCES_FILE);
        let preferences = Preferences::default();

        let cases = [
            (
                [PREFERENCES_FORMAT_PREFIX, &[PREFERENCES_VERSION + 1]].concat(),
                io::ErrorKind::Unsupported,
            ),
            (
                [PREFERENCES_MAGIC, b"unexpected".as_slice()].concat(),
                io::ErrorKind::InvalidData,
            ),
            (
                b"foreign preference data".to_vec(),
                io::ErrorKind::InvalidData,
            ),
        ];
        for (existing, expected) in cases {
            fs::write(&path, &existing).unwrap();
            let error = write_preferences_in(&data, &preferences).unwrap_err();
            assert_eq!(error.kind(), expected);
            assert_eq!(fs::read(&path).unwrap(), existing);
        }
    }

    #[test]
    fn preferences_are_atomic_typed_and_separate_from_session() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("preferences");
        let preferences = Preferences {
            restore_startup: RestoreStartup::Workspace,
        };
        write_preferences_in(&data, &preferences).unwrap();
        assert!(
            fs::read(data.join(PREFERENCES_FILE))
                .unwrap()
                .starts_with(PREFERENCES_MAGIC)
        );
        assert_eq!(read_preferences_in(&data).unwrap(), Some(preferences));
        assert!(!data.join(SESSION_FILE).exists());

        fs::write(
            data.join(PREFERENCES_FILE),
            [PREFERENCES_MAGIC, &[0b1000_0000]].concat(),
        )
        .unwrap();
        assert!(read_preferences_in(&data).is_err());
        clear_named_in(&data, PREFERENCES_FILE).unwrap();
        assert_eq!(read_preferences_in(&data).unwrap(), None);
    }

    #[test]
    fn recent_helpers_skip_missing_files_and_reroot_session_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let old_root = dir.path().join("old workspace");
        let new_root = dir.path().join("new workspace");
        fs::create_dir_all(&old_root).unwrap();
        fs::write(old_root.join("a.md"), "a").unwrap();
        let outside = dir.path().join("outside.md");
        fs::write(&outside, "outside").unwrap();

        let mut session = Session {
            workspace: Some(old_root.clone()),
            recent_files: vec![
                old_root.join("missing.md"),
                outside.clone(),
                old_root.join("a.md"),
            ],
            ..Session::default()
        };
        let available = available_recent_files(&session, Some(&old_root), 10);
        assert_eq!(
            available,
            vec![old_root.join("a.md"), outside.clone()],
            "workspace files are ordered before outside files; missing paths are skipped"
        );
        remember_recent(&mut session, &outside, 10);
        assert_eq!(session.recent_files[0], outside);
        forget_recent(&mut session, &outside);
        let report = reroot_session(&mut session, &old_root, &new_root);
        assert!(report.workspace_updated);
        assert_eq!(report.recent_updated, 2);
        assert_eq!(session.workspace, Some(new_root.clone()));
        assert!(session.recent_files.contains(&new_root.join("a.md")));
        assert!(session.recent_files.contains(&new_root.join("missing.md")));

        let mut recovery = Recovery {
            workspace: Some(old_root.clone()),
            active: Some(0),
            documents: vec![RecoveryDocument {
                path: Some(old_root.join("a.md")),
                text: "unsaved".into(),
                format: Format::default(),
            }],
        };
        let report = reroot_recovery(&mut recovery, &old_root, &new_root);
        assert_eq!(report.documents_updated, 1);
        assert_eq!(recovery.documents[0].text, "unsaved");
        assert_eq!(recovery.documents[0].path, Some(new_root.join("a.md")));
    }

    #[test]
    fn move_notice_maps_open_paths_below_a_moved_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("notes/archive")).unwrap();
        fs::write(root.join("notes/archive/a.md"), "a").unwrap();

        let notice =
            rename_entry_with_notice(&root, Path::new("notes/archive"), Path::new("moved"))
                .unwrap();
        assert!(notice.is_dir);
        assert_eq!(
            notice.rebase(&root.join("notes/archive/a.md")),
            Some(root.join("moved/a.md"))
        );
        assert_eq!(notice.rebase(&root.join("notes/other.md")), None);
        assert!(root.join("moved/a.md").is_file());
        assert!(notice.summary().contains("moved"));

        fs::create_dir_all(root.join("archive")).unwrap();
        assert!(
            rename_entry_with_notice(&root, Path::new("archive"), Path::new("archive/nested/new"))
                .is_err()
        );
        assert!(
            !root.join("archive/nested").exists(),
            "a rejected self-move must not create destination parents"
        );
    }

    #[test]
    fn scans_hide_imported_assets_beside_markdown_notes() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_root = dir.path().canonicalize().unwrap();
        let root = canonical_root.as_path();
        let note = root.join("中文 笔记.MD");
        fs::write(&note, "# Note\n").unwrap();
        let link = crate::assets::import_bytes(&note, b"image bytes", "png").unwrap();
        let assets = root.join("中文-笔记.assets");
        let image = fs::read_dir(&assets).unwrap().next().unwrap().unwrap();
        assert_eq!(fs::read(image.path()).unwrap(), b"image bytes");
        assert!(link.contains(".assets/"));

        fs::write(assets.join("internal.md"), "asset-search-marker").unwrap();
        fs::create_dir(root.join("shared.assets")).unwrap();
        fs::write(root.join("shared.assets/shared.md"), "asset-search-marker").unwrap();
        for entries in [scan(root).unwrap(), scan_file_tree(root).unwrap()] {
            assert!(entries.iter().any(|entry| entry.path == note));
            assert!(entries.iter().all(|entry| !entry.path.starts_with(&assets)));
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.relative == Path::new("shared.assets/shared.md"))
            );
        }
        let matches = search(root, "asset-search-marker", 10).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(image.path().is_file());
    }

    #[test]
    fn recycle_targets_include_only_the_exact_markdown_asset_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("中文-笔记.MD");
        fs::write(&note, "note").unwrap();
        let assets = root.join("中文-笔记.assets");
        fs::create_dir(&assets).unwrap();
        fs::write(assets.join("image.png"), b"image").unwrap();
        fs::create_dir(root.join("other.assets")).unwrap();

        let targets = recycle_targets(&root, &note).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0], (note, false));
        assert_eq!(targets[1], (assets, true));

        fs::remove_dir_all(root.join("中文-笔记.assets")).unwrap();
        let targets = recycle_targets(&root, &root.join("中文-笔记.MD")).unwrap();
        assert_eq!(
            targets.len(),
            1,
            "a missing companion remains a note-only delete"
        );

        let plain = root.join("notes.txt");
        fs::write(&plain, "plain text").unwrap();
        fs::create_dir(root.join("notes.assets")).unwrap();
        assert_eq!(recycle_targets(&root, &plain).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn recycle_targets_reject_a_non_directory_or_symlink_companion_without_touching_note() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("note.md");
        fs::write(&note, "note").unwrap();
        fs::write(root.join("note.assets"), "unrelated file").unwrap();
        assert!(recycle_targets(&root, &note).is_err());
        assert!(note.is_file());

        fs::remove_file(root.join("note.assets")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("note.assets")).unwrap();
        assert!(recycle_targets(&root, &note).is_err());
        assert!(note.is_file());
        assert!(outside.path().is_dir());
    }

    #[test]
    fn explorer_quick_open_and_search_share_markdown_and_plain_text_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("资料")).unwrap();
        fs::write(root.join("README"), "no extension").unwrap();
        fs::write(root.join("笔记.MD"), "唯一搜索词 explorer-marker\n").unwrap();
        fs::write(root.join("记录.txt"), "唯一搜索词 explorer-marker\n").unwrap();
        fs::write(
            root.join("说明.text"),
            "纯文本搜索词 explorer-marker\n# literal heading\n",
        )
        .unwrap();
        fs::write(root.join("资料/样例.docx"), b"\x00\x01not text\n").unwrap();
        fs::write(root.join(".hidden.txt"), "hidden").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("记录.txt"), root.join("linked.txt")).unwrap();

        let tree = scan_file_tree(root).unwrap();
        let relative = tree
            .iter()
            .map(|entry| entry.relative.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        for shown in [
            "README",
            "笔记.MD",
            "记录.txt",
            "说明.text",
            "资料",
            "资料/样例.docx",
        ] {
            assert!(
                relative.contains(&shown.to_owned()),
                "explorer must list {shown}"
            );
        }
        assert!(!relative.iter().any(|path| path == ".hidden.txt"));
        #[cfg(unix)]
        assert!(!relative.iter().any(|path| path == "linked.txt"));

        let documents = scan(root).unwrap();
        let document_relative = documents
            .iter()
            .map(|entry| entry.relative.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        for shown in ["笔记.MD", "记录.txt", "说明.text"] {
            assert!(
                document_relative.contains(&shown.to_owned()),
                "{shown} participates in quick open and content search"
            );
        }
        assert!(!document_relative.contains(&"README".to_owned()));
        assert!(!document_relative.contains(&"资料/样例.docx".to_owned()));

        let quick = quick_open(&tree, "", 100);
        let quick_relative = quick
            .iter()
            .map(|matched| matched.entry.relative.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(quick.len(), 3);
        for shown in ["笔记.MD", "记录.txt", "说明.text"] {
            assert!(quick_relative.contains(&shown.to_owned()));
        }
        assert!(
            quick_open(&tree, "样例", 10)
                .iter()
                .all(|matched| matched.entry.relative != Path::new("资料/样例.docx"))
        );

        let results = search(root, "explorer-marker", 50).unwrap();
        assert_eq!(results.len(), 3);
        assert!(
            results
                .iter()
                .any(|result| result.path.ends_with("说明.text"))
        );

        // The tree dispatcher, quick open and search share one allowlist.
        for path in [
            "笔记.MD",
            "note.markdown",
            "Nested/Case.MKD",
            "记录.txt",
            "Nested/说明.TEXT",
        ] {
            assert!(
                is_supported_document(Path::new(path)),
                "{path} is supported"
            );
        }
        for path in ["README", "资料/样例.docx", "photo.PNG"] {
            assert!(
                !is_supported_document(Path::new(path)),
                "{path} must remain unsupported"
            );
        }
    }
}
