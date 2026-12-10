//! Filesystem watching for the workspace explorer.
//!
//! The notify callback runs on its own thread and must never touch GPUI. It
//! only filters event paths and pushes a coalescable "something changed"
//! signal through a one-slot channel. The application polls that channel from
//! its UI loop and decides when a quiet rescan is allowed to run.

use notify_debouncer_mini::{
    Config as DebouncerConfig, DebouncedEventBatch, Debouncer, new_debouncer_opt,
    notify::{
        Config as NotifyConfig, Error as NotifyError, ErrorKind, EventKindMask, RecommendedWatcher,
        RecursiveMode,
    },
};
use std::{
    collections::VecDeque,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::{Duration, Instant, SystemTime},
};

/// How long a successful self-write keeps suppressing the watcher event it
/// generated. Bounded so a missed match cannot hide later external changes.
pub(crate) const SELF_WRITE_TTL: Duration = Duration::from_secs(10);
/// Upper bound on remembered self-writes outside an active batch. Replace All
/// can write up to `MAX_SEARCH_FILES` (20,000) files; keep a margin for saves
/// and autosaves around that batch.
const MAX_SELF_WRITE_ENTRIES: usize = 32_768;

#[derive(Clone, Debug)]
struct SelfWriteEntry {
    modified: Option<SystemTime>,
    len: u64,
    recorded: Instant,
}

#[derive(Debug, Default)]
struct SelfWriteState {
    /// Indexed by canonical path, so per-write replacement is O(1) instead of
    /// O(n) path comparisons with filesystem stat calls.
    entries: std::collections::HashMap<PathBuf, SelfWriteEntry>,
    /// Insertion order used only to trim the recent map to its bound.
    order: VecDeque<(PathBuf, Instant)>,
    /// Paths written by one Replace All batch. They are exempt from the TTL
    /// and the recent-map bound until the batch finishes, then merged into the
    /// recent map so the debounced watcher still sees them as self-writes.
    batch: Option<std::collections::HashMap<PathBuf, SelfWriteEntry>>,
}

/// Bounded record of files Inkling just wrote itself.
///
/// Saves and autosaves generate watcher events; reacting to them would rescan
/// the entire workspace. An event is suppressed only when the path matches a
/// recent write *and* the file's current metadata still matches the state
/// captured after that write, so a real external modification is never hidden.
#[derive(Debug, Default)]
pub(crate) struct SelfWriteRegistry {
    state: Mutex<SelfWriteState>,
}

impl SelfWriteRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Mark the start of a Replace All execution. Paths written during the
    /// batch stay suppressible regardless of the recent-map cap or TTL.
    pub(crate) fn begin_batch(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.batch = Some(std::collections::HashMap::new());
    }

    /// Finish the batch and fold its paths into the bounded recent map.
    pub(crate) fn end_batch(&self) {
        self.end_batch_at(Instant::now());
    }

    fn end_batch_at(&self, now: Instant) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(batch) = state.batch.take() else {
            return;
        };
        for (path, mut entry) in batch {
            entry.recorded = now;
            state.order.push_back((path.clone(), now));
            state.entries.insert(path, entry);
        }
        trim_recent(&mut state);
    }

    /// Record a successful write and the metadata it installed.
    pub(crate) fn note_write(&self, path: &Path) {
        self.note_write_at(path, Instant::now());
    }

    fn note_write_at(&self, path: &Path, now: Instant) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let metadata = fs::metadata(&path).ok();
        let entry = SelfWriteEntry {
            modified: metadata
                .as_ref()
                .and_then(|metadata| metadata.modified().ok()),
            len: metadata.as_ref().map_or(0, fs::Metadata::len),
            recorded: now,
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(batch) = &mut state.batch {
            batch.insert(path.clone(), SelfWriteEntry { ..entry });
        }
        state.order.push_back((path.clone(), now));
        state.entries.insert(path, entry);
        trim_recent(&mut state);
    }

    /// Whether `path` is the unchanged result of our own recent write.
    pub(crate) fn is_self_write(&self, path: &Path) -> bool {
        self.is_self_write_at(path, Instant::now())
    }

    fn is_self_write_at(&self, path: &Path, now: Instant) -> bool {
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = state
            .batch
            .as_ref()
            .and_then(|batch| batch.get(&key))
            .or_else(|| {
                state
                    .entries
                    .get(&key)
                    .filter(|entry| now.saturating_duration_since(entry.recorded) <= SELF_WRITE_TTL)
            });
        let Some(entry) = entry else {
            return false;
        };
        let Ok(metadata) = fs::metadata(&key) else {
            return false;
        };
        if metadata.len() != entry.len {
            return false;
        }
        match (entry.modified, metadata.modified().ok()) {
            (Some(expected), Some(observed)) => expected == observed,
            // Filesystems without a usable mtime fall back to the TTL and the
            // length check above.
            (None, _) => true,
            (Some(_), None) => false,
        }
    }

    #[cfg(test)]
    fn recent_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }
}

fn trim_recent(state: &mut SelfWriteState) {
    while state.entries.len() > MAX_SELF_WRITE_ENTRIES {
        let Some((path, recorded)) = state.order.pop_front() else {
            break;
        };
        let remove = state
            .entries
            .get(&path)
            .is_some_and(|entry| entry.recorded == recorded);
        if remove {
            state.entries.remove(&path);
        }
    }
}

/// Coalescing window used by the debouncer backend.
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(500);
/// Never start two rescan-driven scans closer together than this.
pub(crate) const MIN_RESCAN_INTERVAL: Duration = Duration::from_secs(2);
/// Scans slower than this make the next quiet rescan wait for
/// [`SLOW_RESCAN_INTERVAL`] instead.
pub(crate) const SLOW_SCAN_THRESHOLD: Duration = Duration::from_millis(300);
/// Back-off used after a slow scan.
pub(crate) const SLOW_RESCAN_INTERVAL: Duration = Duration::from_secs(5);

/// Backend configuration for the debouncer.
///
/// Keep `EventKindMask::CORE` explicitly: the debouncer default only sets the
/// event mask, and replacing the whole notify config with
/// `notify::Config::default()` would re-enable access events. Recursive watch
/// registration itself reads directories, so access events would make the
/// watcher trigger itself.
fn debouncer_config() -> DebouncerConfig {
    DebouncerConfig::default()
        .with_timeout(DEBOUNCE)
        .with_notify_config(notify_watcher_config())
}

/// Backend configuration shared with the configuration test.
///
/// Symbolic links are not followed. The explorer never shows targets reached
/// through a symlink, and following them can exhaust inotify watches or make
/// recursive registration very slow on large repositories.
fn notify_watcher_config() -> NotifyConfig {
    NotifyConfig::default()
        .with_event_kinds(EventKindMask::CORE)
        .with_follow_symlinks(false)
}

/// Base delay for the first automatic watcher retry.
const WATCH_RETRY_BASE: Duration = Duration::from_secs(30);
/// Maximum number of automatic retries after a backend-level error.
const WATCH_RETRY_MAX_ATTEMPTS: u32 = 3;

/// Exponential retry delay: 30 s, 60 s, 120 s. `None` means the automatic
/// retry budget is exhausted.
pub(crate) fn watch_retry_delay(attempts: u32) -> Option<Duration> {
    if attempts >= WATCH_RETRY_MAX_ATTEMPTS {
        return None;
    }
    Some(WATCH_RETRY_BASE.saturating_mul(1u32 << attempts))
}

/// How the app should react to an error delivered by the notify backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchErrorAction {
    /// A per-path failure (for example an unreadable subdirectory during the
    /// recursive walk). Log it, refresh once, and keep the running watcher.
    Recoverable,
    /// The backend itself failed. Stop the watcher and retry with backoff.
    Restart,
    /// A hard limit or configuration problem that a restart cannot fix.
    /// Log it, keep the (possibly partial) watcher, and do not auto-restart.
    NoRestart,
}

/// Notify reports per-path walk failures through the same handler as
/// backend-level failures. Restarting for every unreadable directory would
/// loop forever (each registration reports the same path again), so classify
/// by error kind and whether the error names specific paths.
pub(crate) fn classify_watch_error(error: &NotifyError) -> WatchErrorAction {
    match &error.kind {
        // A restart cannot raise a kernel watch limit or fix invalid config.
        ErrorKind::MaxFilesWatch | ErrorKind::InvalidConfig(_) => WatchErrorAction::NoRestart,
        // The event stream failed to start; a later attempt may succeed.
        ErrorKind::WatchStartFailed => WatchErrorAction::Restart,
        // Anything scoped to one path is a walk/registration failure that the
        // backend already isolated; other paths remain watched.
        _ if !error.paths.is_empty() => WatchErrorAction::Recoverable,
        ErrorKind::PathNotFound | ErrorKind::WatchNotFound => WatchErrorAction::Recoverable,
        // Backend-level I/O or opaque errors with no path.
        _ => WatchErrorAction::Restart,
    }
}

/// A live recursive watcher for one workspace root.
///
/// Dropping this value stops the backend thread (`Debouncer` stops it on
/// drop). The callback thread only performs path filtering and a bounded
/// `try_send`; it never accesses GPUI state.
pub(crate) struct WorkspaceWatch {
    /// Held only to keep the backend alive; dropping it stops the watcher.
    #[allow(dead_code)]
    debouncer: Debouncer<RecommendedWatcher>,
    rx: Receiver<()>,
    /// Set when the backend reports that events were missed, so the consumer
    /// can request an unconditional full rescan.
    forced_rescan: Arc<AtomicBool>,
    /// Set when the backend reported a runtime error. The app stops this
    /// watcher, refreshes once, and retries the backend after a back-off.
    restart_requested: Arc<AtomicBool>,
}

impl WorkspaceWatch {
    /// Start watching `root` recursively.
    ///
    /// Recursive registration can walk a large tree, so the app runs this on a
    /// background executor and only stores the returned guard on the UI
    /// thread.
    pub(crate) fn start(root: &Path, self_writes: Arc<SelfWriteRegistry>) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let filter = WatchFilterContext::new(root.clone(), self_writes);
        let (tx, rx) = sync_channel::<()>(1);
        let forced_rescan = Arc::new(AtomicBool::new(false));
        let restart_requested = Arc::new(AtomicBool::new(false));
        let handler_forced = Arc::clone(&forced_rescan);
        let handler_restart = Arc::clone(&restart_requested);

        let mut debouncer =
            new_debouncer_opt::<_, RecommendedWatcher>(debouncer_config(), move |result| {
                match result {
                    Ok(DebouncedEventBatch::Events(events)) => {
                        // Only changes that the explorer would actually show
                        // are worth a rescan. Managed assets, hidden entries,
                        // app state and symlinks follow the scan policy.
                        if events
                            .iter()
                            .any(|event| is_relevant_change(&filter, &event.path))
                        {
                            send_dirty(&tx);
                        }
                    }
                    Ok(DebouncedEventBatch::Rescan) => {
                        // Missed events apply to every watched path, so path
                        // filtering cannot be used here. Ask for a full
                        // rescan.
                        crate::diagnostics::log_info(
                            "workspace watcher reported missed events; scheduling a full rescan",
                        );
                        handler_forced.store(true, Ordering::Release);
                        send_dirty(&tx);
                    }
                    Ok(_) => {}
                    Err(error) => match classify_watch_error(&error) {
                        WatchErrorAction::Recoverable => {
                            // A single unreadable path does not invalidate the
                            // watches that were registered. Refresh the tree
                            // once so the visible state matches, but keep the
                            // backend running.
                            crate::diagnostics::log_error(&format!(
                                "workspace watcher path error: {error}"
                            ));
                            send_dirty(&tx);
                        }
                        WatchErrorAction::NoRestart => {
                            // Watch limits and invalid config are not fixed by
                            // restarting; keep whatever watches exist and leave
                            // recovery to a manual Refresh or workspace reopen.
                            crate::diagnostics::log_error(&format!(
                                "workspace watcher reached a hard limit; not restarting: {error}"
                            ));
                            send_dirty(&tx);
                        }
                        WatchErrorAction::Restart => {
                            // A backend-level error is logged; the app stops
                            // this watcher, refreshes once and retries with
                            // exponential backoff. No user alert.
                            crate::diagnostics::log_error(&format!(
                                "workspace watcher error: {error}"
                            ));
                            handler_restart.store(true, Ordering::Release);
                        }
                    },
                }
            })
            .map_err(io::Error::other)?;
        debouncer
            .watcher()
            .watch(&root, RecursiveMode::Recursive)
            .map_err(io::Error::other)?;

        Ok(Self {
            debouncer,
            rx,
            forced_rescan,
            restart_requested,
        })
    }

    /// Drain pending signals, returning whether at least one arrived.
    pub(crate) fn try_recv_dirty(&self) -> bool {
        let mut dirty = false;
        while self.rx.try_recv().is_ok() {
            dirty = true;
        }
        dirty
    }

    /// Consume the "missed events" flag. A forced rescan ignores the minimum
    /// interval because the cached tree may be arbitrarily stale.
    pub(crate) fn take_forced_rescan(&self) -> bool {
        self.forced_rescan.swap(false, Ordering::AcqRel)
    }

    /// Consume the runtime-error flag. The caller should stop this watcher,
    /// schedule one quiet refresh, and retry the backend after a back-off.
    pub(crate) fn take_restart_request(&self) -> bool {
        self.restart_requested.swap(false, Ordering::AcqRel)
    }
}

fn send_dirty(tx: &SyncSender<()>) {
    // A full channel already carries the same actionable state: "something
    // changed, rescan later". A disconnected channel means shutdown.
    let _ = tx.try_send(());
}

/// Precomputed per-watcher filtering context.
///
/// Event callbacks can be frequent, so this captures the canonical root and
/// every representation of the app data directory once at startup instead of
/// doing `canonicalize()`/environment lookups per event.
#[derive(Clone, Debug)]
struct WatchFilterContext {
    root: PathBuf,
    data_dirs: Vec<PathBuf>,
    self_writes: Arc<SelfWriteRegistry>,
}

impl WatchFilterContext {
    fn new(canonical_root: PathBuf, self_writes: Arc<SelfWriteRegistry>) -> Self {
        let mut data_dirs = Vec::new();
        if let Ok(data_dir) = crate::workspace::app_data_dir() {
            data_dirs.push(data_dir.clone());
            if let Ok(canonical) = data_dir.canonicalize()
                && canonical != data_dir
            {
                data_dirs.push(canonical);
            }
        }
        Self {
            root: canonical_root,
            data_dirs,
            self_writes,
        }
    }
}

/// A change only matters when it is inside the workspace and is not the
/// unchanged result of our own recent save.
fn is_relevant_change(context: &WatchFilterContext, path: &Path) -> bool {
    is_relevant_watch_path_in(context, path) && !context.self_writes.is_self_write(path)
}

/// Whether `path` is a workspace change the explorer needs to react to.
///
/// This mirrors the scan policy: the path must be inside `root`, relative to
/// it, must not contain hidden or managed `.assets` components, must not live
/// under the application data directory, and must not traverse a symlink.
#[cfg(test)]
pub(crate) fn is_relevant_watch_path(root: &Path, path: &Path) -> bool {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    is_relevant_watch_path_in(
        &WatchFilterContext::new(canonical_root, Arc::new(SelfWriteRegistry::new())),
        path,
    )
}

fn is_relevant_watch_path_in(context: &WatchFilterContext, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(&context.root) else {
        return false;
    };
    if relative.as_os_str().is_empty() {
        return false;
    }

    let mut names = Vec::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        names.push(name);
    }
    if names
        .iter()
        .any(|name| name.as_encoded_bytes().first() == Some(&b'.'))
    {
        return false;
    }
    if names
        .iter()
        .any(|name| name.as_encoded_bytes().ends_with(b".assets"))
    {
        return false;
    }
    if context
        .data_dirs
        .iter()
        .any(|data_dir| path.starts_with(data_dir))
    {
        return false;
    }
    if has_symlink_component(&context.root, path) {
        return false;
    }
    true
}

/// Reject changes whose path traverses a symlink, matching the scan policy of
/// skipping symlinked directories and files. Event paths are deliberately not
/// canonicalized: doing so would hide that a path escaped through a link.
///
/// This runs only for the first relevant path in a debounced batch, so the
/// bounded ancestor metadata checks are cheap relative to the scan itself.
fn has_symlink_component(root: &Path, path: &Path) -> bool {
    let mut current = path;
    loop {
        if current == root {
            return false;
        }
        if fs::symlink_metadata(current).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return true;
        }
        match current.parent() {
            Some(parent) if parent.starts_with(root) => current = parent,
            _ => return false,
        }
    }
}

/// What kind of change the watcher reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchChange {
    /// Ordinary debounced path changes; the minimum interval applies.
    Dirty,
    /// The backend missed events; rescan even inside the minimum interval.
    Rescan,
}

/// Pure rescan scheduler. Time is injected so behavior can be tested without
/// sleeping or touching the filesystem.
#[derive(Debug)]
pub(crate) struct RescanCoalescer {
    interval: Duration,
    last_started: Option<Instant>,
    active_since: Option<Instant>,
    pending: bool,
    forced: bool,
    /// Incremented on [`Self::reset`]. A completion from an older root must
    /// not finish (and therefore clear) a newer scan.
    epoch: u64,
}

impl Default for RescanCoalescer {
    fn default() -> Self {
        Self {
            interval: MIN_RESCAN_INTERVAL,
            last_started: None,
            active_since: None,
            pending: false,
            forced: false,
            epoch: 0,
        }
    }
}

impl RescanCoalescer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record an incoming change. Events that arrive during an active scan
    /// collapse into one trailing rescan.
    pub(crate) fn on_change(&mut self, change: WatchChange) {
        self.pending = true;
        if change == WatchChange::Rescan {
            self.forced = true;
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending
    }

    /// Whether a scan may start now. `can_start` lets the caller defer while a
    /// manual load owns the busy flag; the pending request is retained.
    pub(crate) fn ready(&self, now: Instant, can_start: bool) -> bool {
        if !can_start || self.active_since.is_some() || !self.pending {
            return false;
        }
        if self.forced {
            return true;
        }
        self.last_started
            .is_none_or(|last| now.saturating_duration_since(last) >= self.interval)
    }

    /// Mark a scan as started. Consumes the pending request.
    pub(crate) fn begin(&mut self, now: Instant) {
        self.active_since = Some(now);
        self.last_started = Some(now);
        self.pending = false;
        self.forced = false;
    }

    /// Mark the active scan as finished and pick the interval for the next
    /// one. A pending request stays queued for the trailing scan.
    pub(crate) fn finish(&mut self, now: Instant) -> Duration {
        self.finish_inner(now)
    }

    /// Finish a scan only when it belongs to the current coalescer epoch.
    ///
    /// An A→B→A workspace switch can replace the coalescer while a slow scan
    /// for the old A is still running. That completion must not clear the new
    /// coalescer's active marker.
    pub(crate) fn finish_if_epoch(&mut self, epoch: u64, now: Instant) -> Option<Duration> {
        (epoch == self.epoch).then(|| self.finish_inner(now))
    }

    fn finish_inner(&mut self, now: Instant) -> Duration {
        let elapsed = self
            .active_since
            .take()
            .map_or(Duration::ZERO, |start| now.saturating_duration_since(start));
        self.interval = if elapsed > SLOW_SCAN_THRESHOLD {
            SLOW_RESCAN_INTERVAL
        } else {
            MIN_RESCAN_INTERVAL
        };
        self.interval
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        self.active_since.is_some()
    }

    /// Drop queued work and any in-flight marking. Used when the watched root
    /// is replaced or the workspace is closed.
    pub(crate) fn reset(&mut self) {
        let epoch = self.epoch.wrapping_add(1);
        *self = Self {
            epoch,
            ..Self::default()
        };
    }

    /// Drop only queued work. An active scan still has to call
    /// [`Self::finish`] when it completes.
    pub(crate) fn clear_pending(&mut self) {
        self.pending = false;
        self.forced = false;
    }
}

/// Pure lifecycle model for one watched root.
///
/// The app keeps one [`WorkspaceWatch`] at a time. This model decides when a
/// backend must be started, keeping "same root" idempotent and ensuring every
/// root change is observable as a new generation.
#[derive(Debug, Default)]
pub(crate) struct WatchLifecycle {
    root: Option<PathBuf>,
    generation: u64,
}

impl WatchLifecycle {
    /// Returns true when a backend should be started for `root`.
    pub(crate) fn ensure(&mut self, root: &Path) -> bool {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if self.root.as_deref() == Some(root.as_path()) {
            return false;
        }
        self.root = Some(root);
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// Forget the current root. The caller must drop the backend before or
    /// after calling this; the next `ensure` always starts a new one.
    pub(crate) fn stop(&mut self) {
        if self.root.take().is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Allow a retry after the backend failed to start.
    pub(crate) fn start_failed(&mut self) {
        self.root = None;
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp workspace")
    }

    fn path(root: &Path, relative: &str) -> PathBuf {
        root.join(relative)
    }

    #[test]
    fn self_writes_are_suppressed_but_external_changes_still_rescan() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        let note = root.join("note.md");
        std::fs::write(&note, "one").unwrap();
        let registry = Arc::new(SelfWriteRegistry::new());
        registry.note_write(&note);
        let context = WatchFilterContext {
            root: root.clone(),
            data_dirs: Vec::new(),
            self_writes: Arc::clone(&registry),
        };

        assert!(
            !is_relevant_change(&context, &note),
            "the event generated by our own save must not trigger a rescan"
        );
        assert!(
            is_relevant_change(&context, &root.join("other.md")),
            "unrelated paths are never suppressed"
        );

        std::fs::write(&note, "an external change").unwrap();
        assert!(
            is_relevant_change(&context, &note),
            "an external write must still trigger a rescan"
        );
    }

    #[test]
    fn case_only_spellings_are_not_merged_by_the_watcher_filter() {
        // A missing path cannot be canonicalized or identified by (dev, ino),
        // so only the exact spelling may match. The old lowercasing filter
        // treated these as the same file even on a case-sensitive volume.
        let a = Path::new("/definitely-missing/Notes.md");
        let b = Path::new("/definitely-missing/notes.md");
        assert!(!super::super::paths_match(a, b));
    }

    // `paths_match` recognizes hard links only through Unix (device, inode)
    // identity. Windows' `std::fs::canonicalize` does not unify hard links
    // (rust-lang/rust#27706), so the canonical-path fallback compares two
    // distinct spellings and the assertion below is only valid on Unix.
    #[cfg(unix)]
    #[test]
    fn hard_links_are_still_recognized_as_the_same_file() {
        let temp = temp_root();
        let first = temp.path().join("first.md");
        let second = temp.path().join("second.md");
        std::fs::write(&first, "same").unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        assert!(super::super::paths_match(&first, &second));
    }

    #[test]
    fn self_write_registry_keeps_a_large_replace_batch() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        let registry = SelfWriteRegistry::new();
        let now = Instant::now();
        let mut first = None;
        for index in 0..(64 + 32) {
            let path = root.join(format!("batch-{index}.md"));
            std::fs::write(&path, "x").unwrap();
            registry.note_write_at(&path, now);
            first.get_or_insert(path);
        }
        assert!(
            registry.is_self_write_at(first.as_ref().unwrap(), now),
            "a batch larger than the old 64-entry cap must still suppress its earliest writes"
        );
    }

    #[test]
    fn self_write_suppression_expires_and_stays_bounded() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        let note = root.join("note.md");
        std::fs::write(&note, "same").unwrap();
        let registry = SelfWriteRegistry::new();
        let t0 = Instant::now();
        registry.note_write_at(&note, t0);
        assert!(registry.is_self_write_at(&note, t0));
        assert!(
            !registry.is_self_write_at(&note, t0 + SELF_WRITE_TTL + Duration::from_millis(1)),
            "a stale self-write record must not suppress later events"
        );

        // A batch bigger than the old 64-entry cap keeps all of its recent
        // records. Missing paths avoid touching the filesystem per entry.
        assert_eq!(MAX_SELF_WRITE_ENTRIES, 32_768);
        for index in 0..96 {
            registry.note_write_at(&root.join(format!("batch-{index}.md")), t0);
        }
        let seeded = registry.recent_len();
        assert!(
            seeded >= 96,
            "records beyond the old 64-entry cap must be retained: {seeded}"
        );

        // Exercise the hard cap without O(n^2) filesystem syscalls: seed the
        // index directly, then let one note_write_at trim it.
        {
            let mut state = registry
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entries.clear();
            state.order.clear();
            for index in 0..(MAX_SELF_WRITE_ENTRIES + 32) {
                let path = root.join(format!("capped-{index}.md"));
                state.order.push_back((path.clone(), t0));
                state.entries.insert(
                    path,
                    SelfWriteEntry {
                        modified: None,
                        len: 0,
                        recorded: t0,
                    },
                );
            }
        }
        registry.note_write_at(&note, t0);
        assert!(registry.recent_len() <= MAX_SELF_WRITE_ENTRIES);
    }

    #[test]
    fn replace_batch_suppresses_its_first_write_beyond_the_recent_cap() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        let first = root.join("first.md");
        std::fs::write(&first, "x").unwrap();
        let registry = SelfWriteRegistry::new();
        let now = Instant::now();
        registry.begin_batch();
        registry.note_write_at(&first, now);
        let started = Instant::now();
        for index in 0..5000 {
            registry.note_write_at(&root.join(format!("batch-{index}.md")), now);
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "5000 indexed self-writes must not take O(n^2) path stats: {:?}",
            started.elapsed()
        );
        assert!(
            registry.is_self_write_at(&first, now),
            "a 5000-file batch must keep its first write suppressible while active"
        );
        registry.end_batch_at(now);
        assert!(
            registry.is_self_write_at(&first, now),
            "the debounced watcher still sees the folded batch as self-writes"
        );
    }

    #[test]
    fn relevant_paths_are_inside_the_workspace() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        assert!(is_relevant_watch_path(&root, &path(&root, "note.md")));
        assert!(is_relevant_watch_path(&root, &path(&root, "dir/note.md")));
        // Outside the workspace.
        assert!(!is_relevant_watch_path(
            &root,
            &path(temp.path().parent().unwrap(), "elsewhere.md")
        ));
        // The root itself is not a change.
        assert!(!is_relevant_watch_path(&root, &root));
    }

    #[test]
    fn hidden_and_managed_asset_components_are_ignored() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        assert!(!is_relevant_watch_path(&root, &path(&root, ".git/index")));
        assert!(!is_relevant_watch_path(
            &root,
            &path(&root, "dir/.hidden/note.md")
        ));
        assert!(!is_relevant_watch_path(
            &root,
            &path(&root, "note.assets/image.png")
        ));
        assert!(!is_relevant_watch_path(
            &root,
            &path(&root, "nested/note.assets/image.png")
        ));
        assert!(is_relevant_watch_path(
            &root,
            &path(&root, "archive/note.md")
        ));
    }

    #[test]
    fn app_data_directory_is_ignored() {
        let temp = temp_root();
        let root = temp.path().join("workspace");
        let data_dir = root.join("state");
        std::fs::create_dir_all(&data_dir).unwrap();
        let root = root.canonicalize().unwrap();
        let data_dir = data_dir.canonicalize().unwrap();
        let state_file = data_dir.join("session.bin");
        let with_data_dir = WatchFilterContext {
            root: root.clone(),
            data_dirs: vec![data_dir.clone()],
            self_writes: Arc::new(SelfWriteRegistry::new()),
        };
        let without_data_dir = WatchFilterContext {
            root: root.clone(),
            data_dirs: Vec::new(),
            self_writes: Arc::new(SelfWriteRegistry::new()),
        };

        assert!(!is_relevant_watch_path_in(&with_data_dir, &state_file));
        // The same path is an ordinary workspace file without the data-dir
        // exclusion, proving the check (not some other component) rejected it.
        assert!(is_relevant_watch_path_in(&without_data_dir, &state_file));
        assert!(is_relevant_watch_path_in(
            &with_data_dir,
            &root.join("note.md")
        ));
    }

    #[test]
    fn watcher_config_disables_symlink_following_and_access_events() {
        let config = notify_watcher_config();
        assert!(!config.follow_symlinks());
        assert_eq!(config.event_kinds(), EventKindMask::CORE);
    }

    #[test]
    fn path_scoped_watcher_errors_do_not_restart_the_backend() {
        let permission = NotifyError::new(ErrorKind::Io(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )))
        .add_path(PathBuf::from("/workspace/locked"));
        assert_eq!(
            classify_watch_error(&permission),
            WatchErrorAction::Recoverable
        );

        let missing = NotifyError::new(ErrorKind::PathNotFound);
        assert_eq!(
            classify_watch_error(&missing),
            WatchErrorAction::Recoverable
        );

        let opaque_with_path =
            NotifyError::generic("walk failed").add_path(PathBuf::from("/workspace/dir"));
        assert_eq!(
            classify_watch_error(&opaque_with_path),
            WatchErrorAction::Recoverable
        );
    }

    #[test]
    fn backend_and_limit_errors_are_classified() {
        let start_failed = NotifyError::new(ErrorKind::WatchStartFailed);
        assert_eq!(
            classify_watch_error(&start_failed),
            WatchErrorAction::Restart
        );

        let backend_io = NotifyError::io(io::Error::other("event stream failed"));
        assert_eq!(classify_watch_error(&backend_io), WatchErrorAction::Restart);

        let limit = NotifyError::new(ErrorKind::MaxFilesWatch);
        assert_eq!(classify_watch_error(&limit), WatchErrorAction::NoRestart);

        let invalid = NotifyError::new(ErrorKind::InvalidConfig(NotifyConfig::default()));
        assert_eq!(classify_watch_error(&invalid), WatchErrorAction::NoRestart);
    }

    #[test]
    fn retry_delay_backs_off_and_stops_after_the_budget() {
        assert_eq!(watch_retry_delay(0), Some(Duration::from_secs(30)));
        assert_eq!(watch_retry_delay(1), Some(Duration::from_secs(60)));
        assert_eq!(watch_retry_delay(2), Some(Duration::from_secs(120)));
        assert_eq!(watch_retry_delay(3), None);
        assert_eq!(watch_retry_delay(u32::MAX), None);
    }

    #[test]
    fn workspace_watch_can_move_to_the_ui_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<WorkspaceWatch>();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_paths_are_ignored() {
        let temp = temp_root();
        std::fs::create_dir_all(temp.path().join("real")).unwrap();
        std::fs::write(temp.path().join("real/note.md"), "# Note\n").unwrap();
        std::os::unix::fs::symlink(temp.path().join("real"), temp.path().join("link")).unwrap();
        let root = temp.path().canonicalize().unwrap();
        // The symlink itself.
        assert!(!is_relevant_watch_path(&root, &path(&root, "link")));
        // A path traversing the link is not shown by the scan.
        assert!(!is_relevant_watch_path(&root, &path(&root, "link/note.md")));
        // The real target remains relevant.
        assert!(is_relevant_watch_path(&root, &path(&root, "real/note.md")));
    }

    #[test]
    fn coalescer_collapses_a_burst_into_one_rescan() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        for _ in 0..5 {
            coalescer.on_change(WatchChange::Dirty);
        }
        assert!(coalescer.ready(t0, true));
        coalescer.begin(t0);
        assert!(!coalescer.ready(t0, true));
        assert!(coalescer.finish(t0 + Duration::from_millis(50)) > Duration::ZERO);
        assert!(!coalescer.is_pending());
        assert!(!coalescer.ready(t0 + Duration::from_secs(10), true));
    }

    #[test]
    fn events_during_a_scan_produce_one_trailing_rescan() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        coalescer.begin(t0);
        for _ in 0..4 {
            coalescer.on_change(WatchChange::Dirty);
        }
        assert!(coalescer.is_pending());
        assert!(!coalescer.ready(t0, true));
        coalescer.finish(t0 + Duration::from_millis(100));
        // The trailing scan waits for the minimum interval.
        assert!(!coalescer.ready(t0 + Duration::from_millis(1999), true));
        assert!(coalescer.ready(t0 + MIN_RESCAN_INTERVAL, true));
        coalescer.begin(t0 + MIN_RESCAN_INTERVAL);
        assert!(!coalescer.is_pending());
    }

    #[test]
    fn minimum_interval_blocks_rapid_rescans() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        coalescer.on_change(WatchChange::Dirty);
        assert!(coalescer.ready(t0, true));
        coalescer.begin(t0);
        coalescer.finish(t0 + Duration::from_millis(50));

        coalescer.on_change(WatchChange::Dirty);
        assert!(!coalescer.ready(t0 + Duration::from_millis(1500), true));
        assert!(coalescer.ready(t0 + Duration::from_secs(2), true));
    }

    #[test]
    fn slow_scans_back_off_to_five_seconds() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        coalescer.begin(t0);
        assert_eq!(
            coalescer.finish(t0 + Duration::from_millis(400)),
            SLOW_RESCAN_INTERVAL
        );

        coalescer.on_change(WatchChange::Dirty);
        assert!(!coalescer.ready(t0 + Duration::from_millis(2500), true));
        assert!(coalescer.ready(t0 + SLOW_RESCAN_INTERVAL, true));

        // A later fast scan relaxes the interval again.
        coalescer.begin(t0 + SLOW_RESCAN_INTERVAL);
        assert_eq!(
            coalescer.finish(t0 + SLOW_RESCAN_INTERVAL + Duration::from_millis(20)),
            MIN_RESCAN_INTERVAL
        );
    }

    #[test]
    fn rescan_change_ignores_the_minimum_interval() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        coalescer.begin(t0);
        coalescer.finish(t0 + Duration::from_millis(50));

        coalescer.on_change(WatchChange::Dirty);
        assert!(!coalescer.ready(t0 + Duration::from_millis(100), true));

        coalescer.on_change(WatchChange::Rescan);
        assert!(coalescer.ready(t0 + Duration::from_millis(100), true));
    }

    #[test]
    fn rescan_during_a_scan_is_not_lost() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        coalescer.begin(t0);
        coalescer.on_change(WatchChange::Rescan);
        coalescer.finish(t0 + Duration::from_millis(50));
        assert!(coalescer.ready(t0 + Duration::from_millis(50), true));
    }

    #[test]
    fn reset_invalidates_an_older_scan_completion() {
        let mut coalescer = RescanCoalescer::new();
        let t0 = Instant::now();
        let old_epoch = coalescer.epoch();
        coalescer.begin(t0);

        // A→B→A replaces the coalescer, then a new A scan starts.
        coalescer.reset();
        coalescer.on_change(WatchChange::Dirty);
        coalescer.begin(t0 + Duration::from_millis(10));

        // The old scan completes late and must not clear the new active scan.
        assert!(
            coalescer
                .finish_if_epoch(old_epoch, t0 + Duration::from_millis(20))
                .is_none()
        );
        assert!(!coalescer.ready(t0 + Duration::from_secs(10), true));
    }

    #[test]
    fn lifecycle_starts_once_per_root_and_restarts_on_change() {
        let temp = temp_root();
        let root_a = temp.path().join("a");
        let root_b = temp.path().join("b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let root_a = root_a.canonicalize().unwrap();
        let root_b = root_b.canonicalize().unwrap();

        let mut lifecycle = WatchLifecycle::default();
        let first = lifecycle.generation();
        assert!(lifecycle.ensure(&root_a));
        assert!(lifecycle.generation() > first);
        // Same root is idempotent: no restart.
        let generation = lifecycle.generation();
        assert!(!lifecycle.ensure(&root_a));
        assert_eq!(lifecycle.generation(), generation);

        // A different root replaces the old one.
        assert!(lifecycle.ensure(&root_b));
        assert_eq!(lifecycle.root(), Some(root_b.as_path()));
        assert!(lifecycle.generation() > generation);

        // Removing the workspace stops watching and allows the same root to
        // be watched again later.
        lifecycle.stop();
        assert_eq!(lifecycle.root(), None);
        assert!(lifecycle.ensure(&root_a));
    }

    #[test]
    fn lifecycle_allows_retry_after_a_failed_start() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        let mut lifecycle = WatchLifecycle::default();
        assert!(lifecycle.ensure(&root));
        lifecycle.start_failed();
        assert!(lifecycle.ensure(&root));
    }

    #[test]
    #[ignore = "requires OS filesystem notifications"]
    fn real_watcher_reports_create_write_and_delete() {
        let temp = temp_root();
        let root = temp.path().canonicalize().unwrap();
        let watch = WorkspaceWatch::start(&root, Arc::new(SelfWriteRegistry::new()))
            .expect("start watcher");
        let note = root.join("note.md");

        std::fs::write(&note, "# Note\n").expect("create note");
        wait_for_dirty(&watch);

        std::fs::write(&note, "# Note changed\n").expect("write note");
        wait_for_dirty(&watch);

        std::fs::remove_file(&note).expect("delete note");
        wait_for_dirty(&watch);
    }

    fn wait_for_dirty(watch: &WorkspaceWatch) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if watch.try_recv_dirty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("watcher did not report a change within 10 seconds");
    }
}
