//! Filesystem-facing workspace support.
//!
//! `scan` and `search` perform blocking filesystem work. Callers should run them
//! on a background executor. All traversal is bounded and never follows
//! symlinks or hidden entries.

mod recycle;

use std::{
    cmp::{Ordering as CmpOrdering, Reverse},
    collections::{BinaryHeap, HashSet, VecDeque},
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Read},
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    document::{Document, Format},
    durability::{self, AtomicWriteOptions, FileMode, StagedWrite, WriteOutcome, sync_directory},
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
#[cfg(test)]
use std::collections::HashMap;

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
/// Hard cap for one full-document match set. Replacement refuses an incomplete
/// set instead of allocating ranges without bound.
const MAX_LITERAL_RANGES: usize = 1_000_000;
/// Refuse pathologically long literal queries instead of running an unbounded
/// matcher. Normal prose queries are far below this.
const MAX_LITERAL_QUERY_CHARS: usize = 16_384;
/// Search results only display preview highlights; a much smaller per-line cap
/// keeps a single pathological line from dominating the UI result model.
const MAX_SEARCH_LINE_RANGES: usize = 4_096;
/// Upper bound on the summed file sizes recorded by one polling snapshot. The
/// snapshot walker also caps entries, so a single poll never scans an
/// unbounded workspace.
#[cfg(test)]
const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
const SEARCH_TIME_BUDGET: Duration = Duration::from_secs(3);
const MAX_ACTION_DEPTH: usize = 64;
const RESERVED_DIR: &str = ".inkling";
const SESSION_FILE: &str = "session.recover";
const RECENT_WORKSPACES_FILE: &str = "workspaces.recent";
const PREFERENCES_FILE: &str = "preferences.config";
const RECOVERY_FILE: &str = "recovery.recover";
const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
const MAX_PREFERENCES_BYTES: usize = 1024;
const SESSION_FORMAT_PREFIX: &[u8] = b"\0inkling-session";
// Only the current session layout is readable. Retired layouts are backed up
// and replaced; a future version is left untouched and never migrated.
const SESSION_VERSION: u8 = 4;
const SESSION_MAGIC: &[u8] = b"\0inkling-session\x04";
const SESSION_FOLD_LIMIT: usize = 2_048;
const DEFAULT_WINDOW_WIDTH: f32 = 1080.;
const DEFAULT_WINDOW_HEIGHT: f32 = 720.;
const MIN_WINDOW_WIDTH: f32 = 440.;
const MIN_WINDOW_HEIGHT: f32 = 340.;
const MAX_WINDOW_SIDE: f32 = 16_384.;
const RECENT_WORKSPACES_MAGIC: &[u8] = b"\0inkling-workspaces\x01";
const PREFERENCES_FORMAT_PREFIX: &[u8] = b"\0inkling-preferences";
const PREFERENCES_VERSION: u8 = 2;
const PREFERENCES_MAGIC: &[u8] = b"\0inkling-preferences\x02";
const RECOVERY_MAGIC: &[u8] = b"\0inkling-recovery\x02";
static NEXT_UNIQUE: AtomicU64 = AtomicU64::new(0);
// State files are independent entries in the same directory. One lock per
// domain keeps a slow session write from starving the shutdown recovery path
// (and vice versa) while still serializing writers to the same file.
static SESSION_WRITE_LOCK: Mutex<()> = Mutex::new(());
static RECOVERY_WRITE_LOCK: Mutex<()> = Mutex::new(());
static PREFERENCES_WRITE_LOCK: Mutex<()> = Mutex::new(());
static RECENT_WORKSPACES_WRITE_LOCK: Mutex<()> = Mutex::new(());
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
    /// Number of non-overlapping literal occurrences on this line.
    pub occurrences: usize,
    /// Byte ranges relative to the full line, before preview normalization.
    /// They are display-only: replacement always re-matches the full text.
    pub ranges: Vec<Range<usize>>,
    /// Byte ranges relative to `preview`, mapped from `ranges` while the
    /// preview was built. Whitespace folding and truncation can make a range
    /// invisible; the sidebar then shows an occurrence hint instead of silently
    /// dropping the highlight.
    pub preview_ranges: Vec<Range<usize>>,
}

/// Literal search options shared by sidebar search and Replace All. The
/// default matches the historical sidebar behavior: case-insensitive and not
/// restricted to whole words.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// Comma-separated glob patterns were already split by the caller. An empty
    /// include list means every supported document is eligible.
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl SearchOptions {
    pub(crate) fn normalized(&self) -> Self {
        Self {
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            include: normalize_patterns(&self.include),
            exclude: normalize_patterns(&self.exclude),
        }
    }

    pub(crate) fn find_options(&self) -> LiteralFindOptions {
        LiteralFindOptions {
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
        }
    }
}

/// Literal matching options mirrored from the editor's source find engine.
/// They live here so the filesystem module stays self-contained for the QA
/// harness and so search, results and Replace All share one implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiteralFindOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
}

/// Byte ranges for non-overlapping literal occurrences in `text`, capped so a
/// single-character query in a large file cannot allocate an unbounded result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiteralRangeOutcome {
    pub ranges: Vec<Range<usize>>,
    /// True when more matches existed than the caller's cap, or the query
    /// exceeded the supported length.
    pub truncated: bool,
    pub cancelled: bool,
    pub timed_out: bool,
}

/// Convenience wrapper for display-sized inputs (previews, tests). Production
/// filesystem paths use [`find_literal_ranges_limited`] with an explicit cap.
pub(crate) fn find_literal_ranges(
    text: &str,
    query: &str,
    options: LiteralFindOptions,
) -> Vec<Range<usize>> {
    find_literal_ranges_limited(text, query, options, MAX_LITERAL_RANGES).ranges
}

/// Byte ranges for non-overlapping literal occurrences in `text`. Matching is
/// case-insensitive by default, folds one character at a time, and keeps the
/// original UTF-8 byte boundaries. At most `limit` ranges are collected; the
/// caller must treat `truncated` as an incomplete match set.
pub(crate) fn find_literal_ranges_limited(
    text: &str,
    query: &str,
    options: LiteralFindOptions,
    limit: usize,
) -> LiteralRangeOutcome {
    find_literal_ranges_with_context(
        text,
        query,
        options,
        limit,
        None,
        Instant::now() + SEARCH_TIME_BUDGET,
    )
}

/// Cancellable/deadline-aware variant used by search and replacement. Work is
/// checked periodically inside the matching loop, so Esc does not have to wait
/// for a whole large file.
pub(crate) fn find_literal_ranges_cancellable(
    text: &str,
    query: &str,
    options: LiteralFindOptions,
    limit: usize,
    cancel: &SearchCancel,
    deadline: Instant,
) -> LiteralRangeOutcome {
    find_literal_ranges_with_context(text, query, options, limit, Some(cancel), deadline)
}

fn find_literal_ranges_with_context(
    text: &str,
    query: &str,
    options: LiteralFindOptions,
    limit: usize,
    cancel: Option<&SearchCancel>,
    deadline: Instant,
) -> LiteralRangeOutcome {
    if query.is_empty() || limit == 0 {
        return LiteralRangeOutcome::default();
    }
    if let Some(stop) = literal_stop_reason(cancel, deadline) {
        return stop.into_outcome();
    }
    if query.chars().take(MAX_LITERAL_QUERY_CHARS + 1).count() > MAX_LITERAL_QUERY_CHARS {
        return LiteralRangeOutcome {
            truncated: true,
            ..LiteralRangeOutcome::default()
        };
    }
    if options.case_sensitive {
        case_sensitive_literal_ranges(text, query, options.whole_word, limit, cancel, deadline)
    } else {
        let folded_query = fold_literal_search(query);
        let query_chars = folded_query.chars().collect::<Vec<_>>();
        if query_chars.len() > MAX_LITERAL_QUERY_CHARS {
            return LiteralRangeOutcome {
                truncated: true,
                ..LiteralRangeOutcome::default()
            };
        }
        if query_chars.is_empty() {
            return LiteralRangeOutcome::default();
        }
        case_insensitive_literal_ranges(
            text,
            &query_chars,
            options.whole_word,
            limit,
            cancel,
            deadline,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiteralStop {
    Cancelled,
    TimedOut,
}

impl LiteralStop {
    fn into_outcome(self) -> LiteralRangeOutcome {
        match self {
            Self::Cancelled => LiteralRangeOutcome {
                cancelled: true,
                ..LiteralRangeOutcome::default()
            },
            Self::TimedOut => LiteralRangeOutcome {
                timed_out: true,
                ..LiteralRangeOutcome::default()
            },
        }
    }
}

fn literal_stop_reason(cancel: Option<&SearchCancel>, deadline: Instant) -> Option<LiteralStop> {
    if cancel.is_some_and(SearchCancel::is_cancelled) {
        Some(LiteralStop::Cancelled)
    } else if Instant::now() >= deadline {
        Some(LiteralStop::TimedOut)
    } else {
        None
    }
}

fn case_sensitive_literal_ranges(
    text: &str,
    query: &str,
    whole_word: bool,
    limit: usize,
    cancel: Option<&SearchCancel>,
    deadline: Instant,
) -> LiteralRangeOutcome {
    let mut ranges = Vec::new();
    let mut from = 0usize;
    let mut checked = 0usize;
    while from <= text.len() {
        checked += 1;
        if checked.is_multiple_of(1024)
            && let Some(stop) = literal_stop_reason(cancel, deadline)
        {
            return match stop {
                LiteralStop::Cancelled => LiteralRangeOutcome {
                    ranges,
                    cancelled: true,
                    ..LiteralRangeOutcome::default()
                },
                LiteralStop::TimedOut => LiteralRangeOutcome {
                    ranges,
                    timed_out: true,
                    ..LiteralRangeOutcome::default()
                },
            };
        }
        let Some(relative) = text[from..].find(query) else {
            break;
        };
        let start = from + relative;
        let range = start..start + query.len();
        from = range.end;
        if whole_word && !is_literal_whole_word(text, &range) {
            continue;
        }
        if ranges.len() >= limit {
            return LiteralRangeOutcome {
                ranges,
                truncated: true,
                cancelled: false,
                timed_out: false,
            };
        }
        ranges.push(range);
    }
    LiteralRangeOutcome {
        ranges,
        truncated: false,
        cancelled: false,
        timed_out: false,
    }
}

/// Linear-time folded matching (KMP) plus a small ring of original byte ranges.
/// This avoids both whole-file folded buffers and O(n·m) window comparisons.
fn case_insensitive_literal_ranges(
    text: &str,
    query_chars: &[char],
    whole_word: bool,
    limit: usize,
    cancel: Option<&SearchCancel>,
    deadline: Instant,
) -> LiteralRangeOutcome {
    let query_len = query_chars.len();
    let mut failure = vec![0usize; query_len];
    for index in 1..query_len {
        let mut matched = failure[index - 1];
        while matched > 0 && query_chars[index] != query_chars[matched] {
            matched = failure[matched - 1];
        }
        if query_chars[index] == query_chars[matched] {
            matched += 1;
        }
        failure[index] = matched;
    }

    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut range_ring: VecDeque<(usize, usize)> = VecDeque::with_capacity(query_len);
    let mut matched = 0usize;
    let mut last_raw_end: Option<usize> = None;
    let mut work = 0usize;
    for (offset, character) in text.char_indices() {
        let character_end = offset + character.len_utf8();
        for lower in character.to_lowercase() {
            work += 1;
            if work.is_multiple_of(2048)
                && let Some(stop) = literal_stop_reason(cancel, deadline)
            {
                return match stop {
                    LiteralStop::Cancelled => LiteralRangeOutcome {
                        ranges,
                        cancelled: true,
                        ..LiteralRangeOutcome::default()
                    },
                    LiteralStop::TimedOut => LiteralRangeOutcome {
                        ranges,
                        timed_out: true,
                        ..LiteralRangeOutcome::default()
                    },
                };
            }
            while matched > 0 && query_chars[matched] != lower {
                matched = failure[matched - 1];
                while range_ring.len() > matched {
                    range_ring.pop_front();
                }
            }
            if query_chars[matched] == lower {
                matched += 1;
                range_ring.push_back((offset, character_end));
            } else {
                range_ring.clear();
            }
            if matched != query_len {
                continue;
            }
            let range = range_ring.front().map(|unit| unit.0).unwrap_or(offset)
                ..range_ring
                    .back()
                    .map(|unit| unit.1)
                    .unwrap_or(character_end);
            matched = 0;
            range_ring.clear();
            // Lowercase expansion can make another folded start map back to
            // the same source character. Keep the raw result ordered and
            // non-overlapping, matching `match_indices` behavior.
            if range.is_empty() || last_raw_end.is_some_and(|last| range.start < last) {
                continue;
            }
            last_raw_end = Some(range.end);
            // Whole-word filtering happens before limit accounting, so an
            // embedded substring cannot make a complete plan look truncated.
            if whole_word && !is_literal_whole_word(text, &range) {
                continue;
            }
            if ranges.len() >= limit {
                return LiteralRangeOutcome {
                    ranges,
                    truncated: true,
                    cancelled: false,
                    timed_out: false,
                };
            }
            ranges.push(range);
        }
    }
    LiteralRangeOutcome {
        ranges,
        truncated: false,
        cancelled: false,
        timed_out: false,
    }
}

fn fold_literal_search(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

pub(crate) fn literal_query_too_long(query: &str, options: &SearchOptions) -> bool {
    if query.chars().take(MAX_LITERAL_QUERY_CHARS + 1).count() > MAX_LITERAL_QUERY_CHARS {
        return true;
    }
    if options.case_sensitive {
        false
    } else {
        fold_literal_search(query)
            .chars()
            .take(MAX_LITERAL_QUERY_CHARS + 1)
            .count()
            > MAX_LITERAL_QUERY_CHARS
    }
}

fn is_literal_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn is_literal_whole_word(text: &str, range: &Range<usize>) -> bool {
    let before = text[..range.start].chars().next_back();
    let after = text[range.end..].chars().next();
    !before.is_some_and(is_literal_word_character) && !after.is_some_and(is_literal_word_character)
}

/// Compiled include/exclude globs for workspace-relative paths. Excludes take
/// priority. A pattern without a slash also matches at any depth, so `*.md`
/// works like it does in common search tools while `src/**` stays scoped.
#[derive(Clone, Debug)]
pub struct SearchFilters {
    include: GlobSet,
    exclude: GlobSet,
    include_is_empty: bool,
}

impl SearchFilters {
    pub fn new(options: &SearchOptions) -> io::Result<Self> {
        let options = options.normalized();
        Ok(Self {
            include_is_empty: options.include.is_empty(),
            include: compile_globs(&options.include)?,
            exclude: compile_globs(&options.exclude)?,
        })
    }

    pub fn matches_relative(&self, relative: &Path) -> bool {
        let path = glob_relative(relative);
        if self.exclude.is_match(&path) {
            return false;
        }
        self.include_is_empty || self.include.is_match(&path)
    }
}

fn normalize_patterns(patterns: &[String]) -> Vec<String> {
    patterns
        .iter()
        .flat_map(|pattern| parse_search_patterns(pattern))
        .collect()
}

/// Splits a comma-separated filter box while leaving commas inside glob
/// alternation groups (`{a,b}`) and character classes (`[a,b]`) intact.
pub fn parse_search_patterns(input: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    let mut current = String::new();
    let mut braces = 0usize;
    let mut brackets = 0usize;
    for character in input.chars() {
        match character {
            '{' => {
                braces += 1;
                current.push(character);
            }
            '}' => {
                braces = braces.saturating_sub(1);
                current.push(character);
            }
            '[' => {
                brackets += 1;
                current.push(character);
            }
            ']' => {
                brackets = brackets.saturating_sub(1);
                current.push(character);
            }
            ',' if braces == 0 && brackets == 0 => {
                patterns.push(std::mem::take(&mut current));
            }
            _ => current.push(character),
        }
    }
    patterns.push(current);
    patterns
        .into_iter()
        .map(|pattern| pattern.trim().replace('\\', "/"))
        .filter(|pattern| !pattern.is_empty())
        .collect()
}

fn compile_globs(patterns: &[String]) -> io::Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let mut globs = vec![pattern.clone()];
        if !pattern.contains('/') {
            globs.push(format!("**/{pattern}"));
        }
        for glob in globs {
            let compiled = GlobBuilder::new(&glob)
                .literal_separator(true)
                .build()
                .map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        trf!(
                            "过滤规则“{pattern}”无效：{error}",
                            "Invalid filter pattern “{pattern}”: {error}",
                            pattern = glob,
                            error = error
                        ),
                    )
                })?;
            builder.add(compiled);
        }
    }
    builder.build().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            trf!(
                "过滤规则无效：{error}",
                "Invalid filter pattern: {error}",
                error = error
            ),
        )
    })
}

fn glob_relative(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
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

/// Why a content search may not describe the complete workspace. Each reason
/// is independent so the UI can name the actual limit instead of reporting
/// every incomplete result set as a result-count ceiling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchTruncation {
    /// A directory or entry could not be read during traversal.
    pub scan_incomplete: bool,
    /// The entry cap or depth cap stopped traversal before the workspace was
    /// exhausted. This is a deliberate limit, not an unreadable folder.
    pub scan_limit: bool,
    /// More results existed than the caller's result limit allowed.
    pub result_limit: bool,
    /// [`MAX_SEARCH_FILES`] stopped the scan before every entry was opened.
    pub file_limit: bool,
    /// [`MAX_SEARCH_TOTAL_BYTES`] or the caller's byte budget was exhausted.
    pub byte_budget: bool,
    /// [`SEARCH_TIME_BUDGET`] expired before the scan completed.
    pub time_budget: bool,
}

impl SearchTruncation {
    pub fn is_truncated(self) -> bool {
        self.scan_incomplete
            || self.scan_limit
            || self.result_limit
            || self.file_limit
            || self.byte_budget
            || self.time_budget
    }
}

/// A partial or complete content-search result. `truncation` identifies which
/// bound (if any) stopped traversal before the workspace was exhausted;
/// `cancelled` distinguishes a user cancellation from those bounds.
/// `skipped_oversized` and `skipped_unreadable` count files that were never
/// searched at all, so a caller can report them even when the traversal itself
/// completed (for example when the last entry is oversized).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchOutcome {
    pub matches: Vec<Match>,
    pub cancelled: bool,
    pub truncation: SearchTruncation,
    pub query_too_long: bool,
    pub files_searched: usize,
    /// Files skipped because they exceed [`MAX_SEARCH_FILE_BYTES`].
    pub skipped_oversized: usize,
    /// Files skipped because they are links, non-regular, unreadable or not
    /// valid UTF-8 text.
    pub skipped_unreadable: usize,
}

impl SearchOutcome {
    #[cfg(test)]
    pub fn is_truncated(&self) -> bool {
        self.truncation.is_truncated()
    }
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

/// Editing surface recorded for one restorable tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMode {
    Rich,
    Source,
    Reading,
}

impl SessionMode {
    const fn bits(self) -> u8 {
        match self {
            Self::Rich => 0,
            Self::Source => 1,
            Self::Reading => 2,
        }
    }

    fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            0 => Some(Self::Rich),
            1 => Some(Self::Source),
            2 => Some(Self::Reading),
            _ => None,
        }
    }
}

/// A source-range selection in byte offsets. The direction is preserved by
/// keeping anchor and cursor separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionSelection {
    pub anchor_byte: u64,
    pub cursor_byte: u64,
}

/// A source-line viewport anchor shared by the Source, Rich and Reading
/// surfaces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionViewport {
    pub source_line: u32,
    pub intra_row: f32,
}

/// Restored window posture. Fullscreen is deliberately not represented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionWindowState {
    Windowed,
    Maximized,
}

/// Logical-pixel window geometry. `state` distinguishes a maximized window
/// from the restore bounds stored alongside it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionWindow {
    pub state: SessionWindowState,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// One persisted document tab. Only path and view state are stored; document
/// text never enters the session file.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionTab {
    pub path: PathBuf,
    pub mode: SessionMode,
    pub content_sha256: [u8; 32],
    pub selection: Option<SessionSelection>,
    pub editor_viewport: Option<SessionViewport>,
    pub reader_viewport: Option<SessionViewport>,
    /// Zero-based heading source lines that were explicitly folded.
    pub folded_headings: Vec<u32>,
    /// One-based source lines marked as bookmarks.
    pub bookmarks: Vec<u32>,
}

impl SessionTab {
    /// A path-only tab used by the lightweight session helper. The empty hash
    /// is never restored as state because it cannot match real content.
    pub fn path_only(path: PathBuf) -> Self {
        Self {
            path,
            mode: SessionMode::Rich,
            content_sha256: [0; 32],
            selection: None,
            editor_viewport: None,
            reader_viewport: None,
            folded_headings: Vec::new(),
            bookmarks: Vec::new(),
        }
    }
}

/// SHA-256 of the normalized document text (LF, no BOM) used to decide
/// whether persisted selection/folds/bookmarks still describe this file.
pub fn session_content_hash(text: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    let mut digest = Sha256::new();
    digest.update(text.as_bytes());
    digest.finalize().into()
}

/// A small persisted workspace session for restoring the last folder, open
/// tabs and window posture.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub workspace: Option<PathBuf>,
    /// Restorable document tabs in tab order. Preview, dirty, forced Save As
    /// and untitled tabs are never stored by the host.
    pub tabs: Vec<SessionTab>,
    /// Index into `tabs` of the tab that was active at the last save.
    pub active_tab: Option<usize>,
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
    /// Last windowed or maximized geometry. Fullscreen is not restored.
    pub window: Option<SessionWindow>,
    /// Stable platform display identity for `window`, when the platform
    /// exposes one. Used before geometric selection so macOS screen-local
    /// coordinates cannot send a secondary-display window to the primary.
    pub window_display_uuid: Option<[u8; 16]>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            workspace: None,
            tabs: Vec::new(),
            active_tab: None,
            recent_files: Vec::new(),
            focus_mode: false,
            typewriter_mode: false,
            sidebar_visible: true,
            sidebar_width: None,
            window: None,
            window_display_uuid: None,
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
    /// A retired layout was backed up and deliberately not restored.
    Retired {
        path: PathBuf,
    },
    Preserved {
        path: PathBuf,
        error: io::Error,
    },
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

/// A link rewrite that was skipped because the file changed between planning
/// and writing. The external content is kept; the rewrite must not be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewriteConflict {
    pub path: PathBuf,
}

/// The path mapping for one completed move. Callers should pass open document
/// paths through `rebase` before refreshing tabs or saved sessions.
///
/// A move can complete without rewriting some links or without a confirmed
/// directory sync. Those cases are reported here instead of as `Err`, because
/// the file was already moved and callers must still rebase open paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveNotice {
    pub root: PathBuf,
    pub from: PathBuf,
    pub to: PathBuf,
    pub is_dir: bool,
    /// The moved note was changed on disk before its link rewrite, so the move
    /// completed with the old link text left intact.
    pub rewrite_conflict: Option<RewriteConflict>,
    /// Sibling notes whose link rewrite was skipped for the same reason.
    pub conflicted_siblings: Vec<PathBuf>,
    /// Sibling notes that were rewritten on disk and need their open tabs
    /// reloaded or flagged as externally changed.
    pub rewritten_siblings: Vec<PathBuf>,
    /// The move and content replacement completed, but a directory sync could
    /// not confirm durability. The message is ready to show to the user.
    pub durability_warning: Option<String>,
    /// A content rewrite failed after the entry had already moved, and either
    /// restoring the rewritten notes or moving the entry back also failed. The
    /// entry stays at its new location, so callers must still rebase open
    /// paths; the message names the moved path.
    pub recovery_warning: Option<String>,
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
    let mut entries = Vec::new();
    walk_workspace(
        root,
        files,
        cancel,
        MAX_SCAN_ENTRIES,
        false,
        |entry, _metadata| {
            entries.push(entry);
            Ok(true)
        },
    )?;
    Ok(entries)
}

/// Result of one bounded workspace traversal. `root` and the truncation bank
/// are consumed by the search/polling snapshot APIs.
#[cfg_attr(not(test), allow(dead_code))]
struct WalkOutcome {
    root: PathBuf,
    /// An entry or folder could not be read at this instant, so the view is
    /// incomplete for a reason other than a caller limit.
    unreadable: bool,
    /// The entry cap, the depth cap or the caller's `on_entry` cap stopped the
    /// walk before the tree was exhausted.
    limited: bool,
}

impl WalkOutcome {
    #[cfg(test)]
    fn truncated(&self) -> bool {
        self.unreadable || self.limited
    }
}

/// Shared bounded depth-first walker used by the plain scans and by the polling
/// snapshot backend. It applies the same hidden/symlink/managed-asset/depth
/// policy for both callers. `on_entry` receives the entry plus, when
/// `need_metadata` is set, metadata already read for a directory or the
/// non-following metadata of an ordinary file. Returning `Ok(false)` stops the
/// walk and marks the outcome as truncated.
fn walk_workspace(
    root: &Path,
    files: ScanFiles,
    cancel: &SearchCancel,
    max_entries: usize,
    need_metadata: bool,
    mut on_entry: impl FnMut(Entry, Option<fs::Metadata>) -> io::Result<bool>,
) -> io::Result<WalkOutcome> {
    let root = canonical_directory(root)?;
    let mut accepted = 0usize;
    let mut unreadable = false;
    let mut limited = false;
    let mut stopped = false;
    let mut visited = HashSet::new();
    let mut stack = vec![(root.clone(), PathBuf::new())];

    visited.insert(root.clone());
    while let Some((directory, directory_relative)) = stack.pop() {
        if accepted >= max_entries {
            // A queued directory still has unvisited entries.
            limited = true;
            break;
        }
        if cancel.is_cancelled() {
            break;
        }

        let is_root = directory == root;
        let (mut children, children_incomplete) = match read_sorted_children(&directory) {
            Ok(children) => children,
            Err(error) if !is_root && is_transient(&error) => {
                // The folder is visible in its parent but unreadable at this
                // instant. Treat the view as incomplete instead of letting a
                // diff report its contents as removed.
                unreadable = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        unreadable |= children_incomplete;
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
            if accepted >= max_entries {
                limited = true;
                stopped = true;
                break;
            }
            if cancel.is_cancelled() {
                stopped = true;
                break;
            }
            let child_name = child.file_name();
            let Some(name) = child_name.to_str().filter(|name| is_safe_name(name)) else {
                continue;
            };
            let file_type = match child.file_type() {
                Ok(file_type) => file_type,
                Err(error) if is_transient(&error) => {
                    unreadable = true;
                    continue;
                }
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
            let relative = directory_relative.join(name);
            if !is_safe_relative(&relative) {
                continue;
            }
            if file_type.is_dir() {
                if managed_assets.contains(name) {
                    continue;
                }
                if relative.components().count() > MAX_SCAN_DEPTH {
                    limited = true;
                    continue;
                }
                let canonical = match path.canonicalize() {
                    Ok(canonical) => canonical,
                    Err(error) if is_transient(&error) => {
                        unreadable = true;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                // This also catches a directory replaced by a symlink between
                // `file_type` and canonicalization.
                if !canonical.starts_with(&root) || !visited.insert(canonical.clone()) {
                    continue;
                }
                // Preserve the scan policy: a directory whose metadata cannot
                // be read at this instant is skipped rather than failing the
                // whole walk.
                let metadata = match fs::metadata(&canonical) {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        unreadable = true;
                        continue;
                    }
                };
                if !metadata.is_dir() {
                    continue;
                }
                accepted += 1;
                let entry = Entry {
                    path: canonical.clone(),
                    relative: relative.clone(),
                    is_dir: true,
                };
                let keep_going = on_entry(entry, Some(metadata))?;
                stack.push((canonical, relative));
                if !keep_going {
                    limited = true;
                    stopped = true;
                    break;
                }
            } else if file_type.is_file()
                && (files == ScanFiles::AllOrdinary || is_supported_document(&path))
            {
                let metadata = if need_metadata {
                    match child.metadata() {
                        Ok(metadata) => Some(metadata),
                        Err(error) if is_transient(&error) => {
                            unreadable = true;
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
                accepted += 1;
                let entry = Entry {
                    path,
                    relative,
                    is_dir: false,
                };
                if !on_entry(entry, metadata)? {
                    limited = true;
                    stopped = true;
                    break;
                }
            }
        }
        if stopped {
            break;
        }
    }

    Ok(WalkOutcome {
        root,
        unreadable,
        limited,
    })
}

/// Limits applied to one polling snapshot. Both values are clamped to the
/// workspace scan ceilings, so a caller cannot raise them above the existing
/// scan bounds.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotLimits {
    /// Maximum number of tracked directories and files.
    pub max_entries: usize,
    /// Maximum summed file size of tracked files, in bytes.
    pub max_bytes: u64,
}

#[cfg(test)]
impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_SCAN_ENTRIES,
            max_bytes: MAX_SNAPSHOT_BYTES,
        }
    }
}

/// One directory or ordinary file recorded in a [`WorkspaceSnapshot`].
/// `modified` is `None` when the platform cannot report a modification time.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub is_dir: bool,
    pub modified: Option<SystemTime>,
    pub size: u64,
}

/// A bounded point-in-time view of a workspace for polling-based change
/// detection. `truncated` means the view is incomplete: a limit stopped the
/// walk or a transient filesystem error hid an entry that could not be read at
/// this instant. Callers should prefer a full rescan over a diff, because a
/// diff against an incomplete view can report unreadable entries as removed.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub root: PathBuf,
    pub entries: Vec<SnapshotEntry>,
    pub truncated: bool,
}

/// Paths that differ between two snapshots, relative to the workspace root.
/// Directories are reported when added or removed; a node whose type changed,
/// or a file whose size or modification time changed, is reported as modified.
/// When `truncated` is set the diff may be incomplete because a limit or a
/// transient unreadable entry made one of the snapshots incomplete.
#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceChanges {
    pub added: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub truncated: bool,
}

/// Scans `root` into a bounded snapshot for polling-based change detection.
/// Hidden entries, symlinks, managed asset directories, the depth cap and the
/// entry cap follow [`scan_file_tree`]'s policy (unsupported ordinary files are
/// still tracked because the explorer shows them). This is a polling backend:
/// no filesystem-notification dependency is used, and the app is expected to
/// call it on a timer.
#[cfg(test)]
pub fn scan_workspace_snapshot(root: &Path) -> io::Result<WorkspaceSnapshot> {
    scan_workspace_snapshot_with_limits(root, SnapshotLimits::default())
}

/// Snapshot variant with an explicit entry/byte budget. Both limits are clamped
/// to the scan ceilings; the returned `truncated` flag reports whether a limit
/// cut the walk short or a transient filesystem error made an entry unreadable.
#[cfg(test)]
pub fn scan_workspace_snapshot_with_limits(
    root: &Path,
    limits: SnapshotLimits,
) -> io::Result<WorkspaceSnapshot> {
    let max_entries = limits.max_entries.min(MAX_SCAN_ENTRIES);
    let max_bytes = limits.max_bytes.min(MAX_SNAPSHOT_BYTES);
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let outcome = walk_workspace(
        root,
        ScanFiles::AllOrdinary,
        &SearchCancel::new(),
        max_entries,
        true,
        |entry, metadata| {
            if !entry.is_dir {
                let size = metadata.as_ref().map_or(0, |metadata| metadata.len());
                if total_bytes.saturating_add(size) > max_bytes {
                    return Ok(false);
                }
                total_bytes += size;
            }
            let modified = metadata
                .as_ref()
                .and_then(|metadata| metadata.modified().ok());
            let size = metadata.as_ref().map_or(0, |metadata| metadata.len());
            entries.push(SnapshotEntry {
                path: entry.path,
                relative: entry.relative,
                is_dir: entry.is_dir,
                modified,
                size,
            });
            Ok(true)
        },
    )?;
    let truncated = outcome.truncated();
    Ok(WorkspaceSnapshot {
        root: outcome.root,
        entries,
        truncated,
    })
}

/// Compares two snapshots from the same workspace and returns the relative
/// paths that were added, removed or modified. Results are sorted for stable
/// rendering. Snapshots from different roots are rejected. A truncated pair
/// yields a diff that may contain false removals, so callers should rescan.
#[cfg(test)]
pub fn diff_workspace_snapshot(
    previous: &WorkspaceSnapshot,
    current: &WorkspaceSnapshot,
) -> io::Result<WorkspaceChanges> {
    if previous.root != current.root {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "快照必须来自同一个工作区",
                "Snapshots must come from the same workspace"
            ),
        ));
    }

    let previous_by_path = previous
        .entries
        .iter()
        .map(|entry| (entry.relative.clone(), entry))
        .collect::<HashMap<PathBuf, &SnapshotEntry>>();
    let current_by_path = current
        .entries
        .iter()
        .map(|entry| (entry.relative.clone(), entry))
        .collect::<HashMap<PathBuf, &SnapshotEntry>>();

    let mut changes = WorkspaceChanges {
        truncated: previous.truncated || current.truncated,
        ..WorkspaceChanges::default()
    };
    for (relative, entry) in &current_by_path {
        match previous_by_path.get(relative) {
            None => changes.added.push(relative.clone()),
            Some(previous_entry) if snapshot_entry_changed(previous_entry, entry) => {
                changes.modified.push(relative.clone());
            }
            Some(_) => {}
        }
    }
    for relative in previous_by_path.keys() {
        if !current_by_path.contains_key(relative) {
            changes.removed.push(relative.clone());
        }
    }
    changes.added.sort();
    changes.removed.sort();
    changes.modified.sort();
    Ok(changes)
}

#[cfg(test)]
fn snapshot_entry_changed(previous: &SnapshotEntry, current: &SnapshotEntry) -> bool {
    if previous.is_dir != current.is_dir {
        return true;
    }
    if current.is_dir {
        // A directory's own mtime changes when a child is added or removed;
        // those children are reported individually, so avoid duplicate noise.
        return false;
    }
    previous.size != current.size || previous.modified != current.modified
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

/// Cancellable content search with the historical case-insensitive literal
/// options. The token is checked while scanning and between lines, so closing
/// or superseding a search stops filesystem work promptly.
pub fn search_cancellable(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &SearchCancel,
) -> io::Result<SearchOutcome> {
    search_cancellable_with_options(root, query, limit, &SearchOptions::default(), cancel)
}

/// Cancellable literal content search with case, whole-word and glob filters.
/// Include/exclude globs are evaluated against workspace-relative paths before
/// any file is opened, so an excluded file is never read for content.
pub fn search_cancellable_with_options(
    root: &Path,
    query: &str,
    limit: usize,
    options: &SearchOptions,
    cancel: &SearchCancel,
) -> io::Result<SearchOutcome> {
    search_cancellable_with_limits(
        root,
        query,
        limit,
        options,
        cancel,
        MAX_SEARCH_TOTAL_BYTES,
        SEARCH_TIME_BUDGET,
    )
}

fn search_cancellable_with_limits(
    root: &Path,
    query: &str,
    limit: usize,
    options: &SearchOptions,
    cancel: &SearchCancel,
    total_bytes: u64,
    time_budget: Duration,
) -> io::Result<SearchOutcome> {
    let root = canonical_directory(root)?;
    // Only use `trim` to decide that an all-whitespace query is empty. The
    // query itself stays verbatim so leading/trailing whitespace can match,
    // exactly like the editor's find engine.
    if query.trim().is_empty() || limit == 0 {
        return Ok(SearchOutcome::default());
    }
    let options = options.normalized();
    if literal_query_too_long(query, &options) {
        return Ok(SearchOutcome {
            query_too_long: true,
            ..SearchOutcome::default()
        });
    }
    let filters = SearchFilters::new(&options)?;
    let limit = limit.min(MAX_SEARCH_RESULTS);
    let (entries, scan_unreadable, scan_limited) =
        scan_entries_for_search(&root, &filters, cancel)?;
    let mut outcome = SearchOutcome {
        truncation: SearchTruncation {
            scan_incomplete: scan_unreadable,
            scan_limit: scan_limited,
            ..SearchTruncation::default()
        },
        ..SearchOutcome::default()
    };
    if cancel.is_cancelled() {
        outcome.cancelled = true;
        return Ok(outcome);
    }
    let mut remaining_bytes = total_bytes;
    let deadline = Instant::now() + time_budget;

    for entry in entries {
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
        if Instant::now() >= deadline {
            outcome.truncation.time_budget = true;
            break;
        }
        if outcome.files_searched >= MAX_SEARCH_FILES {
            outcome.truncation.file_limit = true;
            break;
        }
        if remaining_bytes == 0 {
            outcome.truncation.byte_budget = true;
            break;
        }
        let mut file_truncation = FileSearchTruncation::default();
        let mut file_cancelled = false;
        let mut file_timed_out = false;
        let mut file_skip = SearchFileSkip::None;
        let consumed = search_file(
            &entry.path,
            query,
            &options,
            SearchFileBudget {
                limit,
                budget_bytes: remaining_bytes,
                deadline,
            },
            cancel,
            &mut outcome.matches,
            &mut SearchFileState {
                truncation: &mut file_truncation,
                cancelled: &mut file_cancelled,
                timed_out: &mut file_timed_out,
                skip: &mut file_skip,
            },
        )?;
        remaining_bytes = remaining_bytes.saturating_sub(consumed);
        match file_skip {
            // Only a file that was actually opened and read counts as
            // searched; oversized/unreadable entries are reported separately.
            SearchFileSkip::None => outcome.files_searched += 1,
            SearchFileSkip::Oversized => outcome.skipped_oversized += 1,
            SearchFileSkip::Unreadable => outcome.skipped_unreadable += 1,
        }
        if file_cancelled {
            outcome.cancelled = true;
            break;
        }
        if file_timed_out {
            outcome.truncation.time_budget = true;
            break;
        }
        if file_truncation.budget {
            outcome.truncation.byte_budget = true;
            break;
        }
        if file_truncation.io {
            outcome.truncation.scan_incomplete = true;
            break;
        }
        if file_truncation.result_limit {
            outcome.truncation.result_limit = true;
            break;
        }
        if cancel.is_cancelled() {
            outcome.cancelled = true;
            break;
        }
    }
    Ok(outcome)
}

fn scan_entries_for_search(
    root: &Path,
    filters: &SearchFilters,
    cancel: &SearchCancel,
) -> io::Result<(Vec<Entry>, bool, bool)> {
    let mut entries = Vec::new();
    let outcome = walk_workspace(
        root,
        ScanFiles::DocumentsOnly,
        cancel,
        MAX_SCAN_ENTRIES,
        false,
        |entry, _metadata| {
            if !entry.is_dir && filters.matches_relative(&entry.relative) {
                entries.push(entry);
            }
            Ok(true)
        },
    )?;
    Ok((entries, outcome.unreadable, outcome.limited))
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

fn lock_state(lock: &'static Mutex<()>) -> std::sync::MutexGuard<'static, ()> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn state_write_lock_best_effort(
    lock: &'static Mutex<()>,
    budget: Duration,
) -> io::Result<std::sync::MutexGuard<'static, ()>> {
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if started.elapsed() >= budget {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "state write lock is busy",
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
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
        let _guard = lock_state(&SESSION_WRITE_LOCK);
        write_session_in(&self.directory, session)
    }

    pub(crate) fn read_session(&self) -> io::Result<Option<Session>> {
        read_session_in(&self.directory)
    }

    pub(crate) fn read_session_for_startup(&self) -> io::Result<SessionStartup> {
        let _guard = lock_state(&SESSION_WRITE_LOCK);
        read_session_for_startup_in(&self.directory)
    }

    pub(crate) fn clear_session(&self) -> io::Result<()> {
        let _guard = lock_state(&SESSION_WRITE_LOCK);
        clear_session_in(&self.directory)
    }

    pub(crate) fn read_recent_workspaces(&self) -> io::Result<Vec<PathBuf>> {
        let _guard = lock_state(&RECENT_WORKSPACES_WRITE_LOCK);
        read_recent_workspaces_in(&self.directory)
    }

    pub(crate) fn remember_recent_workspace(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let _guard = lock_state(&RECENT_WORKSPACES_WRITE_LOCK);
        remember_recent_workspace_in(&self.directory, path)
    }

    pub(crate) fn write_preferences(&self, preferences: &Preferences) -> io::Result<()> {
        let _guard = lock_state(&PREFERENCES_WRITE_LOCK);
        write_preferences_in(&self.directory, preferences)
    }

    pub(crate) fn read_preferences(&self) -> io::Result<Option<Preferences>> {
        let _guard = lock_state(&PREFERENCES_WRITE_LOCK);
        read_preferences_in(&self.directory)
    }

    pub(crate) fn write_recovery(&self, recovery: &Recovery) -> io::Result<()> {
        let _guard = lock_state(&RECOVERY_WRITE_LOCK);
        write_recovery_in(&self.directory, recovery)
    }

    pub(crate) fn write_recovery_best_effort(
        &self,
        recovery: &Recovery,
        budget: Duration,
    ) -> io::Result<()> {
        let _guard = state_write_lock_best_effort(&RECOVERY_WRITE_LOCK, budget)?;
        write_recovery_in(&self.directory, recovery)
    }

    pub(crate) fn read_recovery_for_startup(&self) -> io::Result<RecoveryStartup> {
        let _guard = lock_state(&RECOVERY_WRITE_LOCK);
        read_recovery_for_startup_in(&self.directory)
    }

    pub(crate) fn clear_recovery(&self) -> io::Result<()> {
        let _guard = lock_state(&RECOVERY_WRITE_LOCK);
        clear_recovery_in(&self.directory)
    }

    pub(crate) fn clear_recovery_best_effort(&self, budget: Duration) -> io::Result<()> {
        let _guard = state_write_lock_best_effort(&RECOVERY_WRITE_LOCK, budget)?;
        clear_recovery_in(&self.directory)
    }

    pub(crate) fn write_session_best_effort(
        &self,
        session: &Session,
        budget: Duration,
    ) -> io::Result<()> {
        let _guard = state_write_lock_best_effort(&SESSION_WRITE_LOCK, budget)?;
        write_session_in(&self.directory, session)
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
///
/// State already stored for a path is retained, so this helper is safe for
/// callers that only need to refresh the path list.
#[cfg_attr(not(test), allow(dead_code))]
pub fn update_session_files(session: &mut Session, paths: &[PathBuf], active: Option<&Path>) {
    let mut previous: Vec<SessionTab> = std::mem::take(&mut session.tabs);
    let mut tabs: Vec<SessionTab> = Vec::with_capacity(paths.len().min(MAX_SESSION_OPEN_FILES));
    for path in paths {
        if tabs.len() == MAX_SESSION_OPEN_FILES
            || tabs.iter().any(|tab: &SessionTab| &tab.path == path)
        {
            continue;
        }
        let tab = previous
            .iter()
            .position(|tab| &tab.path == path)
            .map(|index| previous.remove(index))
            .unwrap_or_else(|| SessionTab::path_only(path.clone()));
        tabs.push(tab);
    }
    session.active_tab = active.and_then(|active| tabs.iter().position(|tab| tab.path == active));
    session.tabs = tabs;
    // `remember_recent` inserts at the front, so walk in reverse to keep the
    // stored tab order as the MRU order.
    for path in paths.iter().rev() {
        remember_recent(session, path, MAX_SESSION_RECENT);
    }
}

/// Paths to reopen on the next launch, in tab order, limited to supported
/// documents that still exist.
#[cfg_attr(not(test), allow(dead_code))]
pub fn session_restore_files(session: &Session, exists: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    session
        .tabs
        .iter()
        .map(|tab| &tab.path)
        .filter(|path| is_supported_document(path) && exists(path))
        .cloned()
        .collect()
}

/// The tabs that are eligible to reopen, preserving their full view state.
pub fn session_restore_tabs(session: &Session, exists: impl Fn(&Path) -> bool) -> Vec<SessionTab> {
    session
        .tabs
        .iter()
        .filter(|tab| is_supported_document(&tab.path) && exists(&tab.path))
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
    for tab in &mut session.tabs {
        if let Some(rebased) = reroot_path(&tab.path, old_root, new_root) {
            tab.path = rebased;
        }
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

/// One pending migration of a Markdown note's managed sibling asset directory.
struct AssetMove {
    source: PathBuf,
    destination: PathBuf,
    source_parent: PathBuf,
    destination_parent: PathBuf,
    old_name: String,
    new_name: String,
}

impl AssetMove {
    /// Links must only change when the sanitized stem, and therefore the
    /// asset directory name, changes. A pure directory move keeps them valid.
    fn rewrites_links(&self) -> bool {
        self.old_name != self.new_name
    }
}

/// Moves or renames an entry and, for a Markdown note, migrates its managed
/// sibling `<stem>.assets` directory as well.
///
/// The assets are moved first, then the note, and links in the moved note that
/// point into the old asset directory are rewritten. Other Markdown notes in
/// the same folder that explicitly reference that directory are rewritten too;
/// references from other folders are not scanned. Existing asset directories at
/// the destination are never merged or replaced. Completed steps are reverted
/// on a best-effort basis when a later step fails, so no file is lost and the
/// note never ends up separated from its images. A content rewrite that reached
/// its rename but failed its directory sync is kept and reported as completed
/// but not durably confirmed, because reverting it would break the links.
///
/// Content rewrites use compare-and-swap against the bytes read while planning.
/// A file that changed in the meantime keeps its external content and is
/// reported through [`MoveNotice::rewrite_conflict`] or
/// [`MoveNotice::conflicted_siblings`]; the move itself still succeeds, so
/// callers must rebase open paths and surface the warning.
///
/// `Err` means the entry never moved (or was moved back). When a later failure
/// cannot be reverted, the move is reported as `Ok` with
/// [`MoveNotice::recovery_warning`] so callers rebase before showing the
/// message.
///
/// Callers with open editor tabs must reload the moved note from disk because
/// its link text may have changed. Other Markdown notes listed in
/// [`MoveNotice::rewritten_siblings`] were also rewritten and their open tabs
/// must be reloaded or marked externally changed; conflicted siblings must be
/// flagged as well.
pub fn rename_entry_with_assets(root: &Path, from: &Path, to: &Path) -> io::Result<MoveNotice> {
    rename_entry_mode(root, from, to)
}

fn rename_entry_mode(root: &Path, from: &Path, to: &Path) -> io::Result<MoveNotice> {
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
            rewrite_conflict: None,
            conflicted_siblings: Vec::new(),
            rewritten_siblings: Vec::new(),
            durability_warning: None,
            recovery_warning: None,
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
    let asset_move = plan_asset_move(&source, &destination, source_metadata.is_file())?;
    let mut original_text = None;
    // Raw bytes read while planning. They are re-checked immediately before
    // the final rename, which detects and keeps an external or concurrent
    // write in that window. The check and the rename are separate syscalls, so
    // a write that lands between them can still be replaced.
    let mut original_bytes = None;
    let mut rewritten = None;
    let mut sibling_rewrites = Vec::new();
    if let Some(plan) = &asset_move {
        if plan.rewrites_links() {
            let bytes = fs::read(&source)?;
            let text = String::from_utf8(bytes.clone()).map_err(|_| {
                invalid(tr!(
                    "笔记不是有效的 UTF-8，无法安全更新图片链接",
                    "The note is not valid UTF-8; its image links cannot be updated safely"
                ))
            })?;
            // The app decodes the file (dropping a BOM) before computing its
            // expected migration. Rewrite the BOM-free body and re-attach the
            // BOM so both sides agree even when line 1 is a fence or a
            // reference definition.
            let updated = rewrite_preserving_bom(&text, |body| {
                crate::assets::rewrite_asset_links(body, &plan.old_name, &plan.new_name)
            });
            if updated != text {
                original_text = Some(text);
                original_bytes = Some(bytes);
                rewritten = Some(updated);
            }
        }
        // Other notes in the same folder may explicitly reference the asset
        // folder that is about to move. They stay in the source folder, so
        // their replacement is the path from there to the assets' new
        // location. References from other folders are not scanned.
        if let Some(prefix) = relative_asset_prefix(
            from.parent().unwrap_or(Path::new("")),
            &to.parent()
                .unwrap_or(Path::new(""))
                .join(plan.new_name.as_str()),
        ) {
            sibling_rewrites = plan_sibling_rewrites(&source, &plan.old_name, &prefix)?;
        }
    }

    if let Some(plan) = &asset_move
        && let Err(error) = move_no_clobber(&plan.source, &plan.destination)
            .and_then(|()| sync_move_directories(&plan.source_parent, &plan.destination_parent))
    {
        return Err(if rollback_asset_move(plan).is_ok() {
            error
        } else {
            partial_asset_rollback_error(error)
        });
    }
    if let Err(error) = move_no_clobber(&source, &destination) {
        let assets_reverted = match &asset_move {
            Some(plan) => rollback_asset_move(plan).is_ok(),
            None => true,
        };
        return Err(if assets_reverted {
            error
        } else {
            partial_asset_rollback_error(error)
        });
    }
    if let Err(error) = sync_move_directories(&source_parent, &destination_parent) {
        if move_back_entry_no_clobber(&destination, &source).is_ok() {
            let assets_reverted = match &asset_move {
                Some(plan) => rollback_asset_move(plan).is_ok(),
                None => true,
            };
            return Err(if assets_reverted {
                error
            } else {
                partial_asset_rollback_error(error)
            });
        }
        // The entry could not be moved back, so it is already at its new
        // location. Report the completed move instead of an `Err`: callers
        // must rebase open paths and surface the warning.
        return Ok(MoveNotice {
            root,
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            is_dir: source_metadata.is_dir(),
            rewrite_conflict: None,
            conflicted_siblings: Vec::new(),
            rewritten_siblings: Vec::new(),
            durability_warning: None,
            recovery_warning: Some(move_recovery_warning(&destination, &error, false)),
        });
    }

    // Content replacements happen after every move succeeds. A replacement
    // that never reached the rename keeps the original text, so the move can
    // still be undone; one whose rename succeeded but whose directory sync
    // failed is kept, because undoing it would produce the broken-link state
    // this ordering exists to prevent.
    let mut committed_rewrites: Vec<CommittedRewrite> = Vec::new();
    let mut durability_error = None;
    let mut rewrite_conflict = None;
    let mut conflicted_siblings = Vec::new();
    let mut rewritten_siblings = Vec::new();
    if let Some(text) = rewritten {
        let original = original_text.expect("a rewrite always captures the original");
        let expected = original_bytes.expect("a rewrite always captures the original bytes");
        match replace_file_contents(&destination, &text, &expected) {
            Ok(()) => {
                committed_rewrites.push(CommittedRewrite {
                    path: destination.clone(),
                    original,
                    written: text,
                });
            }
            Err(ContentReplaceError::Committed(error)) => {
                committed_rewrites.push(CommittedRewrite {
                    path: destination.clone(),
                    original,
                    written: text,
                });
                durability_error = Some(error);
            }
            Err(ContentReplaceError::Conflict) => {
                // The note changed on disk while it was being moved. Keep the
                // external content and the moved location, but leave the old
                // links in place; the caller rebases open tabs and warns.
                rewrite_conflict = Some(RewriteConflict {
                    path: destination.clone(),
                });
            }
            Err(ContentReplaceError::NotCommitted(error)) => {
                return match rollback_failed_rewrite(&source, &destination, asset_move.as_ref()) {
                    RollbackResult::Reverted => Err(error),
                    RollbackResult::RevertedWithAssetWarning => {
                        Err(partial_asset_rollback_error(error))
                    }
                    RollbackResult::NotReverted => Ok(MoveNotice {
                        root,
                        from: from.to_path_buf(),
                        to: to.to_path_buf(),
                        is_dir: source_metadata.is_dir(),
                        rewrite_conflict: None,
                        conflicted_siblings: Vec::new(),
                        rewritten_siblings: Vec::new(),
                        durability_warning: None,
                        recovery_warning: Some(move_recovery_warning(&destination, &error, false)),
                    }),
                };
            }
        }
    }
    for rewrite in &sibling_rewrites {
        match replace_file_contents(&rewrite.path, &rewrite.rewritten, &rewrite.expected) {
            Ok(()) => {
                committed_rewrites.push(CommittedRewrite {
                    path: rewrite.path.clone(),
                    original: rewrite.original.clone(),
                    written: rewrite.rewritten.clone(),
                });
                rewritten_siblings.push(rewrite.path.clone());
            }
            Err(ContentReplaceError::Committed(error)) => {
                committed_rewrites.push(CommittedRewrite {
                    path: rewrite.path.clone(),
                    original: rewrite.original.clone(),
                    written: rewrite.rewritten.clone(),
                });
                rewritten_siblings.push(rewrite.path.clone());
                durability_error.get_or_insert(error);
            }
            Err(ContentReplaceError::Conflict) => {
                // The sibling changed after it was planned. Never overwrite the
                // external content; report it so its open tab can be flagged.
                conflicted_siblings.push(rewrite.path.clone());
            }
            Err(ContentReplaceError::NotCommitted(error)) => {
                if restore_rewrites(&committed_rewrites) {
                    return match rollback_failed_rewrite(&source, &destination, asset_move.as_ref())
                    {
                        RollbackResult::Reverted => Err(error),
                        RollbackResult::RevertedWithAssetWarning => {
                            Err(partial_asset_rollback_error(error))
                        }
                        RollbackResult::NotReverted => Ok(MoveNotice {
                            root,
                            from: from.to_path_buf(),
                            to: to.to_path_buf(),
                            is_dir: source_metadata.is_dir(),
                            rewrite_conflict,
                            conflicted_siblings,
                            rewritten_siblings,
                            durability_warning: durability_error
                                .map(|error| committed_content_error(error).to_string()),
                            recovery_warning: Some(move_recovery_warning(
                                &destination,
                                &error,
                                false,
                            )),
                        }),
                    };
                }
                // Restoring the already rewritten notes failed, so the move
                // stands. Some links may point at the new asset folder while
                // others were reverted; report it instead of returning an
                // `Err` that would leave open tabs on the old paths.
                return Ok(MoveNotice {
                    root,
                    from: from.to_path_buf(),
                    to: to.to_path_buf(),
                    is_dir: source_metadata.is_dir(),
                    rewrite_conflict,
                    conflicted_siblings,
                    rewritten_siblings,
                    durability_warning: durability_error
                        .map(|error| committed_content_error(error).to_string()),
                    recovery_warning: Some(move_recovery_warning(&destination, &error, true)),
                });
            }
        }
    }
    Ok(MoveNotice {
        root,
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        is_dir: source_metadata.is_dir(),
        rewrite_conflict,
        conflicted_siblings,
        rewritten_siblings,
        durability_warning: durability_error
            .map(|error| committed_content_error(error).to_string()),
        recovery_warning: None,
    })
}

/// A link rewrite that reached its rename, with the text needed to restore it
/// if a later rewrite fails.
struct CommittedRewrite {
    path: PathBuf,
    original: String,
    written: String,
}

/// Decides whether a note move also has to migrate its managed asset folder.
/// Returns `None` for non-Markdown entries, missing asset folders, and moves
/// that leave the asset folder name and location unchanged.
fn plan_asset_move(
    source: &Path,
    destination: &Path,
    source_is_file: bool,
) -> io::Result<Option<AssetMove>> {
    if !source_is_file
        || crate::document::DocumentKind::from_path(source)
            != Some(crate::document::DocumentKind::Markdown)
    {
        return Ok(None);
    }
    let old_name = crate::assets::asset_directory_name(source);
    let new_name = crate::assets::asset_directory_name(destination);
    let assets_path = source
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(&old_name);
    if let Ok(metadata) = fs::symlink_metadata(&assets_path)
        && !metadata.file_type().is_symlink()
        && !metadata.is_dir()
    {
        // A regular file with the asset folder name is not managed state; keep
        // the previous note-only move behavior.
        return Ok(None);
    }
    let Some(assets) = crate::assets::managed_assets_directory(source)? else {
        return Ok(None);
    };
    let destination_parent = destination
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if destination.starts_with(&assets) {
        return Err(invalid(tr!(
            "不能把笔记移动到自身的图片文件夹中",
            "A note cannot be moved into its own image folder"
        )));
    }
    let new_assets = destination_parent.join(&new_name);
    if old_name == new_name && assets.parent() == Some(destination_parent.as_path()) {
        return Ok(None);
    }
    match fs::symlink_metadata(&new_assets) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(invalid(tr!(
                    "目标图片文件夹位置已被其他文件占用",
                    "The destination image folder location is used by another file"
                )));
            }
            if new_assets.canonicalize()? == assets {
                // A case-only rename on a case-insensitive volume: the existing
                // directory already serves the new name.
                return Ok(None);
            }
            return Err(already_exists(tr!(
                "目标位置已有同名图片文件夹，已取消移动",
                "An image folder with that name already exists at the destination; the move was cancelled"
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if has_ambiguous_asset_owner(source, &assets)? {
        return Err(invalid(tr!(
            "图片文件夹同时被多个笔记使用，无法安全迁移",
            "The image folder is shared by more than one note and cannot be moved safely"
        )));
    }
    Ok(Some(AssetMove {
        source_parent: assets
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        destination_parent,
        source: assets,
        destination: new_assets,
        old_name,
        new_name,
    }))
}

/// A Markdown note next to the moved note whose links point into the asset
/// folder being renamed.
struct SiblingRewrite {
    path: PathBuf,
    original: String,
    /// Raw bytes read while planning, re-checked before the final rename.
    expected: Vec<u8>,
    rewritten: String,
}

/// Plans link rewrites for other Markdown notes in the same folder that
/// explicitly reference the moving asset directory. `relocated_prefix` is the
/// path from that folder to the assets' new location. Symlinks, non-Markdown
/// files, non-UTF-8 notes and files that fail with a transient error are
/// skipped because their contents cannot be rewritten safely.
fn plan_sibling_rewrites(
    source: &Path,
    old_name: &str,
    relocated_prefix: &Path,
) -> io::Result<Vec<SiblingRewrite>> {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let mut rewrites = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if is_transient(&error) => continue,
            Err(error) => return Err(error),
        };
        let path = entry.path();
        if path == source {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if is_transient(&error) => continue,
            Err(error) => return Err(error),
        };
        if file_type.is_symlink()
            || !file_type.is_file()
            || crate::document::DocumentKind::from_path(&path)
                != Some(crate::document::DocumentKind::Markdown)
            || !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_safe_name)
        {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if is_transient(&error) => continue,
            Err(error) => return Err(error),
        };
        let Ok(original) = String::from_utf8(bytes.clone()) else {
            continue;
        };
        let rewritten = rewrite_preserving_bom(&original, |body| {
            crate::assets::rewrite_asset_links_to_prefix(body, old_name, relocated_prefix)
        });
        if rewritten != original {
            rewrites.push(SiblingRewrite {
                path,
                original,
                expected: bytes,
                rewritten,
            });
        }
    }
    rewrites.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(rewrites)
}

/// Applies a link rewrite to the BOM-free body and re-attaches a leading BOM.
///
/// The app's expected text comes from a decoded (`Format::decode`, BOM-free)
/// document, so rewriting the raw text including U+FEFF would make line-1
/// fences and reference definitions disagree between disk and memory.
fn rewrite_preserving_bom(text: &str, rewrite: impl FnOnce(&str) -> String) -> String {
    match text.strip_prefix('\u{feff}') {
        Some(body) => {
            let mut output = String::from("\u{feff}");
            output.push_str(&rewrite(body));
            output
        }
        None => rewrite(text),
    }
}

/// Lexically computes the path from `from` to `to`, both workspace-relative,
/// as Markdown links need it. Returns `None` for non-relative components.
fn relative_asset_prefix(from: &Path, to: &Path) -> Option<PathBuf> {
    fn normal_components(path: &Path) -> Option<Vec<&OsStr>> {
        path.components()
            .map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect()
    }
    let from = normal_components(from)?;
    let to = normal_components(to)?;
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut prefix = PathBuf::new();
    for _ in common..from.len() {
        prefix.push("..");
    }
    for component in &to[common..] {
        prefix.push(*component);
    }
    (!prefix.as_os_str().is_empty()).then_some(prefix)
}

fn sync_move_directories(source_parent: &Path, destination_parent: &Path) -> io::Result<()> {
    sync_directory(source_parent)?;
    if destination_parent != source_parent {
        sync_directory(destination_parent)?;
    }
    Ok(())
}

/// Reverse of an asset migration. The no-clobber rule protects any file another
/// program may have created at the original location meanwhile. The caller
/// reports a failed rollback instead of silently discarding it.
fn rollback_asset_move(plan: &AssetMove) -> io::Result<()> {
    move_no_clobber(&plan.destination, &plan.source)
}

/// How far a failed content rewrite could be rolled back.
enum RollbackResult {
    /// The entry and its assets are back at their original paths.
    Reverted,
    /// The entry is back, but its managed asset folder could not be restored.
    RevertedWithAssetWarning,
    /// The entry stays at its destination, so the move must be reported as
    /// completed through [`MoveNotice::recovery_warning`].
    NotReverted,
}

/// Reverts a move after a content rewrite failed before its rename. The entry
/// is moved back first; assets are reverted only when that succeeds, because
/// moving the assets back while the note stays at the destination would leave
/// its links pointing at a missing folder.
fn rollback_failed_rewrite(
    source: &Path,
    destination: &Path,
    asset_move: Option<&AssetMove>,
) -> RollbackResult {
    if move_back_entry_no_clobber(destination, source).is_err() {
        return RollbackResult::NotReverted;
    }
    match asset_move {
        Some(plan) if rollback_asset_move(plan).is_err() => {
            RollbackResult::RevertedWithAssetWarning
        }
        _ => RollbackResult::Reverted,
    }
}

/// Entry rollback used on the failure paths. A test hook can fail it to
/// exercise the "moved but not reverted" reporting.
fn move_back_entry_no_clobber(destination: &Path, source: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_MOVE_BACK.with(|flag| flag.replace(false)) {
        return Err(io::Error::other("injected move-back failure"));
    }
    move_no_clobber(destination, source)
}

/// Outcome of replacing a note's contents.
enum ContentReplaceError {
    /// The target's bytes no longer match the bytes read while planning, so
    /// the write was abandoned. The external content is left untouched.
    Conflict,
    /// The new contents never replaced the file, so the original text is still
    /// on disk and a rollback may safely move the note back.
    NotCommitted(io::Error),
    /// The new contents are in place but syncing the parent directory failed,
    /// so their durability is unconfirmed. The caller must not roll the move
    /// back: that would leave the note at its old path with links pointing at
    /// the new asset folder while the assets were moved back.
    Committed(io::Error),
}

/// Replaces a note's contents without truncating it in place, so a failed
/// write cannot leave the only copy half-written.
///
/// `expected` is the raw byte snapshot read while planning. Immediately before
/// the final rename the target is read again and compared; a mismatch returns
/// [`ContentReplaceError::Conflict`] without touching the file. Failures after
/// the final rename report [`ContentReplaceError::Committed`].
fn replace_file_contents(
    path: &Path,
    contents: &str,
    expected: &[u8],
) -> Result<(), ContentReplaceError> {
    // Refuse symlinks and other non-regular targets before staging or reading
    // permissions through them, matching `document::check_replace_target`.
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(ContentReplaceError::NotCommitted(invalid(tr!(
                "不会改写链接或非普通文件",
                "Links and non-regular files are not rewritten"
            ))));
        }
        Err(error) => return Err(ContentReplaceError::NotCommitted(error)),
    }
    #[cfg(test)]
    if take_content_replace_failure(path) {
        return Err(ContentReplaceError::NotCommitted(io::Error::other(
            "injected content replacement failure",
        )));
    }
    // Stage a private temporary beside the target, copying its permissions so
    // the replacement keeps the mode the user chose. The compare-and-swap read
    // below still runs before the rename.
    let options = AtomicWriteOptions {
        file_mode: FileMode::PreserveExisting,
        temp_prefix: Some(".inkling-rewrite-"),
        ..AtomicWriteOptions::default()
    };
    let mut staged = match StagedWrite::create(path, &options) {
        Ok(staged) => staged,
        Err(error) => return Err(ContentReplaceError::NotCommitted(error)),
    };
    if let Err(error) = staged
        .write_all(contents.as_bytes())
        .and_then(|()| staged.sync())
    {
        return Err(ContentReplaceError::NotCommitted(error));
    }
    // Compare-and-swap: do not replace bytes that changed since planning. The
    // read below and the rename are separate syscalls, so a write landing
    // between them can still be replaced; no portable compare-and-rename API
    // exists.
    #[cfg(test)]
    maybe_inject_external_write(path);
    match fs::read(path) {
        Ok(current) if current == expected => {}
        Ok(_) => return Err(ContentReplaceError::Conflict),
        Err(error) => return Err(ContentReplaceError::NotCommitted(error)),
    }
    if let Err(error) = staged.commit() {
        return Err(ContentReplaceError::NotCommitted(error));
    }
    match durability::finish_parent_sync(path, options.parent_sync, sync_replaced_directory) {
        Ok(WriteOutcome::Durable) => Ok(()),
        Ok(WriteOutcome::CommittedButUncertain(error)) | Err(error) => {
            Err(ContentReplaceError::Committed(error))
        }
    }
}

/// Directory sync used after committing a content replacement. Tests inject a
/// failure here to exercise the "committed but not durable" rollback rule.
fn sync_replaced_directory(parent: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_CONTENT_DIRECTORY_SYNC.with(|flag| flag.replace(false)) {
        return Err(io::Error::other("injected content directory sync failure"));
    }
    sync_directory(parent)
}

#[cfg(test)]
thread_local! {
    static FAIL_CONTENT_DIRECTORY_SYNC: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Writes this content to the matching path immediately before the
    /// compare-and-swap read, simulating an external editor during the move
    /// window.
    static EXTERNAL_WRITE_BEFORE_REPLACE: std::cell::Cell<Option<(PathBuf, Vec<u8>)>> =
        const { std::cell::Cell::new(None) };
    /// Makes the next entry rollback fail, leaving the entry at its
    /// destination.
    static FAIL_MOVE_BACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Fails the next content replacement for this exact path before it
    /// commits, as a transient write error would.
    static FAIL_CONTENT_REPLACE_NOT_COMMITTED: std::cell::Cell<Option<PathBuf>> =
        const { std::cell::Cell::new(None) };
    /// Makes the next `restore_rewrites` report a failed restore.
    static FAIL_RESTORE_REWRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Injects one directory-sync failure into the next content replacement.
#[cfg(test)]
pub(crate) fn fail_next_content_directory_sync() {
    FAIL_CONTENT_DIRECTORY_SYNC.with(|flag| flag.set(true));
}

/// Rewrites `path` with `bytes` just before the next compare-and-swap read for
/// that path, simulating a concurrent external write.
#[cfg(test)]
pub(crate) fn rewrite_file_before_replace(path: &Path, bytes: Vec<u8>) {
    EXTERNAL_WRITE_BEFORE_REPLACE.with(|slot| slot.set(Some((path.to_path_buf(), bytes))));
}

/// Makes the next entry rollback fail, so the entry stays at its destination.
#[cfg(test)]
pub(crate) fn fail_next_move_back() {
    FAIL_MOVE_BACK.with(|flag| flag.set(true));
}

/// Makes the next content replacement for `path` fail before its rename.
#[cfg(test)]
pub(crate) fn fail_content_replace_not_committed_for(path: &Path) {
    FAIL_CONTENT_REPLACE_NOT_COMMITTED.with(|slot| slot.set(Some(path.to_path_buf())));
}

/// Makes the next rewrite restore report failure without touching the disk.
#[cfg(test)]
pub(crate) fn fail_next_restore_rewrites() {
    FAIL_RESTORE_REWRITES.with(|flag| flag.set(true));
}

/// Returns whether the pending content-replacement failure targets `path`.
#[cfg(test)]
fn take_content_replace_failure(path: &Path) -> bool {
    FAIL_CONTENT_REPLACE_NOT_COMMITTED.with(|slot| match slot.take() {
        Some(target) if target == path => true,
        other => {
            slot.set(other);
            false
        }
    })
}

#[cfg(test)]
fn maybe_inject_external_write(path: &Path) {
    EXTERNAL_WRITE_BEFORE_REPLACE.with(|slot| {
        if let Some((target, bytes)) = slot.take() {
            if target == path {
                let _ = fs::write(path, bytes);
            } else {
                slot.set(Some((target, bytes)));
            }
        }
    });
}

/// Reports a move whose contents were committed but whose directory sync
/// failed. The move is intentionally not rolled back.
fn committed_content_error(error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        trf!(
            "已移动，但无法确认更改已持久保存（{error}）；请检查文件后重试",
            "The move completed, but the change could not be confirmed as persisted ({error}); check the file before retrying",
            error = error
        ),
    )
}

/// Best-effort restore of notes that were already rewritten. Returns `false`
/// when any restore did not reach the rename, so the caller must not roll the
/// asset move back (a restored note may still point at the moved folder).
fn restore_rewrites(rewrites: &[CommittedRewrite]) -> bool {
    #[cfg(test)]
    if FAIL_RESTORE_REWRITES.with(|flag| flag.replace(false)) {
        return false;
    }
    let mut all_restored = true;
    for rewrite in rewrites {
        // Restoring is itself a compare-and-swap: only put the original text
        // back when the file still holds the rewritten text we wrote.
        match replace_file_contents(&rewrite.path, &rewrite.original, rewrite.written.as_bytes()) {
            Ok(()) | Err(ContentReplaceError::Committed(_)) => {}
            Err(ContentReplaceError::Conflict) | Err(ContentReplaceError::NotCommitted(_)) => {
                all_restored = false
            }
        }
    }
    all_restored
}

/// Warning attached to a [`MoveNotice`] when the entry could not be moved back
/// or the rewritten notes could not be restored. The entry stays at its new
/// location, so callers must rebase open paths.
fn move_recovery_warning(moved: &Path, error: &io::Error, restoring_links: bool) -> String {
    if restoring_links {
        trf!(
            "“{path}”已移动到新位置，但部分笔记的链接恢复失败（{error}）；请检查相关笔记的图片链接。",
            "“{path}” moved to its new location, but restoring some notes' links failed ({error}); check the image links in the affected notes.",
            path = moved.display(),
            error = error
        )
    } else {
        trf!(
            "“{path}”已移动到新位置，但无法移回原位置（{error}）；请检查该文件及其图片链接。",
            "“{path}” moved to its new location but could not be moved back ({error}); check the file and its image links.",
            path = moved.display(),
            error = error
        )
    }
}

/// Error used when the entry itself was moved back but its managed asset
/// folder could not be: the entry is not at the destination, so app callers
/// must not rebase its tabs.
fn partial_asset_rollback_error(error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        trf!(
            "已取消移动，但图片文件夹未能恢复（{error}）；请检查该笔记的图片链接",
            "The move was cancelled, but the image folder could not be restored ({error}); check the note's image links",
            error = error
        ),
    )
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

/// Shutdown variant with a bounded wait for the process-wide state write lock.
pub(crate) fn write_recovery_best_effort(recovery: &Recovery, budget: Duration) -> io::Result<()> {
    StateStore::discover()?.write_recovery_best_effort(recovery, budget)
}

pub(crate) fn clear_recovery_best_effort(budget: Duration) -> io::Result<()> {
    StateStore::discover()?.clear_recovery_best_effort(budget)
}

pub(crate) fn write_session_best_effort(session: &Session, budget: Duration) -> io::Result<()> {
    StateStore::discover()?.write_session_best_effort(session, budget)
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
    match crate::platform::fs::rename_exclusive(source, destination) {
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

/// Reads and sorts one directory. The boolean is true when a transient error
/// hid at least one child, so the caller must treat the result as incomplete.
fn read_sorted_children(directory: &Path) -> io::Result<(Vec<fs::DirEntry>, bool)> {
    let mut children = Vec::new();
    let mut incomplete = false;
    for child in fs::read_dir(directory)? {
        match child {
            Ok(child) => children.push(child),
            Err(error) if is_transient(&error) => incomplete = true,
            Err(error) => return Err(error),
        }
    }
    children.sort_by_key(|a| a.file_name());
    Ok((children, incomplete))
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

/// Why a file was not searched at all. Budget-prefix reads are reported
/// through [`FileSearchTruncation::budget`] instead, because part of that file
/// was searched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SearchFileSkip {
    #[default]
    None,
    Oversized,
    Unreadable,
}

/// Why a file's match set may be incomplete. Budget-prefix reads are reported
/// through `budget`, because part of that file was searched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FileSearchTruncation {
    /// The byte budget only allowed a prefix of this file.
    budget: bool,
    /// A line contained more occurrences than the per-line range cap.
    result_limit: bool,
    /// A transient read error stopped the file partway through.
    io: bool,
}

struct SearchFileBudget {
    limit: usize,
    budget_bytes: u64,
    deadline: Instant,
}

struct SearchFileState<'a> {
    truncation: &'a mut FileSearchTruncation,
    cancelled: &'a mut bool,
    timed_out: &'a mut bool,
    skip: &'a mut SearchFileSkip,
}

fn search_file(
    path: &Path,
    query: &str,
    options: &SearchOptions,
    budget: SearchFileBudget,
    cancel: &SearchCancel,
    matches: &mut Vec<Match>,
    state: &mut SearchFileState<'_>,
) -> io::Result<u64> {
    if budget.budget_bytes == 0 || Instant::now() >= budget.deadline || cancel.is_cancelled() {
        return Ok(0);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_transient(&error) => {
            *state.skip = SearchFileSkip::Unreadable;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        *state.skip = SearchFileSkip::Unreadable;
        return Ok(0);
    }
    if metadata.len() > MAX_SEARCH_FILE_BYTES {
        *state.skip = SearchFileSkip::Oversized;
        return Ok(0);
    }
    // Reading only a prefix is a partial search of this file. Flag it even
    // when this is the last entry: the outer loop no longer sees a "next
    // entry" from which to infer a budget stoppage.
    let max_bytes = metadata.len().min(budget.budget_bytes);
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if is_transient(&error) => {
            *state.skip = SearchFileSkip::Unreadable;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() != metadata.len() {
        *state.skip = SearchFileSkip::Unreadable;
        return Ok(0);
    }
    if !fs::symlink_metadata(path).is_ok_and(|current| {
        !current.file_type().is_symlink() && current.is_file() && current.len() == metadata.len()
    }) {
        *state.skip = SearchFileSkip::Unreadable;
        return Ok(0);
    }
    // Reading only a prefix is a partial search of this file. Flag it even
    // when this is the last entry: the outer loop no longer sees a "next
    // entry" from which to infer a budget stoppage.
    if metadata.len() > budget.budget_bytes {
        state.truncation.budget = true;
    }
    let mut reader = BufReader::new(file.take(max_bytes));
    let mut consumed = 0u64;
    let mut line_number = 0usize;
    let mut bytes = Vec::new();
    let matches_before_file = matches.len();
    let find_options = options.find_options();

    loop {
        if line_number.is_multiple_of(64)
            && (Instant::now() >= budget.deadline || cancel.is_cancelled())
        {
            break;
        }
        bytes.clear();
        let read = match reader.read_until(b'\n', &mut bytes) {
            Ok(read) => read,
            Err(error) if is_transient(&error) => {
                // Only a prefix was read, so the file's match set is partial.
                state.truncation.io = true;
                return Ok(consumed);
            }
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
        if line_number == 1
            && let Some(rest) = bytes.strip_prefix(b"\xef\xbb\xbf")
        {
            bytes = rest.to_vec();
        }
        let line = match std::str::from_utf8(&bytes) {
            Ok(line) => line,
            // The editor only opens UTF-8 documents, so do not return matches
            // from a binary or differently encoded file.
            Err(_) => {
                matches.truncate(matches_before_file);
                *state.skip = SearchFileSkip::Unreadable;
                return Ok(consumed);
            }
        };
        let matched = find_literal_ranges_cancellable(
            line,
            query,
            find_options,
            MAX_SEARCH_LINE_RANGES,
            cancel,
            budget.deadline,
        );
        if matched.cancelled {
            *state.cancelled = true;
            return Ok(consumed);
        }
        if matched.timed_out {
            *state.timed_out = true;
        }
        if matched.truncated {
            state.truncation.result_limit = true;
        }
        if !matched.ranges.is_empty() {
            if matches.len() >= budget.limit {
                // The caller already has `limit` lines. This extra match proves
                // the result set is incomplete; do not store it past the cap.
                state.truncation.result_limit = true;
                break;
            }
            let (preview, preview_ranges) = preview_text_with_ranges(line, &matched.ranges);
            matches.push(Match {
                path: path.to_path_buf(),
                line: line_number,
                preview,
                occurrences: matched.ranges.len(),
                ranges: matched.ranges,
                preview_ranges,
            });
            // Keep scanning this file after reaching the limit: finding one
            // more match is what distinguishes a real result ceiling from a
            // workspace that ends exactly at the limit.
        }
    }
    Ok(consumed)
}

/// One character kept in a preview. `original_*` indexes the raw line and
/// `preview_*` indexes the normalized preview string.
#[derive(Clone, Copy)]
struct PreviewCharacter {
    original_start: usize,
    original_end: usize,
    preview_start: usize,
    preview_end: usize,
}

/// A normalized preview plus the original-to-preview mapping needed to keep
/// search highlights visible after whitespace folding or truncation.
#[derive(Default)]
struct PreviewLayout {
    text: String,
    characters: Vec<PreviewCharacter>,
}

fn preview_layout(line: &str) -> PreviewLayout {
    let mut layout = PreviewLayout::default();
    let mut pending: Option<(usize, usize)> = None;
    let mut characters = 0usize;
    let mut truncated = false;

    for (offset, character) in line.char_indices() {
        let end = offset + character.len_utf8();
        if character.is_whitespace() || character.is_control() {
            if !layout.text.is_empty() {
                pending = Some(match pending {
                    Some((start, _)) => (start, end),
                    None => (offset, end),
                });
            }
            continue;
        }
        let needed = usize::from(pending.is_some()) + 1;
        if characters + needed > MAX_PREVIEW_CHARS {
            truncated = true;
            break;
        }
        if let Some((start, run_end)) = pending.take() {
            let preview_start = layout.text.len();
            layout.text.push(' ');
            layout.characters.push(PreviewCharacter {
                original_start: start,
                original_end: run_end,
                preview_start,
                preview_end: layout.text.len(),
            });
            characters += 1;
        }
        let preview_start = layout.text.len();
        layout.text.push(character);
        layout.characters.push(PreviewCharacter {
            original_start: offset,
            original_end: end,
            preview_start,
            preview_end: layout.text.len(),
        });
        characters += 1;
    }
    if truncated {
        layout.text.push('…');
    }
    layout
}

/// Maps match byte ranges on the raw line to the ranges of the preview
/// characters they cover. A match that falls entirely inside folded whitespace
/// or beyond the truncation point produces no range; callers show an occurrence
/// hint instead.
fn preview_ranges_for_matches(
    layout: &PreviewLayout,
    ranges: &[Range<usize>],
) -> Vec<Range<usize>> {
    let mut highlights: Vec<Range<usize>> = Vec::new();
    let characters = &layout.characters;
    // Match ranges are ordered and non-overlapping, so both boundaries only
    // move forward across the whole list. This keeps a line with thousands of
    // matches linear in the number of kept preview characters.
    let mut start_cursor = 0usize;
    for range in ranges {
        if range.start >= range.end {
            continue;
        }
        while start_cursor < characters.len()
            && characters[start_cursor].original_end <= range.start
        {
            start_cursor += 1;
        }
        let start = start_cursor;
        let mut end = start;
        while end < characters.len() && characters[end].original_start < range.end {
            end += 1;
        }
        if start >= end {
            continue;
        }
        let mapped = characters[start].preview_start..characters[end - 1].preview_end;
        if mapped.start >= mapped.end {
            continue;
        }
        match highlights.last_mut() {
            Some(last) if mapped.start <= last.end => {
                last.end = last.end.max(mapped.end);
            }
            _ => highlights.push(mapped),
        }
    }
    highlights
}

fn preview_text_with_ranges(line: &str, ranges: &[Range<usize>]) -> (String, Vec<Range<usize>>) {
    let layout = preview_layout(line);
    let highlights = preview_ranges_for_matches(&layout, ranges);
    (layout.text, highlights)
}

/// One file that Replace All refused to touch, with a user-facing reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceSkip {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub reason: String,
}

/// A file included in a complete Replace All plan. `fingerprint` is SHA-256 of
/// the exact disk bytes read during planning; execution refuses to write when
/// the bytes changed in the meantime.
#[derive(Clone, Debug)]
pub struct ReplacePlanFile {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub occurrences: usize,
    pub fingerprint: [u8; 32],
}

/// A two-phase Replace All plan. A plan with `cancelled` or `truncated` set is
/// incomplete and must never be executed.
#[derive(Clone, Debug)]
pub struct ReplacePlan {
    pub root: PathBuf,
    pub query: String,
    pub replacement: String,
    pub options: SearchOptions,
    pub files: Vec<ReplacePlanFile>,
    pub skipped: Vec<ReplaceSkip>,
    pub cancelled: bool,
    pub truncated: bool,
    pub timed_out: bool,
    pub files_searched: usize,
    /// Total occurrences across `files`.
    pub occurrences: usize,
}

impl ReplacePlan {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_complete(&self) -> bool {
        !self.cancelled && !self.truncated
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceFileStatus {
    Written {
        /// The replacement committed but the parent directory sync failed.
        durability_warning: Option<String>,
    },
    Skipped(String),
    Failed(String),
    /// The replacement committed, but the owning tab changed while the write
    /// was in flight. The tab was deliberately not refreshed and the user must
    /// reconcile the in-memory edit with the new disk contents.
    Conflict(String),
}

impl ReplaceFileStatus {
    pub fn is_written(&self) -> bool {
        matches!(self, Self::Written { .. })
    }
}

/// Result of one file's execution phase. `document` and `text` are present
/// after a committed write so the host can refresh an already-open clean tab
/// without reading the file again.
pub struct ReplaceFileOutcome {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub occurrences: usize,
    pub status: ReplaceFileStatus,
    pub document: Option<Document>,
    pub text: Option<String>,
}

impl ReplaceFileOutcome {
    fn skipped(file: &ReplacePlanFile, occurrences: usize, reason: impl Into<String>) -> Self {
        Self {
            path: file.path.clone(),
            relative: file.relative.clone(),
            occurrences,
            status: ReplaceFileStatus::Skipped(reason.into()),
            document: None,
            text: None,
        }
    }

    fn failed(file: &ReplacePlanFile, occurrences: usize, reason: impl Into<String>) -> Self {
        Self {
            path: file.path.clone(),
            relative: file.relative.clone(),
            occurrences,
            status: ReplaceFileStatus::Failed(reason.into()),
            document: None,
            text: None,
        }
    }
}

/// Scans the workspace and records every content match without writing
/// anything. Include/exclude globs are applied before a file is opened.
/// Cancellation, a scan/result/time limit or any truncated traversal makes the
/// plan incomplete; callers must refuse to execute it.
pub fn plan_replace(
    root: &Path,
    query: &str,
    replacement: &str,
    options: &SearchOptions,
    cancel: &SearchCancel,
) -> io::Result<ReplacePlan> {
    plan_replace_with_limits(
        root,
        query,
        replacement,
        options,
        cancel,
        MAX_SEARCH_TOTAL_BYTES,
        SEARCH_TIME_BUDGET,
    )
}

fn plan_replace_with_limits(
    root: &Path,
    query: &str,
    replacement: &str,
    options: &SearchOptions,
    cancel: &SearchCancel,
    total_bytes: u64,
    time_budget: Duration,
) -> io::Result<ReplacePlan> {
    let root = canonical_directory(root)?;
    // Only use `trim` to reject an all-whitespace query; the query itself stays
    // verbatim so replacement matches the same whitespace-sensitive text the
    // editor's find engine matches.
    if query.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("替换内容不能为空", "The replacement query is empty"),
        ));
    }
    let options = options.normalized();
    if literal_query_too_long(query, &options) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "查询内容过长，请缩短后重试",
                "The query is too long; shorten it and try again"
            ),
        ));
    }
    let filters = SearchFilters::new(&options)?;
    let (entries, scan_unreadable, scan_limited) =
        scan_entries_for_search(&root, &filters, cancel)?;
    let mut plan = ReplacePlan {
        root: root.clone(),
        query: query.to_owned(),
        replacement: replacement.to_owned(),
        options: options.clone(),
        files: Vec::new(),
        skipped: Vec::new(),
        cancelled: false,
        truncated: scan_unreadable || scan_limited,
        timed_out: false,
        files_searched: 0,
        occurrences: 0,
    };
    let deadline = Instant::now() + time_budget;
    let mut remaining_bytes = total_bytes;
    let mut seen = HashSet::new();

    for entry in entries {
        if cancel.is_cancelled() {
            plan.cancelled = true;
            break;
        }
        if plan.files_searched >= MAX_SEARCH_FILES
            || remaining_bytes == 0
            || Instant::now() >= deadline
        {
            plan.truncated = true;
            plan.timed_out = Instant::now() >= deadline;
            break;
        }
        plan.files_searched += 1;
        let metadata = match fs::symlink_metadata(&entry.path) {
            Ok(metadata) => metadata,
            Err(_) => {
                plan.skipped.push(ReplaceSkip {
                    path: entry.path,
                    relative: entry.relative,
                    reason: tr!("文件无法读取", "The file could not be read").to_owned(),
                });
                continue;
            }
        };
        let file_bytes = metadata.len();
        // Oversized files are skipped individually. They must not consume the
        // batch-wide byte budget or mark the whole plan incomplete: otherwise a
        // single 33 MiB file would reject a batch that can safely replace every
        // other file.
        if file_bytes > MAX_SEARCH_FILE_BYTES {
            plan.skipped.push(ReplaceSkip {
                path: entry.path,
                relative: entry.relative,
                reason: tr!("文件超过 32 MiB", "The file exceeds 32 MiB").to_owned(),
            });
            continue;
        }
        if file_bytes > remaining_bytes {
            plan.truncated = true;
            break;
        }
        remaining_bytes = remaining_bytes.saturating_sub(file_bytes);
        let remaining_matches = MAX_SEARCH_RESULTS
            .saturating_sub(plan.occurrences)
            .saturating_add(1)
            .min(MAX_LITERAL_RANGES);
        match plan_replace_file(
            &root,
            &entry,
            query,
            &options,
            remaining_matches,
            cancel,
            deadline,
        ) {
            Ok(PlanFileScan::File(file)) => {
                if !seen.insert(file.path.clone()) {
                    continue;
                }
                plan.occurrences = plan.occurrences.saturating_add(file.occurrences);
                if plan.occurrences > MAX_SEARCH_RESULTS {
                    plan.truncated = true;
                    break;
                }
                plan.files.push(file);
            }
            Ok(PlanFileScan::NoMatch) => {}
            Ok(PlanFileScan::Cancelled) => {
                plan.cancelled = true;
                break;
            }
            Ok(PlanFileScan::TimedOut) => {
                plan.truncated = true;
                plan.timed_out = true;
                break;
            }
            Ok(PlanFileScan::TooMany) => {
                plan.truncated = true;
                break;
            }
            Err(reason) => plan.skipped.push(ReplaceSkip {
                path: entry.path,
                relative: entry.relative,
                reason,
            }),
        }
    }
    if cancel.is_cancelled() {
        plan.cancelled = true;
    }
    Ok(plan)
}

enum PlanFileScan {
    NoMatch,
    File(ReplacePlanFile),
    Cancelled,
    TimedOut,
    /// The match cap was hit, so this file's complete replacement set is
    /// unknown. The whole plan becomes incomplete and must not execute.
    TooMany,
}

fn plan_replace_file(
    root: &Path,
    entry: &Entry,
    query: &str,
    options: &SearchOptions,
    max_ranges: usize,
    cancel: &SearchCancel,
    deadline: Instant,
) -> Result<PlanFileScan, String> {
    let metadata = fs::symlink_metadata(&entry.path).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(tr!("不是普通文件", "Not a regular file").to_owned());
    }
    if metadata.len() > MAX_SEARCH_FILE_BYTES {
        return Err(tr!("文件超过 32 MiB", "The file exceeds 32 MiB").to_owned());
    }
    let canonical = entry
        .path
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !canonical.starts_with(root) {
        return Err(tr!("文件位于工作区之外", "The file is outside the workspace").to_owned());
    }
    let (first, fingerprint) = read_fingerprint(&canonical)?;
    let (document, text) = Document::open(&canonical).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidData {
            trf!(
                "无法作为文本打开：{error}",
                "Could not open as text: {error}",
                error = error
            )
        } else {
            error.to_string()
        }
    })?;
    let (second, second_fingerprint) = read_fingerprint(&canonical)?;
    if first != second || fingerprint != second_fingerprint {
        return Err(tr!(
            "文件正在被其他程序修改",
            "The file is being modified by another application"
        )
        .to_owned());
    }
    if !document.can_save_in_place() {
        return Err(tr!(
            "文件混用了 LF 和 CRLF 换行符",
            "The file mixes LF and CRLF line endings"
        )
        .to_owned());
    }
    if !document.matches_disk_text(&text) {
        return Err(tr!(
            "文件编码无法原样保存",
            "The file encoding cannot be saved in place"
        )
        .to_owned());
    }
    let options_find = options.find_options();
    let matched =
        find_literal_ranges_cancellable(&text, query, options_find, max_ranges, cancel, deadline);
    if matched.cancelled {
        return Ok(PlanFileScan::Cancelled);
    }
    if matched.timed_out {
        return Ok(PlanFileScan::TimedOut);
    }
    if matched.truncated {
        return Ok(PlanFileScan::TooMany);
    }
    if matched.ranges.is_empty() {
        return Ok(PlanFileScan::NoMatch);
    }
    if fs::metadata(&canonical)
        .map_err(|error| error.to_string())?
        .permissions()
        .readonly()
    {
        return Err(tr!("文件为只读", "The file is read-only").to_owned());
    }
    Ok(PlanFileScan::File(ReplacePlanFile {
        path: canonical,
        relative: entry.relative.clone(),
        occurrences: matched.ranges.len(),
        fingerprint,
    }))
}

fn read_fingerprint(path: &Path) -> Result<(Vec<u8>, [u8; 32]), String> {
    use sha2::{Digest, Sha256};

    let file = fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_SEARCH_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_SEARCH_FILE_BYTES {
        return Err(tr!("文件超过 32 MiB", "The file exceeds 32 MiB").to_owned());
    }
    let hash: [u8; 32] = Sha256::digest(&bytes).into();
    Ok((bytes, hash))
}

/// Re-validates the path chosen by `Document::open` before the replacement
/// write. `Document::open` canonicalizes internally, so the opened path must
/// still be the planned canonical path, stay inside the workspace root, and be
/// an ordinary non-link file.
fn validate_opened_replace_target(
    root: &Path,
    planned_path: &Path,
    document: &Document,
) -> Result<(), String> {
    if document.path != planned_path {
        return Err(tr!(
            "文件在搜索后已被替换，已拒绝写入",
            "The file was replaced after the search; the write was refused"
        )
        .to_owned());
    }
    if !document.path.starts_with(root) {
        return Err(tr!("文件位于工作区之外", "The file is outside the workspace").to_owned());
    }
    match fs::symlink_metadata(&document.path) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => Ok(()),
        Ok(_) => Err(tr!("不是普通文件", "Not a regular file").to_owned()),
        Err(_) => Err(tr!(
            "文件已被删除或移动，搜索后已变化",
            "The file was deleted or moved after the search"
        )
        .to_owned()),
    }
}

/// Executes one planned file. The path, regular-file type, size and SHA-256
/// fingerprint are rechecked first; then the full document is reopened and
/// re-matched. The write goes through `Document::save_with_durability`, whose
/// compare-and-swap still refuses a change that lands after this check.
pub fn apply_replace_file(
    plan: &ReplacePlan,
    file: &ReplacePlanFile,
    cancel: &SearchCancel,
) -> ReplaceFileOutcome {
    if cancel.is_cancelled() {
        return ReplaceFileOutcome::skipped(file, 0, tr!("替换已取消", "Replacement cancelled"));
    }
    if !plan.is_complete() {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "替换计划不完整，已拒绝执行",
                "The replacement plan is incomplete and was not executed"
            ),
        );
    }
    if !plan
        .files
        .iter()
        .any(|planned| planned.path == file.path && planned.fingerprint == file.fingerprint)
    {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "文件不属于本次替换计划",
                "The file is not part of this replacement plan"
            ),
        );
    }
    let metadata = match fs::symlink_metadata(&file.path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return ReplaceFileOutcome::skipped(
                file,
                0,
                tr!(
                    "文件已被删除或移动，搜索后已变化",
                    "The file was deleted or moved after the search"
                ),
            );
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return ReplaceFileOutcome::skipped(file, 0, tr!("不是普通文件", "Not a regular file"));
    }
    if metadata.len() > MAX_SEARCH_FILE_BYTES {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!("文件超过 32 MiB", "The file exceeds 32 MiB"),
        );
    }
    if fs::metadata(&file.path).is_ok_and(|metadata| metadata.permissions().readonly()) {
        return ReplaceFileOutcome::skipped(file, 0, tr!("文件为只读", "The file is read-only"));
    }
    let canonical = match file.path.canonicalize() {
        Ok(canonical) => canonical,
        Err(_) => {
            return ReplaceFileOutcome::skipped(
                file,
                0,
                tr!(
                    "文件已被删除或移动，搜索后已变化",
                    "The file was deleted or moved after the search"
                ),
            );
        }
    };
    if canonical != file.path || !canonical.starts_with(&plan.root) {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!("文件在搜索后已变化", "The file changed after the search"),
        );
    }
    let (first, fingerprint) = match read_fingerprint(&canonical) {
        Ok(snapshot) => snapshot,
        Err(reason) => return ReplaceFileOutcome::skipped(file, 0, reason),
    };
    if fingerprint != file.fingerprint {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "文件内容在搜索后已变化",
                "The file contents changed after the search"
            ),
        );
    }
    let (document, text) = match Document::open(&canonical) {
        Ok(opened) => opened,
        Err(error) => return ReplaceFileOutcome::skipped(file, 0, error.to_string()),
    };
    // `Document::open` canonicalizes again and saves through that path. A
    // symlink swapped in after the first canonicalize could therefore move the
    // write outside the workspace. Bind the opened path back to the plan.
    if let Err(reason) = validate_opened_replace_target(&plan.root, &file.path, &document) {
        return ReplaceFileOutcome::skipped(file, 0, reason);
    }
    let (second, second_fingerprint) = match read_fingerprint(&document.path) {
        Ok(snapshot) => snapshot,
        Err(reason) => return ReplaceFileOutcome::skipped(file, 0, reason),
    };
    if first != second || fingerprint != second_fingerprint {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "文件正在被其他程序修改",
                "The file is being modified by another application"
            ),
        );
    }
    if !document.can_save_in_place() {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "文件混用了 LF 和 CRLF 换行符",
                "The file mixes LF and CRLF line endings"
            ),
        );
    }
    if !document.matches_disk_text(&text) {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "文件编码无法原样保存",
                "The file encoding cannot be saved in place"
            ),
        );
    }
    let match_limit = file
        .occurrences
        .max(1)
        .saturating_add(1)
        .min(MAX_LITERAL_RANGES);
    let matched = find_literal_ranges_cancellable(
        &text,
        &plan.query,
        plan.options.find_options(),
        match_limit,
        cancel,
        Instant::now() + SEARCH_TIME_BUDGET,
    );
    if matched.cancelled {
        return ReplaceFileOutcome::skipped(file, 0, tr!("替换已取消", "Replacement cancelled"));
    }
    if matched.timed_out {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "达到时间上限，替换已中止",
                "The time limit was reached; the replacement was stopped"
            ),
        );
    }
    if matched.truncated {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!(
                "匹配数量超出上限，替换已中止",
                "The match count exceeded the limit; the replacement was stopped"
            ),
        );
    }
    let ranges = matched.ranges;
    if ranges.is_empty() {
        return ReplaceFileOutcome::skipped(
            file,
            0,
            tr!("搜索后已没有匹配内容", "No matches remain after the search"),
        );
    }
    let occurrences = ranges.len();
    let new_text = replace_text_ranges(&text, &ranges, &plan.replacement);
    if new_text == text {
        return ReplaceFileOutcome::skipped(
            file,
            occurrences,
            tr!(
                "替换结果与原内容相同",
                "The replacement leaves the file unchanged"
            ),
        );
    }
    match document.save_with_durability(&new_text) {
        Ok(outcome) => {
            let (document, durability) = outcome.into_parts();
            ReplaceFileOutcome {
                path: file.path.clone(),
                relative: file.relative.clone(),
                occurrences,
                status: ReplaceFileStatus::Written {
                    durability_warning: durability.map(|error| error.to_string()),
                },
                document: Some(document),
                text: Some(new_text),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            ReplaceFileOutcome::skipped(
                file,
                occurrences,
                tr!("文件为只读", "The file is read-only"),
            )
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            ReplaceFileOutcome::skipped(file, occurrences, error.to_string())
        }
        Err(error) => ReplaceFileOutcome::failed(file, occurrences, error.to_string()),
    }
}

fn replace_text_ranges(text: &str, ranges: &[Range<usize>], replacement: &str) -> String {
    let mut out = String::with_capacity(
        text.len()
            .saturating_add(ranges.len().saturating_mul(replacement.len())),
    );
    let mut cursor = 0usize;
    for range in ranges {
        out.push_str(&text[cursor..range.start]);
        out.push_str(replacement);
        cursor = range.end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Resolve the application data directory, honoring the process-wide runtime
/// pin claimed at startup or by a diagnostic window.
pub(crate) fn app_data_dir() -> io::Result<PathBuf> {
    if let Some(path) = RUNTIME_DATA_DIR.get() {
        return Ok(path.clone());
    }
    crate::platform::paths::app_data_dir()
}

/// Pin all state reads/writes in this process to the directory claimed at
/// startup, or to the private directory allocated for a diagnostic window.
pub(crate) fn set_runtime_data_dir(path: PathBuf) {
    RUNTIME_DATA_DIR
        .set(path)
        .expect("runtime data directory set twice");
}

fn ensure_data_dir(path: &Path) -> io::Result<()> {
    crate::platform::fs::ensure_private_dir(path)
}

fn write_recovery_in(data_dir: &Path, recovery: &Recovery) -> io::Result<()> {
    let bytes = encode_recovery(recovery)?;
    write_state_file(data_dir, RECOVERY_FILE, &bytes)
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
    preserve_state_artifact_named(data_dir, path, stem, "")
}

fn preserve_state_artifact_named(
    data_dir: &Path,
    path: &Path,
    stem: &str,
    version_suffix: &str,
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
            "{stem}.preserved{version_suffix}-{:020}-{:08x}-{:016x}",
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

/// Clears only layouts this build understands. Retired layouts are removed as
/// well; only a future version is protected because this build cannot parse or
/// safely replace it.
///
/// A parseable or damaged artifact is backed up first, matching the startup
/// path: a session corrupted at runtime must stay recoverable when the user
/// turns startup restore off.
fn clear_session_in(data_dir: &Path) -> io::Result<()> {
    if session_has_future_version(data_dir)? {
        return Ok(());
    }
    let path = data_dir.join(SESSION_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            preserve_state_artifact(data_dir, &path, SESSION_FILE)?;
            Ok(())
        }
        Ok(_) => clear_named_in(data_dir, SESSION_FILE),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn session_has_future_version(data_dir: &Path) -> io::Result<bool> {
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
        .is_some_and(|version| version > SESSION_VERSION))
}

fn write_session_in(data_dir: &Path, session: &Session) -> io::Result<()> {
    let bytes = encode_session_with_budget(session)?;
    ensure_replaceable_session(data_dir)?;
    write_state_file(data_dir, SESSION_FILE, &bytes)
}

fn ensure_replaceable_session(data_dir: &Path) -> io::Result<()> {
    let Some(existing) = read_limited(data_dir.join(SESSION_FILE), MAX_SESSION_BYTES)? else {
        return Ok(());
    };
    match encoded_version(&existing, SESSION_FORMAT_PREFIX) {
        Some(version) if version == SESSION_VERSION => decode_session(&existing).map(|_| ()),
        // A retired layout is backed up before this build replaces it with a
        // v4 snapshot. Startup normally does this first; a write can still
        // perform it when the app was left running while state was replaced.
        Some(version) if version < SESSION_VERSION => {
            preserve_retired_session(data_dir, version).map(|_| ())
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
        && version != SESSION_VERSION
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

/// Startup is the only path allowed to consume a retired session: its bytes
/// are backed up under `session.recover.preserved-v<version>-*` and the app
/// continues with an empty session so a fresh v4 snapshot can be written.
fn read_session_for_startup_in(data_dir: &Path) -> io::Result<SessionStartup> {
    let path = data_dir.join(SESSION_FILE);
    let bytes = match read_limited(path, MAX_SESSION_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(StartupState::Loaded(None)),
        Err(error) if is_corrupt_state(&error) => {
            let path = data_dir.join(SESSION_FILE);
            return match preserve_state_artifact(data_dir, &path, SESSION_FILE)? {
                Some(path) => Ok(StartupState::Preserved { path, error }),
                None => Err(error),
            };
        }
        Err(error) => return Err(error),
    };
    match encoded_version(&bytes, SESSION_FORMAT_PREFIX) {
        Some(version) if version > SESSION_VERSION => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            tr!(
                "上次会话文件版本与当前应用不兼容",
                "The previous session was saved by an incompatible version"
            ),
        )),
        Some(version) if version < SESSION_VERSION => {
            match preserve_retired_session(data_dir, version)? {
                Some(path) => Ok(StartupState::Retired { path }),
                // The retired file vanished between the version check and the
                // backup; there is nothing for this launch to restore either way.
                None => Ok(StartupState::Loaded(None)),
            }
        }
        Some(_) => match decode_session(&bytes) {
            Ok(session) => Ok(StartupState::Loaded(Some(session))),
            Err(error) if is_corrupt_state(&error) => {
                let path = data_dir.join(SESSION_FILE);
                match preserve_state_artifact(data_dir, &path, SESSION_FILE)? {
                    Some(path) => Ok(StartupState::Preserved { path, error }),
                    None => Err(error),
                }
            }
            Err(error) => Err(error),
        },
        None => {
            let error = corrupt(tr!(
                "工作区恢复文件格式无效",
                "The workspace restoration file is invalid"
            ));
            let path = data_dir.join(SESSION_FILE);
            match preserve_state_artifact(data_dir, &path, SESSION_FILE)? {
                Some(path) => Ok(StartupState::Preserved { path, error }),
                None => Err(error),
            }
        }
    }
}

fn preserve_retired_session(data_dir: &Path, version: u8) -> io::Result<Option<PathBuf>> {
    let path = data_dir.join(SESSION_FILE);
    preserve_state_artifact_named(data_dir, &path, SESSION_FILE, &format!("-v{version}"))
}

fn is_corrupt_state(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData && error.raw_os_error().is_none()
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
    write_state_file(data_dir, RECENT_WORKSPACES_FILE, &bytes)?;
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
    write_state_file(data_dir, PREFERENCES_FILE, &bytes)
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

fn truncated_unique_lines(lines: &[u32]) -> Vec<u32> {
    let mut lines = lines.to_vec();
    lines.sort_unstable();
    lines.dedup();
    lines.truncate(SESSION_FOLD_LIMIT);
    lines
}

fn push_viewport(bytes: &mut Vec<u8>, viewport: Option<SessionViewport>) {
    match viewport.filter(|viewport| {
        viewport.intra_row.is_finite() && (0. ..=1.).contains(&viewport.intra_row)
    }) {
        Some(viewport) => {
            bytes.push(1);
            bytes.extend_from_slice(&viewport.source_line.to_le_bytes());
            bytes.extend_from_slice(&viewport.intra_row.to_le_bytes());
        }
        None => {
            bytes.push(0);
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&0f32.to_le_bytes());
        }
    }
}

fn push_session_window(bytes: &mut Vec<u8>, window: Option<SessionWindow>) {
    let valid = window.filter(|window| {
        window.x.is_finite()
            && window.y.is_finite()
            && window.width.is_finite()
            && window.height.is_finite()
            && window.width > 0.
            && window.height > 0.
    });
    match valid {
        Some(window) => {
            bytes.push(1);
            bytes.push(match window.state {
                SessionWindowState::Windowed => 0,
                SessionWindowState::Maximized => 1,
            });
            for value in [window.x, window.y, window.width, window.height] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        None => {
            bytes.push(0);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 16]);
        }
    }
}

fn encode_session(session: &Session) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(SESSION_MAGIC);
    push_optional_path(&mut bytes, session.workspace.as_deref())?;
    let tabs = &session.tabs[..session.tabs.len().min(MAX_SESSION_OPEN_FILES)];
    bytes.extend_from_slice(&(tabs.len() as u32).to_le_bytes());
    for tab in tabs {
        push_path(&mut bytes, &tab.path)?;
        bytes.push(tab.mode.bits());
        bytes.extend_from_slice(&tab.content_sha256);
        match tab.selection {
            Some(selection) => {
                bytes.push(1);
                bytes.extend_from_slice(&selection.anchor_byte.to_le_bytes());
                bytes.extend_from_slice(&selection.cursor_byte.to_le_bytes());
            }
            None => {
                bytes.push(0);
                bytes.extend_from_slice(&0u64.to_le_bytes());
                bytes.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        push_viewport(&mut bytes, tab.editor_viewport);
        push_viewport(&mut bytes, tab.reader_viewport);
        let folds = truncated_unique_lines(&tab.folded_headings);
        bytes.extend_from_slice(&(folds.len() as u32).to_le_bytes());
        for line in folds {
            bytes.extend_from_slice(&line.to_le_bytes());
        }
        let bookmarks = truncated_unique_lines(&tab.bookmarks);
        bytes.extend_from_slice(&(bookmarks.len() as u32).to_le_bytes());
        for line in bookmarks {
            bytes.extend_from_slice(&line.to_le_bytes());
        }
    }
    let active = session.active_tab.filter(|active| *active < tabs.len());
    match active {
        Some(active) => {
            bytes.push(1);
            bytes.extend_from_slice(&(active as u32).to_le_bytes());
        }
        None => {
            bytes.push(0);
            bytes.extend_from_slice(&0u32.to_le_bytes());
        }
    }
    push_path_list(&mut bytes, &session.recent_files, MAX_SESSION_RECENT)?;
    let mut window_flags = 0u8;
    window_flags |= u8::from(session.focus_mode);
    window_flags |= u8::from(session.typewriter_mode) << 1;
    window_flags |= u8::from(session.sidebar_visible) << 2;
    bytes.push(window_flags);
    let sidebar_width = session
        .sidebar_width
        .filter(|width| width.is_finite() && *width > 0.);
    bytes.push(u8::from(sidebar_width.is_some()));
    bytes.extend_from_slice(&sidebar_width.unwrap_or_default().to_le_bytes());
    push_session_window(&mut bytes, session.window);
    match session.window_display_uuid {
        Some(uuid) => {
            bytes.push(1);
            bytes.extend_from_slice(&uuid);
        }
        None => {
            bytes.push(0);
            bytes.extend_from_slice(&[0; 16]);
        }
    }
    Ok(bytes)
}

/// Encode a session that fits the read-side 8 MiB limit.
///
/// Recent entries are dropped first, then non-active tabs, then fold/bookmark
/// lists are halved. The active tab and its view state survive as long as the
/// file can be represented at all; failing to fit is an explicit error rather
/// than writing a file this build cannot read back.
fn encode_session_with_budget(session: &Session) -> io::Result<Vec<u8>> {
    let mut candidate = session.clone();
    loop {
        let bytes = encode_session(&candidate)?;
        if bytes.len() <= MAX_SESSION_BYTES {
            return Ok(bytes);
        }
        if !candidate.recent_files.is_empty() {
            let keep = candidate.recent_files.len() / 2;
            candidate.recent_files.truncate(keep);
            continue;
        }
        if candidate.tabs.len() > 1 {
            let active = candidate.active_tab.unwrap_or(usize::MAX);
            let remove = (0..candidate.tabs.len())
                .rev()
                .find(|index| *index != active)
                .unwrap_or(candidate.tabs.len() - 1);
            candidate.tabs.remove(remove);
            candidate.active_tab = candidate.active_tab.and_then(|active| {
                if remove < active {
                    Some(active - 1)
                } else if remove == active {
                    None
                } else {
                    Some(active)
                }
            });
            continue;
        }
        let mut trimmed = false;
        for tab in &mut candidate.tabs {
            if tab.folded_headings.len() > 1 {
                tab.folded_headings.truncate(tab.folded_headings.len() / 2);
                trimmed = true;
            }
            if tab.bookmarks.len() > 1 {
                tab.bookmarks.truncate(tab.bookmarks.len() / 2);
                trimmed = true;
            }
        }
        if trimmed {
            continue;
        }
        let mut cleared = false;
        for tab in &mut candidate.tabs {
            if !tab.folded_headings.is_empty() || !tab.bookmarks.is_empty() {
                tab.folded_headings.clear();
                tab.bookmarks.clear();
                cleared = true;
            }
        }
        if cleared {
            continue;
        }
        return Err(invalid(tr!(
            "会话数据超过大小上限，无法保存",
            "The session is larger than the size limit and cannot be saved"
        )));
    }
}

fn decode_session(bytes: &[u8]) -> io::Result<Session> {
    if bytes.starts_with(SESSION_MAGIC) {
        decode_current_session(bytes)
    } else {
        Err(corrupt(tr!(
            "工作区恢复文件格式无效",
            "The workspace restoration file is invalid"
        )))
    }
}

fn read_session_tab(cursor: &mut Cursor<'_>) -> io::Result<SessionTab> {
    let path = read_path(
        cursor,
        tr!("打开文件路径无效", "An open file path is invalid"),
    )?;
    let mode = SessionMode::from_bits(cursor.u8()?).ok_or_else(|| {
        corrupt(tr!(
            "工作区标签页模式无效",
            "The workspace tab mode is invalid"
        ))
    })?;
    let mut content_sha256 = [0u8; 32];
    content_sha256.copy_from_slice(cursor.take(32)?);
    let selection = match read_flag(cursor)? {
        false => {
            let anchor = cursor.u64()?;
            let cursor_byte = cursor.u64()?;
            if anchor != 0 || cursor_byte != 0 {
                return Err(corrupt(tr!(
                    "工作区选择标记无效",
                    "The workspace selection marker is invalid"
                )));
            }
            None
        }
        true => Some(SessionSelection {
            anchor_byte: cursor.u64()?,
            cursor_byte: cursor.u64()?,
        }),
    };
    let editor_viewport = read_session_viewport(cursor)?;
    let reader_viewport = read_session_viewport(cursor)?;
    let folded_headings = read_line_list(cursor, false)?;
    let bookmarks = read_line_list(cursor, true)?;
    Ok(SessionTab {
        path,
        mode,
        content_sha256,
        selection,
        editor_viewport,
        reader_viewport,
        folded_headings,
        bookmarks,
    })
}

fn read_session_viewport(cursor: &mut Cursor<'_>) -> io::Result<Option<SessionViewport>> {
    if !read_flag(cursor)? {
        let source_line = cursor.u32()?;
        let intra_row_bits = cursor.u32()?;
        if source_line != 0 || intra_row_bits != 0 {
            return Err(corrupt(tr!(
                "工作区视口标记无效",
                "The workspace viewport marker is invalid"
            )));
        }
        return Ok(None);
    }
    let source_line = cursor.u32()?;
    let intra_row_bits = cursor.u32()?;
    let intra_row = f32::from_bits(intra_row_bits);
    if !intra_row.is_finite() || !(0. ..=1.).contains(&intra_row) {
        return Err(corrupt(tr!(
            "工作区视口位置无效",
            "The workspace viewport position is invalid"
        )));
    }
    Ok(Some(SessionViewport {
        source_line,
        intra_row,
    }))
}

fn read_line_list(cursor: &mut Cursor<'_>, one_based: bool) -> io::Result<Vec<u32>> {
    let count = cursor.u32()? as usize;
    if count > SESSION_FOLD_LIMIT || count > cursor.remaining() / 4 {
        return Err(corrupt(tr!(
            "工作区折叠或书签列表无效",
            "The workspace fold or bookmark list is invalid"
        )));
    }
    let mut lines = Vec::with_capacity(count);
    let mut previous = None;
    for _ in 0..count {
        let line = cursor.u32()?;
        if one_based && line == 0 {
            return Err(corrupt(tr!(
                "工作区书签行号无效",
                "The workspace bookmark line is invalid"
            )));
        }
        if previous.is_some_and(|previous| line <= previous) {
            return Err(corrupt(tr!(
                "工作区折叠或书签行号未递增",
                "The workspace fold or bookmark lines are not increasing"
            )));
        }
        previous = Some(line);
        lines.push(line);
    }
    Ok(lines)
}

fn read_flag(cursor: &mut Cursor<'_>) -> io::Result<bool> {
    match cursor.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(corrupt(tr!(
            "工作区恢复标记无效",
            "The workspace restoration marker is invalid"
        ))),
    }
}

fn read_path(cursor: &mut Cursor<'_>, label: &'static str) -> io::Result<PathBuf> {
    let len = cursor.u32()? as usize;
    if len == 0 || len > MAX_STORED_PATH_BYTES {
        return Err(corrupt(label));
    }
    path_from_bytes(cursor.take(len)?)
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
    let tab_count = cursor.u32()? as usize;
    // Every tab stores a path prefix plus fixed state, and no tab may be
    // accepted beyond the documented limit.
    if tab_count > MAX_SESSION_OPEN_FILES || tab_count > cursor.remaining() / 45 {
        return Err(corrupt(tr!(
            "工作区标签页数量无效",
            "The workspace tab count is invalid"
        )));
    }
    let mut tabs = Vec::with_capacity(tab_count);
    for _ in 0..tab_count {
        tabs.push(read_session_tab(&mut cursor)?);
    }
    let active_tab = match read_flag(&mut cursor)? {
        false => {
            let index = cursor.u32()?;
            if index != 0 {
                return Err(corrupt(tr!(
                    "工作区活动标签页标记无效",
                    "The workspace active tab marker is invalid"
                )));
            }
            None
        }
        true => Some(cursor.u32()? as usize),
    };
    if active_tab.is_some_and(|active| active >= tabs.len()) {
        return Err(corrupt(tr!(
            "工作区活动标签页无效",
            "The workspace active tab is invalid"
        )));
    }
    let recent_files = read_path_list(
        &mut cursor,
        MAX_SESSION_RECENT,
        tr!("最近文件路径无效", "A recent file path is invalid"),
    )?;
    let window_flags = cursor.u8()?;
    let has_sidebar_width = read_flag(&mut cursor)?;
    let sidebar_width_bits = cursor.u32()?;
    let has_window = read_flag(&mut cursor)?;
    let window_state = cursor.u8()?;
    let mut window_values = [0f32; 4];
    for value in &mut window_values {
        *value = f32::from_bits(cursor.u32()?);
    }
    if window_flags & !0b111 != 0 {
        return Err(corrupt(tr!(
            "工作区窗口状态包含未知选项",
            "The workspace window state contains an unknown option"
        )));
    }
    if !has_sidebar_width && sidebar_width_bits != 0 {
        return Err(corrupt(tr!(
            "工作区侧边栏宽度标记无效",
            "The workspace sidebar width marker is invalid"
        )));
    }
    let sidebar_width = has_sidebar_width.then(|| f32::from_bits(sidebar_width_bits));
    if sidebar_width.is_some_and(|width| !width.is_finite() || width <= 0.) {
        return Err(corrupt(tr!(
            "工作区侧边栏宽度无效",
            "The workspace sidebar width is invalid"
        )));
    }
    let window = if has_window {
        let state = match window_state {
            0 => SessionWindowState::Windowed,
            1 => SessionWindowState::Maximized,
            _ => {
                return Err(corrupt(tr!(
                    "工作区窗口状态无效",
                    "The workspace window state is invalid"
                )));
            }
        };
        let [x, y, width, height] = window_values;
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.
            || height <= 0.
        {
            return Err(corrupt(tr!(
                "工作区窗口位置无效",
                "The workspace window geometry is invalid"
            )));
        }
        Some(SessionWindow {
            state,
            x,
            y,
            width,
            height,
        })
    } else {
        if window_state != 0 || window_values.iter().any(|value| value.to_bits() != 0) {
            return Err(corrupt(tr!(
                "工作区窗口标记无效",
                "The workspace window marker is invalid"
            )));
        }
        None
    };
    let window_display_uuid = if read_flag(&mut cursor)? {
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(cursor.take(16)?);
        Some(uuid)
    } else {
        let uuid = cursor.take(16)?;
        if uuid.iter().any(|byte| *byte != 0) {
            return Err(corrupt(tr!(
                "工作区显示器标记无效",
                "The workspace display marker is invalid"
            )));
        }
        None
    };
    expect_session_end(&cursor)?;
    Ok(Session {
        workspace,
        tabs,
        active_tab,
        recent_files,
        focus_mode: window_flags & 0b001 != 0,
        typewriter_mode: window_flags & 0b010 != 0,
        sidebar_visible: window_flags & 0b100 != 0,
        sidebar_width,
        window,
        window_display_uuid,
    })
}

/// Clamp persisted window geometry against the current primary display.
///
/// Invalid values become a centered default, sizes are bounded, and a window
/// whose rectangle no longer intersects the visible area is recentered. The
/// result keeps `Maximized` while supplying usable restore bounds.
pub fn clamp_session_window(
    window: Option<SessionWindow>,
    visible: Option<SessionWindow>,
) -> SessionWindow {
    let display = visible.filter(|bounds| {
        bounds.x.is_finite()
            && bounds.y.is_finite()
            && bounds.width.is_finite()
            && bounds.height.is_finite()
            && bounds.width > 0.
            && bounds.height > 0.
    });
    let default_size = |display: Option<SessionWindow>| {
        let width = display.map_or(DEFAULT_WINDOW_WIDTH, |bounds| {
            bounds.width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_SIDE)
        });
        let height = display.map_or(DEFAULT_WINDOW_HEIGHT, |bounds| {
            bounds.height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_SIDE)
        });
        (
            width.min(DEFAULT_WINDOW_WIDTH),
            height.min(DEFAULT_WINDOW_HEIGHT),
        )
    };
    let center = |width: f32, height: f32, display: Option<SessionWindow>| match display {
        Some(bounds) => (
            bounds.x + (bounds.width - width) / 2.,
            bounds.y + (bounds.height - height) / 2.,
        ),
        None => (0., 0.),
    };
    let state = window.map_or(SessionWindowState::Windowed, |window| window.state);
    let Some(window) = window else {
        let (width, height) = default_size(display);
        let (x, y) = center(width, height, display);
        return SessionWindow {
            state: SessionWindowState::Windowed,
            x,
            y,
            width,
            height,
        };
    };
    let invalid_geometry = !window.x.is_finite()
        || !window.y.is_finite()
        || !window.width.is_finite()
        || !window.height.is_finite()
        || window.width <= 0.
        || window.height <= 0.;
    if invalid_geometry {
        let (width, height) = default_size(display);
        let (x, y) = center(width, height, display);
        return SessionWindow {
            state,
            x,
            y,
            width,
            height,
        };
    }
    let max_width = display.map_or(MAX_WINDOW_SIDE, |bounds| bounds.width.max(MIN_WINDOW_WIDTH));
    let max_height = display.map_or(MAX_WINDOW_SIDE, |bounds| {
        bounds.height.max(MIN_WINDOW_HEIGHT)
    });
    let width = window
        .width
        .clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_SIDE.min(max_width));
    let height = window
        .height
        .clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_SIDE.min(max_height));
    let Some(display) = display else {
        return SessionWindow {
            state,
            x: window.x,
            y: window.y,
            width,
            height,
        };
    };
    let intersects = window.x < display.x + display.width
        && window.x + width > display.x
        && window.y < display.y + display.height
        && window.y + height > display.y;
    let (mut x, mut y) = if intersects {
        (window.x, window.y)
    } else {
        center(width, height, Some(display))
    };
    x = x.clamp(
        display.x,
        (display.x + display.width - width).max(display.x),
    );
    y = y.clamp(
        display.y,
        (display.y + display.height - height).max(display.y),
    );
    SessionWindow {
        state,
        x,
        y,
        width,
        height,
    }
}

fn valid_display_bounds(bounds: &SessionWindow) -> bool {
    bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
        && bounds.width > 0.
        && bounds.height > 0.
}

fn window_intersection_area(window: &SessionWindow, display: &SessionWindow) -> f32 {
    let left = window.x.max(display.x);
    let right = (window.x + window.width).min(display.x + display.width);
    let top = window.y.max(display.y);
    let bottom = (window.y + window.height).min(display.y + display.height);
    (right - left).max(0.) * (bottom - top).max(0.)
}

/// Pick the display whose visible area contains the saved window center, or
/// the one with the largest overlap when the center falls outside every
/// display. `primary` is the fallback for a new or fully off-screen window.
pub fn session_window_display(
    window: Option<SessionWindow>,
    displays: &[SessionWindow],
    primary: Option<SessionWindow>,
) -> Option<SessionWindow> {
    let displays = displays
        .iter()
        .copied()
        .filter(valid_display_bounds)
        .collect::<Vec<_>>();
    if let Some(window) = window.filter(|window| {
        window.x.is_finite()
            && window.y.is_finite()
            && window.width.is_finite()
            && window.height.is_finite()
            && window.width > 0.
            && window.height > 0.
    }) {
        let center_x = window.x + window.width / 2.;
        let center_y = window.y + window.height / 2.;
        if let Some(display) = displays.iter().find(|display| {
            center_x >= display.x
                && center_x <= display.x + display.width
                && center_y >= display.y
                && center_y <= display.y + display.height
        }) {
            return Some(*display);
        }
        if let Some((_, display)) = displays
            .iter()
            .map(|display| (window_intersection_area(&window, display), *display))
            .filter(|(area, _)| *area > 0.)
            .max_by(|left, right| left.0.total_cmp(&right.0))
        {
            return Some(display);
        }
    }
    primary
        .filter(valid_display_bounds)
        .or_else(|| displays.first().copied())
}

/// One platform display exposed to the session layer. `id` is the raw
/// `DisplayId` value; `uuid` is the stable platform identity when available.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionDisplay {
    pub id: u64,
    pub uuid: Option<[u8; 16]>,
    pub bounds: SessionWindow,
}

/// A resolved window geometry together with the display it belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedSessionWindow {
    pub window: SessionWindow,
    pub display_id: Option<u64>,
    pub display_uuid: Option<[u8; 16]>,
}

/// Resolve saved geometry to a specific display and clamp it there.
///
/// A saved UUID wins so a macOS window reported in screen-local coordinates
/// returns to the same screen. Otherwise the center/intersection rule selects
/// a display, with `primary` as the final fallback.
pub fn resolve_session_window_display(
    window: Option<SessionWindow>,
    saved_uuid: Option<[u8; 16]>,
    displays: &[SessionDisplay],
    primary: Option<u64>,
) -> ResolvedSessionWindow {
    let valid = displays
        .iter()
        .filter(|display| valid_display_bounds(&display.bounds))
        .collect::<Vec<_>>();
    let chosen = saved_uuid
        .and_then(|uuid| {
            valid
                .iter()
                .find(|display| display.uuid == Some(uuid))
                .copied()
        })
        .or_else(|| {
            let bounds = valid
                .iter()
                .map(|display| display.bounds)
                .collect::<Vec<_>>();
            let primary_bounds = primary
                .and_then(|id| {
                    valid
                        .iter()
                        .find(|display| display.id == id)
                        .map(|display| display.bounds)
                })
                .or_else(|| valid.first().map(|display| display.bounds));
            session_window_display(window, &bounds, primary_bounds).and_then(|chosen| {
                valid
                    .iter()
                    .find(|display| display.bounds == chosen)
                    .copied()
            })
        });
    match chosen {
        Some(display) => ResolvedSessionWindow {
            window: clamp_session_window(window, Some(display.bounds)),
            display_id: Some(display.id),
            display_uuid: display.uuid,
        },
        None => ResolvedSessionWindow {
            window: clamp_session_window(window, None),
            display_id: None,
            display_uuid: None,
        },
    }
}

/// Clamp a saved window against the display that actually contains it. A
/// secondary display with a negative origin is valid; only a window that
/// intersects no display falls back to `primary`.
#[cfg(test)]
pub fn clamp_session_window_to_displays(
    window: Option<SessionWindow>,
    displays: &[SessionWindow],
    primary: Option<SessionWindow>,
) -> SessionWindow {
    let target = session_window_display(window, displays, primary);
    clamp_session_window(window, target)
}

/// Fold one observed window frame into the persisted geometry.
///
/// When maximized, the platform reports the maximized frame on macOS and
/// X11; keep the last ordinary windowed geometry as the restore bounds. When
/// no windowed geometry has been observed yet, use this frame as the fallback.
pub fn merge_observed_window_bounds(
    last_windowed: Option<SessionWindow>,
    maximized: bool,
    current: SessionWindow,
) -> (Option<SessionWindow>, SessionWindow) {
    let current_windowed = SessionWindow {
        state: SessionWindowState::Windowed,
        ..current
    };
    if maximized {
        let restore = last_windowed.unwrap_or_else(|| {
            // A fresh launch can be maximized before any ordinary frame is
            // observed. The maximized frame is not a usable restore size, so
            // synthesize a centered default within it.
            let width = current_windowed.width.min(DEFAULT_WINDOW_WIDTH);
            let height = current_windowed.height.min(DEFAULT_WINDOW_HEIGHT);
            SessionWindow {
                state: SessionWindowState::Windowed,
                x: current_windowed.x + (current_windowed.width - width) / 2.,
                y: current_windowed.y + (current_windowed.height - height) / 2.,
                width,
                height,
            }
        });
        (
            last_windowed,
            SessionWindow {
                state: SessionWindowState::Maximized,
                ..restore
            },
        )
    } else {
        (
            Some(current_windowed),
            SessionWindow {
                state: SessionWindowState::Windowed,
                ..current
            },
        )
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

/// Atomically replace one application-state file.
///
/// State files are private (0600) inside a private (0700) directory and their
/// parent directory sync is part of the write contract.
fn write_state_file(data_dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    durability::write_atomic(
        &data_dir.join(name),
        bytes,
        &AtomicWriteOptions {
            file_mode: FileMode::Unix(crate::platform::fs::PRIVATE_FILE_MODE),
            create_parent: true,
            parent_mode: Some(crate::platform::fs::PRIVATE_DIR_MODE),
            ..AtomicWriteOptions::default()
        },
    )?
    .into_result()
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
    use std::io::Write as _;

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
            .map(|entry| display_relative(&entry.relative))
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
    fn workspace_snapshot_detects_added_removed_and_modified_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::write(root.join("a.md"), "alpha").unwrap();
        fs::write(root.join("b.md"), "bravo").unwrap();
        fs::write(root.join("notes/c.txt"), "charlie").unwrap();

        let first = scan_workspace_snapshot(root).unwrap();
        assert!(!first.truncated);
        assert_eq!(first.root, root.canonicalize().unwrap());

        // A rescan with no disk changes produces an empty diff.
        let unchanged = scan_workspace_snapshot(root).unwrap();
        assert_eq!(
            diff_workspace_snapshot(&first, &unchanged).unwrap(),
            WorkspaceChanges::default()
        );

        fs::write(root.join("d.md"), "delta").unwrap();
        fs::remove_file(root.join("b.md")).unwrap();
        fs::write(root.join("a.md"), "alpha changed").unwrap();
        let second = scan_workspace_snapshot(root).unwrap();
        let changes = diff_workspace_snapshot(&first, &second).unwrap();
        assert!(!changes.truncated);
        assert_eq!(changes.added, vec![PathBuf::from("d.md")]);
        assert_eq!(changes.removed, vec![PathBuf::from("b.md")]);
        assert_eq!(
            changes.modified,
            vec![PathBuf::from("a.md")],
            "a same-named file with a different size/mtime must be reported as modified"
        );
    }

    #[test]
    fn workspace_snapshot_follows_hidden_symlink_and_asset_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::create_dir_all(root.join("note.assets")).unwrap();
        fs::write(root.join(".hidden.md"), "hidden").unwrap();
        fs::write(root.join(".git/secret.md"), "secret").unwrap();
        fs::write(root.join("note.md"), "note").unwrap();
        fs::write(root.join("note.assets/image.png"), "png").unwrap();
        fs::write(root.join("notes/report.docx"), "docx").unwrap();
        fs::write(outside.path().join("outside.md"), "outside").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.join("linked-dir")).unwrap();
            std::os::unix::fs::symlink(outside.path().join("outside.md"), root.join("linked.md"))
                .unwrap();
        }

        let snapshot = scan_workspace_snapshot(root).unwrap();
        let relative = snapshot
            .entries
            .iter()
            .map(|entry| display_relative(&entry.relative))
            .collect::<Vec<_>>();
        assert!(relative.contains(&"note.md".to_owned()));
        assert!(relative.contains(&"notes".to_owned()));
        assert!(
            relative.contains(&"notes/report.docx".to_owned()),
            "the explorer tracks unsupported ordinary files too"
        );
        assert!(!relative.iter().any(|path| path.starts_with('.')));
        assert!(!relative.iter().any(|path| path.contains("note.assets")));
        #[cfg(unix)]
        {
            assert!(!relative.iter().any(|path| path.contains("linked")));
        }
    }

    #[test]
    fn workspace_snapshot_truncates_at_entry_and_byte_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for index in 0..5 {
            fs::write(root.join(format!("note-{index}.md")), "0123456789").unwrap();
        }

        let entry_limited = scan_workspace_snapshot_with_limits(
            root,
            SnapshotLimits {
                max_entries: 3,
                max_bytes: u64::MAX,
            },
        )
        .unwrap();
        assert!(entry_limited.truncated);
        assert_eq!(entry_limited.entries.len(), 3);

        let byte_limited = scan_workspace_snapshot_with_limits(
            root,
            SnapshotLimits {
                max_entries: usize::MAX,
                max_bytes: 25,
            },
        )
        .unwrap();
        assert!(byte_limited.truncated);
        assert_eq!(
            byte_limited
                .entries
                .iter()
                .map(|entry| entry.size)
                .sum::<u64>(),
            20,
            "only whole files that fit the byte budget are recorded"
        );
        assert!(byte_limited.entries.len() < 5);

        let unlimited = scan_workspace_snapshot_with_limits(
            root,
            SnapshotLimits {
                max_entries: usize::MAX,
                max_bytes: u64::MAX,
            },
        )
        .unwrap();
        assert!(!unlimited.truncated);
        assert_eq!(unlimited.entries.len(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_snapshot_marks_unreadable_directories_as_truncated() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("ok.md"), "ok").unwrap();
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("hidden.md"), "hidden").unwrap();

        let original = fs::metadata(&blocked).unwrap().permissions();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root or a filesystem that ignores permission bits cannot exercise
        // this path; leave the directory readable and skip the assertion.
        if fs::read_dir(&blocked).is_ok() {
            fs::set_permissions(&blocked, original).unwrap();
            return;
        }

        let snapshot = scan_workspace_snapshot(&root).unwrap();
        fs::set_permissions(&blocked, original).unwrap();

        assert!(
            snapshot.truncated,
            "a transient unreadable directory must make the snapshot incomplete"
        );
        assert!(
            snapshot
                .entries
                .iter()
                .any(|entry| entry.relative == Path::new("blocked")),
            "the unreadable directory itself is still visible in its parent"
        );
    }

    #[test]
    fn workspace_snapshot_handles_empty_missing_and_invalid_roots() {
        let dir = tempfile::tempdir().unwrap();
        let empty = scan_workspace_snapshot(dir.path()).unwrap();
        assert!(empty.entries.is_empty());
        assert!(!empty.truncated);
        assert_eq!(empty.root, dir.path().canonicalize().unwrap());
        assert_eq!(
            diff_workspace_snapshot(&empty, &empty).unwrap(),
            WorkspaceChanges::default()
        );

        let missing = dir.path().join("missing");
        assert_eq!(
            scan_workspace_snapshot(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let file = dir.path().join("file.md");
        fs::write(&file, "file").unwrap();
        assert_eq!(
            scan_workspace_snapshot(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let other = tempfile::tempdir().unwrap();
        let other_snapshot = scan_workspace_snapshot(other.path()).unwrap();
        assert_eq!(
            diff_workspace_snapshot(&empty, &other_snapshot)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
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
    fn preview_ranges_keep_folded_prefix_and_truncated_hits_traceable() {
        let options = LiteralFindOptions {
            case_sensitive: true,
            whole_word: false,
        };

        // A hit spanning a collapsed whitespace run maps onto the folded space.
        let line = "foo \t bar";
        let ranges = find_literal_ranges(line, "o \t b", options);
        assert_eq!(ranges, vec![2..7]);
        let (preview, highlights) = preview_text_with_ranges(line, &ranges);
        assert_eq!(preview, "foo bar");
        assert_eq!(&preview[highlights[0].clone()], "o b");

        // Multiple ranges stay ordered and non-overlapping after the folded
        // whitespace shifts their preview offsets.
        let line = "aa  aa";
        let ranges = find_literal_ranges(line, "aa", options);
        let (preview, highlights) = preview_text_with_ranges(line, &ranges);
        assert_eq!(preview, "aa aa");
        assert_eq!(highlights, vec![0..2, 3..5]);

        // A prefix hit stays visible when the rest of the line is truncated.
        let line = format!("needle {}", "x".repeat(MAX_PREVIEW_CHARS + 40));
        let ranges = find_literal_ranges(&line, "needle", options);
        let (preview, highlights) = preview_text_with_ranges(&line, &ranges);
        assert!(preview.ends_with('…'));
        assert_eq!(&preview[highlights[0].clone()], "needle");

        // A hit beyond the truncation point cannot be mapped; the sidebar shows
        // the occurrence count instead of a silent, highlight-free row.
        let line = format!("{}needle", "x".repeat(MAX_PREVIEW_CHARS + 10));
        let ranges = find_literal_ranges(&line, "needle", options);
        assert!(!ranges.is_empty());
        let (preview, highlights) = preview_text_with_ranges(&line, &ranges);
        assert!(preview.ends_with('…'));
        assert!(highlights.is_empty());
    }

    #[test]
    fn search_and_replace_match_query_whitespace_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("note.md");
        fs::write(&path, "a foo b\nfoo b\n").unwrap();
        let cancel = SearchCancel::new();
        let options = SearchOptions {
            case_sensitive: true,
            ..SearchOptions::default()
        };

        let outcome =
            search_cancellable_with_options(root, " foo ", 10, &options, &cancel).unwrap();
        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(outcome.matches[0].line, 1);
        assert_eq!(outcome.matches[0].occurrences, 1);
        assert_eq!(outcome.matches[0].preview, "a foo b");

        let plan = plan_replace(root, " foo ", "X", &options, &cancel).unwrap();
        assert!(plan.is_complete());
        assert_eq!(plan.query, " foo ");
        assert_eq!(plan.occurrences, 1);
        let applied = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(applied.status.is_written());
        assert_eq!(fs::read_to_string(&path).unwrap(), "aXb\nfoo b\n");

        // An all-whitespace query is still treated as empty for search and
        // rejected for replacement.
        let outcome = search_cancellable_with_options(root, "   ", 10, &options, &cancel).unwrap();
        assert!(outcome.matches.is_empty());
        assert!(!outcome.query_too_long);
        assert_eq!(
            plan_replace(root, "   ", "X", &options, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn search_reports_skipped_files_even_when_the_last_entry_is_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("small.md"), "needle\n").unwrap();
        fs::write(root.join("zz-bad.md"), b"needle\xff\n").unwrap();
        let mut file = fs::File::create(root.join("zz-big.md")).unwrap();
        file.write_all(b"needle\n").unwrap();
        file.set_len(MAX_SEARCH_FILE_BYTES + 1).unwrap();

        let cancel = SearchCancel::new();
        let outcome = search_cancellable(root, "needle", 10, &cancel).unwrap();
        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(
            outcome.matches[0].path,
            root.join("small.md").canonicalize().unwrap()
        );
        assert!(outcome.skipped_oversized >= 1);
        assert!(outcome.skipped_unreadable >= 1);
        // Skipping the last oversized entry must not look like a complete
        // search to the sidebar: the counters above drive its skipped-file
        // notice. It is not a limit truncation.
        assert!(!outcome.is_truncated());
    }

    #[test]
    fn search_skipped_files_are_not_counted_as_searched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a-small.md"), "needle\n").unwrap();
        fs::write(root.join("b-unreadable.md"), b"needle\xff\n").unwrap();
        let mut big = fs::File::create(root.join("c-big.md")).unwrap();
        big.write_all(b"needle\n").unwrap();
        big.set_len(MAX_SEARCH_FILE_BYTES + 1).unwrap();

        let outcome = search_cancellable(root, "needle", 10, &SearchCancel::new()).unwrap();
        assert_eq!(outcome.files_searched, 1);
        assert!(outcome.skipped_oversized >= 1);
        assert!(outcome.skipped_unreadable >= 1);
    }

    #[test]
    fn search_depth_limit_is_a_scan_limit_not_an_unreadable_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut deepest = dir.path().to_path_buf();
        for depth in 0..=MAX_SCAN_DEPTH {
            deepest = deepest.join(format!("d{depth}"));
            fs::create_dir_all(&deepest).unwrap();
        }
        fs::write(deepest.join("deep.md"), "needle\n").unwrap();

        let outcome = search_cancellable(dir.path(), "needle", 10, &SearchCancel::new()).unwrap();
        assert!(
            outcome.truncation.scan_limit,
            "the depth cap must mark the traversal as limited"
        );
        assert!(
            !outcome.truncation.scan_incomplete,
            "a deliberate depth cap is not an unreadable folder: {:?}",
            outcome.truncation
        );
    }

    #[test]
    fn walk_entry_cap_is_reported_as_a_limit_not_an_unreadable_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.md"), "a\n").unwrap();
        fs::write(dir.path().join("b.md"), "b\n").unwrap();
        let outcome = walk_workspace(
            dir.path(),
            ScanFiles::DocumentsOnly,
            &SearchCancel::new(),
            1,
            false,
            |_, _| Ok(true),
        )
        .unwrap();
        assert!(outcome.limited);
        assert!(!outcome.unreadable);
        assert!(outcome.truncated());
    }

    #[test]
    fn search_marks_a_budget_prefix_of_the_last_file_as_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.md"), "needle\n").unwrap();
        fs::write(root.join("z.md"), "needle tail\n").unwrap();
        let cancel = SearchCancel::new();
        let options = SearchOptions::default();
        let first_bytes = fs::metadata(root.join("a.md")).unwrap().len();
        let last_bytes = fs::metadata(root.join("z.md")).unwrap().len();

        // Stop one byte short of the second (and last) file's end. The prefix
        // still matches, but the file was not fully searched, so the outcome
        // must be partial rather than silently complete.
        let outcome = search_cancellable_with_limits(
            root,
            "needle",
            10,
            &options,
            &cancel,
            first_bytes + last_bytes - 1,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(outcome.truncation.byte_budget);
        assert_eq!(outcome.matches.len(), 2);

        // A budget that ends exactly at the last byte is complete.
        let outcome = search_cancellable_with_limits(
            root,
            "needle",
            10,
            &options,
            &cancel,
            first_bytes + last_bytes,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(!outcome.is_truncated());
        assert_eq!(outcome.matches.len(), 2);
    }

    #[test]
    fn result_limit_is_reported_only_when_another_match_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("only.md"), "needle\n").unwrap();
        let cancel = SearchCancel::new();

        // Exactly one match with a one-result limit is a complete search, not
        // a truncation.
        let exact = search_cancellable(root, "needle", 1, &cancel).unwrap();
        assert_eq!(exact.matches.len(), 1);
        assert!(!exact.truncation.result_limit);
        assert!(!exact.is_truncated());

        // A second file containing another match proves the result set was
        // cut off at the limit.
        fs::write(root.join("second.md"), "needle again\n").unwrap();
        let limited = search_cancellable(root, "needle", 1, &cancel).unwrap();
        assert_eq!(limited.matches.len(), 1);
        assert!(limited.truncation.result_limit);
        assert!(limited.is_truncated());
    }

    #[test]
    fn search_truncation_names_time_budget_separately() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("note.md"), "needle\n").unwrap();
        let cancel = SearchCancel::new();
        let outcome = search_cancellable_with_limits(
            root,
            "needle",
            10,
            &SearchOptions::default(),
            &cancel,
            MAX_SEARCH_TOTAL_BYTES,
            Duration::ZERO,
        )
        .unwrap();
        assert!(outcome.truncation.time_budget);
        assert!(!outcome.truncation.result_limit);
        assert!(!outcome.truncation.byte_budget);
        assert!(!outcome.truncation.scan_incomplete);
    }

    #[test]
    fn literal_match_ranges_are_capped_for_large_single_character_queries() {
        let text = "a".repeat(MAX_SEARCH_FILE_BYTES as usize);
        let options = LiteralFindOptions {
            case_sensitive: false,
            whole_word: false,
        };
        let matched = find_literal_ranges_limited(&text, "a", options, 10_000);
        assert!(matched.truncated);
        assert_eq!(matched.ranges.len(), 10_000);

        let case_sensitive = LiteralFindOptions {
            case_sensitive: true,
            whole_word: false,
        };
        let matched = find_literal_ranges_limited(&text, "a", case_sensitive, 10_000);
        assert!(matched.truncated);
        assert_eq!(matched.ranges.len(), 10_000);
    }

    #[test]
    fn search_options_share_case_and_whole_word_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("words.md"),
            "cat Category CAT _cat cat2 中文 中 文\n",
        )
        .unwrap();
        let cancel = SearchCancel::new();
        let run = |case_sensitive: bool, whole_word: bool| {
            let options = SearchOptions {
                case_sensitive,
                whole_word,
                ..SearchOptions::default()
            };
            search_cancellable_with_options(root, "cat", 10, &options, &cancel).unwrap()
        };

        let sensitive = run(true, false);
        assert_eq!(sensitive.matches.len(), 1);
        assert_eq!(sensitive.matches[0].occurrences, 3);
        assert_eq!(
            sensitive.matches[0]
                .ranges
                .iter()
                .map(|range| &"cat Category CAT _cat cat2 中文 中 文"[range.clone()])
                .collect::<Vec<_>>(),
            vec!["cat", "cat", "cat"]
        );
        let sensitive_word = run(true, true);
        assert_eq!(sensitive_word.matches[0].occurrences, 1);
        let insensitive_word = run(false, true);
        assert_eq!(insensitive_word.matches[0].occurrences, 2);
        let insensitive = run(false, false);
        assert_eq!(insensitive.matches[0].occurrences, 5);

        let cjk = SearchOptions {
            case_sensitive: true,
            whole_word: true,
            ..SearchOptions::default()
        };
        let outcome = search_cancellable_with_options(root, "中", 10, &cjk, &cancel).unwrap();
        assert_eq!(outcome.matches[0].occurrences, 1);
        let cjk_whole = SearchOptions {
            whole_word: true,
            ..SearchOptions::default()
        };
        let outcome = search_cancellable_with_options(root, "中", 10, &cjk_whole, &cancel).unwrap();
        assert_eq!(outcome.matches[0].occurrences, 1);
    }

    #[test]
    fn search_globs_are_normalized_exclude_wins_and_excluded_files_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("notes.md"), "needle\n").unwrap();
        fs::write(root.join("src/nested/a.md"), "needle\n").unwrap();
        fs::write(root.join("docs/b.md"), "needle\n").unwrap();
        fs::write(root.join("docs/skip.txt"), "needle\n").unwrap();
        let cancel = SearchCancel::new();

        let exclude_only = SearchOptions {
            exclude: vec!["docs/**".to_owned()],
            ..SearchOptions::default()
        };
        let outcome =
            search_cancellable_with_options(root, "needle", 10, &exclude_only, &cancel).unwrap();
        assert_eq!(outcome.files_searched, 2);
        assert!(
            outcome
                .matches
                .iter()
                .all(|found| !found.path.starts_with(root.join("docs")))
        );

        let include_nested = SearchOptions {
            include: vec!["*.md".to_owned()],
            ..SearchOptions::default()
        };
        let outcome =
            search_cancellable_with_options(root, "needle", 10, &include_nested, &cancel).unwrap();
        assert_eq!(outcome.files_searched, 3);
        assert!(
            outcome
                .matches
                .iter()
                .all(|found| found.path.extension().is_some_and(|ext| ext == "md"))
        );

        let include_src_exclude_nested = SearchOptions {
            include: vec!["src/**".to_owned()],
            exclude: vec!["src/nested/**".to_owned()],
            ..SearchOptions::default()
        };
        let outcome = search_cancellable_with_options(
            root,
            "needle",
            10,
            &include_src_exclude_nested,
            &cancel,
        )
        .unwrap();
        assert!(outcome.matches.is_empty());
        assert_eq!(outcome.files_searched, 0);

        let invalid = SearchOptions {
            include: vec!["[".to_owned()],
            ..SearchOptions::default()
        };
        assert_eq!(
            search_cancellable_with_options(root, "needle", 10, &invalid, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn search_filter_glob_syntax_supports_question_brackets_and_braces() {
        assert_eq!(
            parse_search_patterns("*.md, {a,b}.txt, [x,y].rs"),
            vec!["*.md", "{a,b}.txt", "[x,y].rs"]
        );
        let options = |include: &str| SearchOptions {
            include: vec![include.to_owned()],
            ..SearchOptions::default()
        };
        let question = SearchFilters::new(&options("?.md")).unwrap();
        assert!(question.matches_relative(Path::new("a.md")));
        assert!(question.matches_relative(Path::new("src/a.md")));
        assert!(!question.matches_relative(Path::new("notes.md")));

        let brackets = SearchFilters::new(&options("[ab].md")).unwrap();
        assert!(brackets.matches_relative(Path::new("a.md")));
        assert!(brackets.matches_relative(Path::new("b.md")));
        assert!(!brackets.matches_relative(Path::new("c.md")));

        let braces = SearchFilters::new(&options("{a,b}.md")).unwrap();
        assert!(braces.matches_relative(Path::new("a.md")));
        assert!(braces.matches_relative(Path::new("nested/b.md")));
        assert!(!braces.matches_relative(Path::new("c.md")));

        let scoped = SearchOptions {
            include: vec!["src/**".to_owned()],
            exclude: vec!["src/private/**".to_owned()],
            ..SearchOptions::default()
        };
        let scoped = SearchFilters::new(&scoped).unwrap();
        assert!(scoped.matches_relative(Path::new("src/a.md")));
        assert!(!scoped.matches_relative(Path::new("src/private/a.md")));
        assert!(!scoped.matches_relative(Path::new("docs/a.md")));
    }

    #[test]
    fn replace_plan_preserves_bom_crlf_and_literal_non_overlapping_matches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("bom.md");
        fs::write(&path, "\u{feff}aa aa\r\n").unwrap();
        let cancel = SearchCancel::new();
        let options = SearchOptions::default();
        let plan = plan_replace(root, "aa", "", &options, &cancel).unwrap();
        assert!(plan.is_complete());
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.occurrences, 2);
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(outcome.status.is_written());
        assert_eq!(fs::read(&path).unwrap(), "\u{feff} \r\n".as_bytes());

        let flat = root.join("flat.md");
        fs::write(&flat, "aaa").unwrap();
        let plan = plan_replace(root, "aa", "X", &options, &cancel).unwrap();
        assert_eq!(plan.occurrences, 1);
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(outcome.status.is_written());
        assert_eq!(fs::read_to_string(&flat).unwrap(), "Xa");
    }

    #[test]
    fn replace_plan_skips_mixed_eol_invalid_utf8_and_nul() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("mixed.md"), "needle\r\nneedle\n").unwrap();
        fs::write(root.join("invalid.md"), b"needle\xff\n").unwrap();
        // Do not rename this fixture to `nul.md`: Windows resolves the reserved
        // device name NUL for any extension, so writing it targets the device
        // or fails instead of creating a regular file. Only the bytes matter.
        fs::write(root.join("nul-byte.md"), b"needle\0\n").unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.files.is_empty());
        let reasons = plan
            .skipped
            .iter()
            .map(|skip| {
                (
                    skip.relative
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    skip.reason.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert!(reasons.iter().any(|(name, reason)| name == "mixed.md"
            && reason.contains("LF")
            && reason.contains("CRLF")));
        assert!(reasons.iter().any(|(name, _)| name == "invalid.md"));
        assert!(reasons.iter().any(|(name, _)| name == "nul-byte.md"));
    }

    // Windows has no equivalent of the Unix mode bits: a freshly created NTFS
    // file lacks FILE_ATTRIBUTE_READONLY, so `permissions().readonly()` is
    // false and the file is not skipped as read-only. Exercising the read-only
    // rejection therefore requires a Unix host.
    #[cfg(unix)]
    #[test]
    fn replace_plan_skips_readonly_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let readonly = root.join("readonly.md");
        fs::write(&readonly, "needle\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o444)).unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.files.is_empty());
        let reasons = plan
            .skipped
            .iter()
            .map(|skip| {
                (
                    skip.relative
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    skip.reason.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert!(
            reasons
                .iter()
                .any(|(name, reason)| name == "readonly.md" && reason.contains("只读"))
        );
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replace_plan_never_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside.md");
        fs::write(&outside, "needle\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.md")).unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(&root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.files.is_empty());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "needle\n");
    }

    #[test]
    fn replace_refuses_to_write_after_the_plan_changed_and_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("note.md");
        fs::write(&path, "needle\n").unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert_eq!(plan.files.len(), 1);
        fs::write(&path, "needle changed\n").unwrap();
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(matches!(outcome.status, ReplaceFileStatus::Skipped(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "needle changed\n");

        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        cancel.cancel();
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(!outcome.status.is_written());
        assert_eq!(fs::read_to_string(&path).unwrap(), "needle changed\n");

        let cancelled = plan_replace(root, "needle", "x", &SearchOptions::default(), &{
            let cancel = SearchCancel::new();
            cancel.cancel();
            cancel
        })
        .unwrap();
        assert!(cancelled.cancelled);
        assert!(!cancelled.is_complete());
        assert_eq!(fs::read_to_string(&path).unwrap(), "needle changed\n");
    }

    #[test]
    fn replace_only_accepts_planned_paths_inside_the_canonical_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let inside = root.join("inside.md");
        fs::write(&inside, "needle\n").unwrap();
        let outside = dir.path().join("outside.md");
        fs::write(&outside, "needle\n").unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(&root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        let mut forged = plan.clone();
        forged.files[0].path = outside.canonicalize().unwrap();
        let outcome = apply_replace_file(&forged, &forged.files[0], &cancel);
        assert!(matches!(outcome.status, ReplaceFileStatus::Skipped(_)));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "needle\n");
        assert_eq!(fs::read_to_string(&inside).unwrap(), "needle\n");
    }

    #[test]
    fn workspace_walk_stops_when_cancelled_mid_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for index in 0..100 {
            fs::write(root.join(format!("note-{index}.md")), "needle\n").unwrap();
        }
        let cancel = SearchCancel::new();
        let cancel_from_callback = cancel.clone();
        let mut seen = 0usize;
        let outcome = walk_workspace(
            root,
            ScanFiles::DocumentsOnly,
            &cancel,
            MAX_SCAN_ENTRIES,
            false,
            |_entry, _metadata| {
                seen += 1;
                if seen == 1 {
                    cancel_from_callback.cancel();
                }
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(seen, 1);
        assert!(!outcome.truncated(), "cancellation is not truncation");
    }

    #[test]
    fn oversized_search_query_is_reported_without_a_full_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("note.md"), "needle\n").unwrap();
        let query = "x".repeat(MAX_LITERAL_QUERY_CHARS + 1);
        let cancel = SearchCancel::new();
        let outcome =
            search_cancellable_with_options(root, &query, 10, &SearchOptions::default(), &cancel)
                .unwrap();
        assert!(outcome.query_too_long);
        assert!(!outcome.is_truncated());
        assert!(outcome.matches.is_empty());
        assert_eq!(
            plan_replace(root, &query, "y", &SearchOptions::default(), &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn case_sensitive_whole_word_caps_count_only_whole_word_matches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("words.md");
        fs::write(&path, format!("cat {}cat\n", "category ".repeat(5_000))).unwrap();
        let options = SearchOptions {
            case_sensitive: true,
            whole_word: true,
            ..SearchOptions::default()
        };
        let cancel = SearchCancel::new();
        let outcome = search_cancellable_with_options(root, "cat", 10, &options, &cancel).unwrap();
        assert!(!outcome.is_truncated());
        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(outcome.matches[0].occurrences, 2);

        let plan = plan_replace(root, "cat", "X", &options, &cancel).unwrap();
        assert!(plan.is_complete());
        assert_eq!(plan.occurrences, 2);
        assert_eq!(plan.files.len(), 1);
    }

    #[test]
    fn replace_uses_the_kmp_fallback_match_start_not_the_failed_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("fallback.md");
        fs::write(&path, "xaaab").unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "aab", "X", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.is_complete());
        assert_eq!(plan.occurrences, 1);
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(outcome.status.is_written());
        assert_eq!(fs::read_to_string(&path).unwrap(), "xaX");
    }

    #[test]
    fn replace_whole_word_caps_count_only_whole_word_matches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("words.md");
        fs::write(
            &path,
            format!("cat {}cat\n", "category ".repeat(MAX_SEARCH_RESULTS)),
        )
        .unwrap();
        let cancel = SearchCancel::new();
        let options = SearchOptions {
            whole_word: true,
            ..SearchOptions::default()
        };
        let plan = plan_replace(root, "cat", "X", &options, &cancel).unwrap();
        assert!(plan.is_complete());
        assert_eq!(plan.occurrences, 2);
        assert_eq!(plan.files.len(), 1);
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(outcome.status.is_written());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("X category "));
        assert!(text.ends_with("X\n"));
    }

    #[test]
    fn replace_plan_refuses_more_matches_than_the_result_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("many.md");
        fs::write(&path, "a ".repeat(MAX_SEARCH_RESULTS + 1)).unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "a", "b", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.truncated);
        assert!(!plan.is_complete());
        assert!(plan.files.is_empty());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "a ".repeat(MAX_SEARCH_RESULTS + 1)
        );
    }

    #[test]
    fn apply_replace_file_rejects_incomplete_or_foreign_plans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("note.md");
        fs::write(&path, "needle\n").unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert_eq!(plan.files.len(), 1);

        let mut incomplete = plan.clone();
        incomplete.truncated = true;
        let outcome = apply_replace_file(&incomplete, &incomplete.files[0], &cancel);
        assert!(matches!(outcome.status, ReplaceFileStatus::Skipped(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "needle\n");

        let mut foreign = plan.clone();
        let file = foreign.files[0].clone();
        foreign.files.clear();
        let outcome = apply_replace_file(&foreign, &file, &cancel);
        assert!(matches!(outcome.status, ReplaceFileStatus::Skipped(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "needle\n");
    }

    #[test]
    fn literal_matching_cancels_promptly_and_rejects_oversized_queries() {
        let cancel = SearchCancel::new();
        cancel.cancel();
        let option = LiteralFindOptions {
            case_sensitive: false,
            whole_word: false,
        };
        let text = "a".repeat(4 * 1024 * 1024);
        let outcome = find_literal_ranges_cancellable(
            &text,
            "a",
            option,
            10,
            &cancel,
            Instant::now() + SEARCH_TIME_BUDGET,
        );
        assert!(outcome.cancelled);
        assert!(outcome.ranges.is_empty());

        let long_query = "x".repeat(MAX_LITERAL_QUERY_CHARS + 1);
        let outcome = find_literal_ranges_limited("abc", &long_query, option, 10);
        assert!(outcome.truncated);
        assert!(outcome.ranges.is_empty());
    }

    #[test]
    fn replace_plan_skips_oversized_files_and_execution_rejects_non_regular_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let oversized = root.join("big.md");
        let mut file = fs::File::create(&oversized).unwrap();
        file.write_all(b"needle\n").unwrap();
        file.set_len(MAX_SEARCH_FILE_BYTES + 1).unwrap();
        let folder = root.join("folder.md");
        fs::create_dir_all(&folder).unwrap();

        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.files.is_empty());
        assert!(plan.skipped.iter().any(|skip| {
            skip.relative.file_name() == Some(OsStr::new("big.md"))
                && skip.reason.contains("32 MiB")
        }));

        let root = root.canonicalize().unwrap();
        let forged = ReplacePlan {
            root: root.clone(),
            query: "needle".to_owned(),
            replacement: "x".to_owned(),
            options: SearchOptions::default(),
            files: vec![ReplacePlanFile {
                path: folder.canonicalize().unwrap(),
                relative: PathBuf::from("folder.md"),
                occurrences: 1,
                fingerprint: [0; 32],
            }],
            skipped: Vec::new(),
            cancelled: false,
            truncated: false,
            timed_out: false,
            files_searched: 0,
            occurrences: 1,
        };
        let outcome = apply_replace_file(&forged, &forged.files[0], &cancel);
        assert!(matches!(outcome.status, ReplaceFileStatus::Skipped(_)));
    }

    #[test]
    fn replace_plan_lists_oversized_files_and_still_replaces_readable_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("normal.md"), "needle\n").unwrap();
        let mut big = fs::File::create(root.join("big.md")).unwrap();
        big.write_all(b"needle\n").unwrap();
        big.set_len(MAX_SEARCH_FILE_BYTES + 1).unwrap();

        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert!(plan.is_complete());
        assert_eq!(plan.files.len(), 1);
        assert!(plan.skipped.iter().any(|skip| {
            skip.relative.file_name() == Some(OsStr::new("big.md"))
                && skip.reason.contains("32 MiB")
        }));
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(outcome.status.is_written());
        assert_eq!(fs::read_to_string(root.join("normal.md")).unwrap(), "x\n");
        assert_eq!(
            fs::metadata(root.join("big.md")).unwrap().len(),
            MAX_SEARCH_FILE_BYTES + 1
        );
    }

    #[test]
    fn replace_plan_oversized_file_does_not_consume_the_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a-normal.md"), "needle\n").unwrap();
        let mut big = fs::File::create(root.join("b-big.md")).unwrap();
        big.write_all(b"needle\n").unwrap();
        big.set_len(40 * 1024 * 1024).unwrap();
        let cancel = SearchCancel::new();

        // A budget smaller than the oversized file: the skip check must run
        // before the budget check, so the normal file is still planned.
        let plan = plan_replace_with_limits(
            root,
            "needle",
            "x",
            &SearchOptions::default(),
            &cancel,
            8 * 1024 * 1024,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(!plan.truncated, "an oversized skip is not batch truncation");
        assert_eq!(plan.files.len(), 1);
        assert_eq!(
            plan.files[0].relative.file_name(),
            Some(OsStr::new("a-normal.md"))
        );
        assert!(plan.skipped.iter().any(|skip| {
            skip.relative.file_name() == Some(OsStr::new("b-big.md"))
                && skip.reason.contains("32 MiB")
        }));
    }

    #[test]
    fn replace_plan_refuses_a_budget_truncated_last_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.md"), "needle\n").unwrap();
        fs::write(root.join("z.md"), "needle tail\n").unwrap();
        let cancel = SearchCancel::new();
        let options = SearchOptions::default();
        let first_bytes = fs::metadata(root.join("a.md")).unwrap().len();
        let last_bytes = fs::metadata(root.join("z.md")).unwrap().len();

        let plan = plan_replace_with_limits(
            root,
            "needle",
            "x",
            &options,
            &cancel,
            first_bytes + last_bytes - 1,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(plan.truncated);
        assert!(!plan.is_complete());
        assert_eq!(plan.files.len(), 1);
        // An incomplete plan must never write, even though the first file's
        // matches were planned.
        let outcome = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(matches!(outcome.status, ReplaceFileStatus::Skipped(_)));
        assert_eq!(fs::read_to_string(root.join("a.md")).unwrap(), "needle\n");
        assert_eq!(
            fs::read_to_string(root.join("z.md")).unwrap(),
            "needle tail\n"
        );
    }

    #[test]
    fn replace_rejects_an_opened_document_that_differs_from_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let planned = root.join("note.md");
        let other = root.join("other.md");
        fs::write(&planned, "needle\n").unwrap();
        fs::write(&other, "needle\n").unwrap();

        let (document, _) = Document::open(&other).unwrap();
        assert!(validate_opened_replace_target(&root, &planned, &document).is_err());
        assert!(validate_opened_replace_target(&root, &other, &document).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn replace_rejects_a_target_swapped_to_a_symlink_after_open() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let planned = root.join("note.md");
        fs::write(&planned, "needle\n").unwrap();
        let inside = root.join("inside.md");
        fs::write(&inside, "needle\n").unwrap();
        let inside_link = root.join("inside-link.md");
        symlink(&inside, &inside_link).unwrap();

        // `Document::open` resolves the link to a different canonical path;
        // writing through it would bypass the planned file.
        let (document, _) = Document::open(&inside_link).unwrap();
        assert_eq!(document.path, inside);
        assert!(validate_opened_replace_target(&root, &planned, &document).is_err());

        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("secret.md");
        fs::write(&outside, "needle\n").unwrap();
        let outside_link = root.join("outside-link.md");
        symlink(&outside, &outside_link).unwrap();
        let (document, _) = Document::open(&outside_link).unwrap();
        assert!(!document.path.starts_with(&root));
        assert!(validate_opened_replace_target(&root, &outside_link, &document).is_err());
    }

    #[test]
    fn replace_executes_once_and_a_stale_plan_reports_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("note.md");
        fs::write(&path, "needle needle\n").unwrap();
        let cancel = SearchCancel::new();
        let plan = plan_replace(root, "needle", "x", &SearchOptions::default(), &cancel).unwrap();
        assert_eq!(plan.occurrences, 2);
        let first = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(first.status.is_written());
        assert_eq!(fs::read_to_string(&path).unwrap(), "x x\n");
        let second = apply_replace_file(&plan, &plan.files[0], &cancel);
        assert!(matches!(second.status, ReplaceFileStatus::Skipped(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "x x\n");
    }

    #[test]
    fn session_restore_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("recovery");
        let mut session = Session {
            workspace: Some(PathBuf::from("/tmp/我的工作区")),
            tabs: vec![
                SessionTab::path_only(PathBuf::from("/tmp/b.md")),
                SessionTab::path_only(PathBuf::from("/tmp/a.md")),
            ],
            active_tab: Some(1),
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
    fn session_round_trip_preserves_tab_and_window_state() {
        let empty_snapshot = Session::default();
        assert_eq!(
            decode_session(&encode_session(&empty_snapshot).unwrap()).unwrap(),
            empty_snapshot
        );

        let populated = Session {
            workspace: Some(PathBuf::from("/tmp/workspace")),
            tabs: vec![
                SessionTab {
                    path: PathBuf::from("/tmp/workspace/a.md"),
                    mode: SessionMode::Rich,
                    content_sha256: [7; 32],
                    selection: Some(SessionSelection {
                        anchor_byte: 3,
                        cursor_byte: 11,
                    }),
                    editor_viewport: Some(SessionViewport {
                        source_line: 4,
                        intra_row: 0.25,
                    }),
                    reader_viewport: None,
                    folded_headings: vec![2, 9],
                    bookmarks: vec![1, 5],
                },
                SessionTab {
                    path: PathBuf::from("/tmp/workspace/b.md"),
                    mode: SessionMode::Reading,
                    content_sha256: [9; 32],
                    selection: None,
                    editor_viewport: None,
                    reader_viewport: Some(SessionViewport {
                        source_line: 17,
                        intra_row: 0.5,
                    }),
                    folded_headings: Vec::new(),
                    bookmarks: vec![3],
                },
            ],
            active_tab: Some(1),
            recent_files: vec![PathBuf::from("/tmp/workspace/a.md")],
            focus_mode: true,
            typewriter_mode: true,
            sidebar_visible: false,
            sidebar_width: Some(204.5),
            window: Some(SessionWindow {
                state: SessionWindowState::Maximized,
                x: 12.0,
                y: 34.0,
                width: 1280.0,
                height: 800.0,
            }),
            window_display_uuid: Some([5; 16]),
        };
        assert_eq!(
            decode_session(&encode_session(&populated).unwrap()).unwrap(),
            populated
        );
    }

    #[test]
    fn session_rejects_oversized_lists_paths_and_trailing_data() {
        let mut too_many = SESSION_MAGIC.to_vec();
        push_optional_path(&mut too_many, None).unwrap();
        too_many.extend_from_slice(&((MAX_SESSION_OPEN_FILES as u32) + 1).to_le_bytes());
        assert!(decode_session(&too_many).is_err());

        let mut too_long = SESSION_MAGIC.to_vec();
        push_optional_path(&mut too_long, None).unwrap();
        too_long.extend_from_slice(&1u32.to_le_bytes());
        too_long.extend_from_slice(&((MAX_STORED_PATH_BYTES as u32) + 1).to_le_bytes());
        assert!(decode_session(&too_long).is_err());

        let mut trailing = encode_session(&Session::default()).unwrap();
        trailing.push(0);
        assert!(decode_session(&trailing).is_err());
    }

    #[test]
    fn session_rejects_invalid_modes_active_bounds_and_increasing_lists() {
        fn raw_session(
            mode: u8,
            active_present: bool,
            active: u32,
            folds: &[u32],
            bookmarks: &[u32],
        ) -> Vec<u8> {
            let mut bytes = SESSION_MAGIC.to_vec();
            push_optional_path(&mut bytes, None).unwrap();
            bytes.extend_from_slice(&1u32.to_le_bytes());
            push_path(&mut bytes, Path::new("/tmp/a.md")).unwrap();
            bytes.push(mode);
            bytes.extend_from_slice(&[0; 32]);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 16]);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 8]);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 8]);
            bytes.extend_from_slice(&(folds.len() as u32).to_le_bytes());
            for line in folds {
                bytes.extend_from_slice(&line.to_le_bytes());
            }
            bytes.extend_from_slice(&(bookmarks.len() as u32).to_le_bytes());
            for line in bookmarks {
                bytes.extend_from_slice(&line.to_le_bytes());
            }
            bytes.push(u8::from(active_present));
            bytes.extend_from_slice(&active.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.push(0);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 4]);
            bytes.push(0);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 16]);
            bytes.push(0);
            bytes.extend_from_slice(&[0; 16]);
            bytes
        }

        assert!(decode_session(&raw_session(0, true, 0, &[], &[])).is_ok());
        assert!(decode_session(&raw_session(3, true, 0, &[], &[])).is_err());
        assert!(decode_session(&raw_session(0, true, 1, &[], &[])).is_err());
        assert!(decode_session(&raw_session(0, false, 9, &[], &[])).is_err());
        assert!(decode_session(&raw_session(0, false, 0, &[], &[])).is_ok());
        assert!(decode_session(&raw_session(0, true, 0, &[2, 1], &[])).is_err());
        assert!(decode_session(&raw_session(0, true, 0, &[1, 1], &[])).is_err());
        assert!(decode_session(&raw_session(0, true, 0, &[], &[0])).is_err());
        assert!(decode_session(&raw_session(0, true, 0, &[], &[1, 2])).is_ok());
    }

    #[test]
    fn recovery_write_is_not_blocked_by_the_session_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let store = StateStore::at(&data);
        // Hold the session domain lock the way a slow 2 s session write does.
        // Recovery uses its own lock, so the bounded shutdown write must still
        // succeed without waiting for the session budget to expire.
        let _session_guard = lock_state(&SESSION_WRITE_LOCK);
        let recovery = Recovery {
            workspace: None,
            active: None,
            documents: vec![RecoveryDocument {
                path: None,
                text: "unsaved draft".into(),
                format: Format::default(),
            }],
        };
        store
            .write_recovery_best_effort(&recovery, Duration::from_millis(10))
            .expect("recovery has an independent domain lock");
        assert_eq!(read_recovery_in(&data).unwrap(), Some(recovery));
        store
            .clear_recovery_best_effort(Duration::from_millis(10))
            .expect("recovery clear is not blocked by the session lock");
        assert_eq!(read_recovery_in(&data).unwrap(), None);
    }

    #[test]
    fn session_retired_versions_are_backed_up_at_startup_and_replaced_by_v4() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let session_path = data.join(SESSION_FILE);
        let store = StateStore::at(&data);
        let retired = [SESSION_FORMAT_PREFIX, &[3], b"retired payload"].concat();
        fs::write(&session_path, &retired).unwrap();

        let SessionStartup::Retired { path } = store.read_session_for_startup().unwrap() else {
            panic!("a retired session must restore an empty workspace");
        };
        assert_eq!(fs::read(&path).unwrap(), retired);
        let retired_backups = || {
            fs::read_dir(&data)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| name.starts_with("session.recover.preserved-v3-"))
                })
                .collect::<Vec<_>>()
        };
        let backups = retired_backups();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), retired);
        assert!(!session_path.exists());

        store.write_session(&Session::default()).unwrap();
        assert!(fs::read(&session_path).unwrap().starts_with(SESSION_MAGIC));

        // A write also retires an old file if startup did not consume it.
        fs::write(&session_path, &retired).unwrap();
        store.write_session(&Session::default()).unwrap();
        assert_eq!(retired_backups().len(), 2);
        assert!(store.read_session().unwrap().is_some());
    }

    #[test]
    fn future_session_versions_are_rejected_and_preserved_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let session_path = data.join(SESSION_FILE);
        let store = StateStore::at(&data);
        let future = [
            SESSION_FORMAT_PREFIX,
            &[SESSION_VERSION + 1],
            b"future payload",
        ]
        .concat();

        assert_eq!(
            decode_session(&future).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "decode_session only accepts the exact v4 magic"
        );
        fs::write(&session_path, &future).unwrap();
        let error = store.read_session_for_startup().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(&session_path).unwrap(), future);

        let error = store.write_session(&Session::default()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(&session_path).unwrap(), future);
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
    fn session_rejects_invalid_sidebar_width_and_window_payloads() {
        let base = encode_session(&Session::default()).unwrap();
        // flags, sidebar-present, width, window-present
        let flags_start = SESSION_MAGIC.len() + 5 + 4 + 5 + 4;
        let mut missing_width = base.clone();
        missing_width[flags_start + 1] = 1;
        assert!(decode_session(&missing_width).is_err());

        let mut non_finite = base.clone();
        non_finite[flags_start + 1] = 1;
        non_finite[flags_start + 2..flags_start + 6].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode_session(&non_finite).is_err());

        let window_start = base.len() - (1 + 1 + 16 + 17);
        let mut windowed = base.clone();
        windowed[window_start] = 1;
        windowed[window_start + 1] = 0;
        for (index, value) in [10f32, 20., 0., 600.].into_iter().enumerate() {
            windowed[window_start + 2 + index * 4..window_start + 6 + index * 4]
                .copy_from_slice(&value.to_le_bytes());
        }
        assert!(decode_session(&windowed).is_err(), "zero width is invalid");

        let mut bad_state = base;
        bad_state[window_start] = 1;
        bad_state[window_start + 1] = 2;
        assert!(decode_session(&bad_state).is_err());
    }

    #[test]
    fn session_lists_are_truncated_on_write() {
        let tabs = (0..=MAX_SESSION_OPEN_FILES)
            .map(|index| SessionTab::path_only(PathBuf::from(format!("/tmp/open-{index}.md"))))
            .collect::<Vec<_>>();
        let recents = (0..=MAX_SESSION_RECENT)
            .map(|index| PathBuf::from(format!("/tmp/recent-{index}.md")))
            .collect::<Vec<_>>();
        let mut tab = SessionTab::path_only(PathBuf::from("/tmp/open-0.md"));
        tab.folded_headings = (0..=SESSION_FOLD_LIMIT as u32).rev().collect();
        tab.folded_headings.push(0);
        tab.bookmarks = (0..=SESSION_FOLD_LIMIT as u32)
            .map(|line| line + 1)
            .collect();
        let session = Session {
            tabs: std::iter::once(tab)
                .chain(tabs.into_iter().skip(1))
                .collect(),
            active_tab: Some(MAX_SESSION_OPEN_FILES),
            recent_files: recents,
            ..Session::default()
        };

        let bytes = encode_session(&session).unwrap();
        let decoded = decode_session(&bytes).unwrap();
        assert_eq!(decoded.tabs.len(), MAX_SESSION_OPEN_FILES);
        assert_eq!(decoded.active_tab, None);
        assert_eq!(decoded.recent_files.len(), MAX_SESSION_RECENT);
        assert_eq!(decoded.recent_files[0], PathBuf::from("/tmp/recent-0.md"));
        assert_eq!(
            decoded.tabs[0].folded_headings.len(),
            SESSION_FOLD_LIMIT,
            "folds are sorted, deduplicated and truncated"
        );
        assert_eq!(decoded.tabs[0].folded_headings[0], 0);
        assert_eq!(
            decoded.tabs[0].bookmarks.len(),
            SESSION_FOLD_LIMIT,
            "bookmarks are truncated on write"
        );
    }

    #[test]
    fn window_clamp_handles_invalid_offscreen_small_and_large_geometry() {
        let display = SessionWindow {
            state: SessionWindowState::Windowed,
            x: 0.,
            y: 0.,
            width: 1920.,
            height: 1080.,
        };
        let default = clamp_session_window(None, Some(display));
        assert_eq!(default.width, 1080.);
        assert_eq!(default.height, 720.);
        assert!(default.x > 0. && default.y > 0.);

        for invalid in [
            SessionWindow {
                state: SessionWindowState::Windowed,
                x: f32::NAN,
                y: 20.,
                width: 800.,
                height: 600.,
            },
            SessionWindow {
                state: SessionWindowState::Maximized,
                x: 10.,
                y: f32::INFINITY,
                width: 800.,
                height: 600.,
            },
            SessionWindow {
                state: SessionWindowState::Windowed,
                x: 10.,
                y: 10.,
                width: 0.,
                height: 600.,
            },
        ] {
            let clamped = clamp_session_window(Some(invalid), Some(display));
            assert!(clamped.x.is_finite() && clamped.y.is_finite());
            assert!(clamped.width >= MIN_WINDOW_WIDTH && clamped.height >= MIN_WINDOW_HEIGHT);
        }

        let offscreen = clamp_session_window(
            Some(SessionWindow {
                state: SessionWindowState::Windowed,
                x: 20_000.,
                y: 20_000.,
                width: 800.,
                height: 600.,
            }),
            Some(display),
        );
        assert!(offscreen.x >= 0. && offscreen.x + offscreen.width <= display.width);
        assert!(offscreen.y >= 0. && offscreen.y + offscreen.height <= display.height);

        let too_small = clamp_session_window(
            Some(SessionWindow {
                state: SessionWindowState::Windowed,
                x: 100.,
                y: 100.,
                width: 40.,
                height: 20.,
            }),
            Some(display),
        );
        assert_eq!(too_small.width, MIN_WINDOW_WIDTH);
        assert_eq!(too_small.height, MIN_WINDOW_HEIGHT);

        let too_large = clamp_session_window(
            Some(SessionWindow {
                state: SessionWindowState::Windowed,
                x: 0.,
                y: 0.,
                width: 100_000.,
                height: 100_000.,
            }),
            Some(display),
        );
        assert!(too_large.width <= display.width && too_large.height <= display.height);

        let maximized = clamp_session_window(
            Some(SessionWindow {
                state: SessionWindowState::Maximized,
                x: 50.,
                y: 50.,
                width: 1280.,
                height: 800.,
            }),
            Some(display),
        );
        assert_eq!(maximized.state, SessionWindowState::Maximized);
        assert_eq!(maximized.width, 1280.);
    }

    fn display(x: f32, y: f32, width: f32, height: f32) -> SessionWindow {
        SessionWindow {
            state: SessionWindowState::Windowed,
            x,
            y,
            width,
            height,
        }
    }

    fn window(x: f32, y: f32, width: f32, height: f32) -> SessionWindow {
        display(x, y, width, height)
    }

    #[test]
    fn window_clamp_selects_the_display_that_contains_the_saved_center() {
        let primary = display(0., 0., 1920., 1080.);
        let left = display(-2560., 0., 2560., 1440.);
        let right = display(1920., 0., 2560., 1440.);
        let displays = [primary, left, right];

        let on_left = window(-1500., 200., 900., 700.);
        let chosen = session_window_display(Some(on_left), &displays, Some(primary)).unwrap();
        assert_eq!(
            chosen.x, -2560.,
            "the negative-origin secondary display wins"
        );
        let clamped = clamp_session_window_to_displays(Some(on_left), &displays, Some(primary));
        assert_eq!(clamped.x, -1500.);
        assert_eq!(clamped.y, 200.);
        assert!(clamped.x + clamped.width <= left.x + left.width);

        let straddling = window(1850., 100., 800., 600.);
        let clamped = clamp_session_window_to_displays(Some(straddling), &displays, Some(primary));
        assert_eq!(
            clamped.x, 1920.,
            "a window whose center is on the right display is clamped there"
        );

        let offscreen = window(50_000., 50_000., 800., 600.);
        let clamped = clamp_session_window_to_displays(Some(offscreen), &displays, Some(primary));
        assert!(clamped.x >= 0. && clamped.x + clamped.width <= primary.width);
        assert!(clamped.y >= 0. && clamped.y + clamped.height <= primary.height);
    }

    #[test]
    fn resolve_window_display_prefers_uuid_then_geometry_then_primary() {
        let primary = SessionDisplay {
            id: 1,
            uuid: Some([1; 16]),
            bounds: display(0., 0., 1920., 1080.),
        };
        // macOS screen-local bounds can overlap; UUID must win over geometry.
        let secondary = SessionDisplay {
            id: 2,
            uuid: Some([2; 16]),
            bounds: display(0., 0., 2560., 1440.),
        };
        let local = window(300., 200., 900., 700.);
        let resolved = resolve_session_window_display(
            Some(local),
            Some([2; 16]),
            &[primary, secondary],
            Some(1),
        );
        assert_eq!(resolved.display_id, Some(2));
        assert_eq!(resolved.display_uuid, Some([2; 16]));
        assert_eq!(
            (
                resolved.window.x,
                resolved.window.y,
                resolved.window.width,
                resolved.window.height
            ),
            (300., 200., 900., 700.),
            "the secondary display's local bounds are authoritative"
        );

        let resolved =
            resolve_session_window_display(Some(local), None, &[primary, secondary], Some(1));
        assert_eq!(
            resolved.display_id,
            Some(1),
            "without a UUID both displays contain the center; primary wins"
        );

        let left = SessionDisplay {
            id: 3,
            uuid: Some([3; 16]),
            bounds: display(-2560., 0., 2560., 1440.),
        };
        let on_left = window(-1500., 200., 900., 700.);
        let resolved = resolve_session_window_display(
            Some(on_left),
            None,
            &[primary, secondary, left],
            Some(1),
        );
        assert_eq!(resolved.display_id, Some(3));
        assert_eq!(resolved.window.x, -1500.);

        let orphan = resolve_session_window_display(
            Some(window(10., 10., 800., 600.)),
            Some([9; 16]),
            &[],
            None,
        );
        assert_eq!(orphan.display_id, None);
        assert_eq!(orphan.display_uuid, None);
        assert!(orphan.window.x.is_finite());
    }

    #[test]
    fn merge_window_bounds_keeps_the_restore_geometry_while_maximized() {
        let windowed = window(120., 80., 900., 650.);
        let maximized_frame = window(0., 0., 1920., 1080.);
        let (last, session) = merge_observed_window_bounds(None, true, maximized_frame);
        assert_eq!(last, None);
        assert_eq!(session.state, SessionWindowState::Maximized);
        assert_eq!(
            (session.x, session.y, session.width, session.height),
            (420., 180., 1080., 720.),
            "without a prior windowed frame a centered default restore size is synthesized"
        );

        let (last, session) = merge_observed_window_bounds(Some(windowed), true, maximized_frame);
        assert_eq!(last, Some(windowed));
        assert_eq!(session.state, SessionWindowState::Maximized);
        assert_eq!(
            (session.x, session.y, session.width, session.height),
            (120., 80., 900., 650.),
            "macOS/X11 maximized frames must not replace restore bounds"
        );

        let restored = window(100., 90., 880., 620.);
        let (last, session) = merge_observed_window_bounds(Some(windowed), false, restored);
        assert_eq!(last, Some(restored));
        assert_eq!(session, restored);

        // Unmaximizing after startup restores a previous maximized session
        // updates the restore bounds to the new ordinary frame.
        let later = window(40., 30., 700., 500.);
        let (last, session) = merge_observed_window_bounds(last, false, later);
        assert_eq!(last, Some(later));
        assert_eq!(session.state, SessionWindowState::Windowed);
    }

    #[test]
    fn oversized_sessions_are_trimmed_to_the_read_limit_and_stay_readable() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        // Windows stores UTF-16LE path bytes, so keep each string below the
        // 64 KiB byte limit on both path encodings.
        let path_len = if cfg!(windows) { 32_700 } else { 65_000 };
        let tab_path = |index: usize| PathBuf::from(format!("{}{index}", "a".repeat(path_len)));
        let tabs = (0..MAX_SESSION_OPEN_FILES)
            .map(|index| SessionTab {
                path: tab_path(index),
                mode: SessionMode::Rich,
                content_sha256: [1; 32],
                selection: None,
                editor_viewport: None,
                reader_viewport: None,
                folded_headings: (0..SESSION_FOLD_LIMIT as u32).collect(),
                bookmarks: (1..=SESSION_FOLD_LIMIT as u32).collect(),
            })
            .collect::<Vec<_>>();
        let recent_files = (0..MAX_SESSION_RECENT)
            .map(|_| tab_path(0))
            .collect::<Vec<_>>();
        let session = Session {
            tabs,
            active_tab: Some(MAX_SESSION_OPEN_FILES - 1),
            recent_files,
            ..Session::default()
        };
        assert!(
            encode_session(&session).unwrap().len() > MAX_SESSION_BYTES,
            "the fixture must exceed the read limit"
        );

        write_session_in(&data, &session).unwrap();
        let bytes = fs::read(data.join(SESSION_FILE)).unwrap();
        assert!(
            bytes.len() <= MAX_SESSION_BYTES,
            "writer must not produce a file it cannot read"
        );
        let restored = read_session_in(&data).unwrap().unwrap();
        assert!(!restored.tabs.is_empty());
        assert_eq!(
            restored.tabs.len(),
            MAX_SESSION_OPEN_FILES,
            "trimming recents is sufficient; tab state must not be dropped"
        );
        assert!(
            restored.recent_files.len() < MAX_SESSION_RECENT,
            "recent entries are trimmed before tabs"
        );
        let active = restored
            .active_tab
            .map(|index| restored.tabs[index].path.clone())
            .expect("the active tab is preserved by the budget trimming");
        assert_eq!(active, tab_path(MAX_SESSION_OPEN_FILES - 1));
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
            tabs: vec![SessionTab::path_only(PathBuf::from(
                "/tmp/workspace/note.md",
            ))],
            active_tab: Some(0),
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

        let mut session = Session {
            workspace: Some(root.clone()),
            ..Default::default()
        };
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
        assert_eq!(restored.active_tab, Some(1));
        assert_eq!(restored.tabs[1].path, reference);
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

        let mut session = Session {
            workspace: Some(PathBuf::from("/workspace")),
            ..Default::default()
        };
        update_session_files(&mut session, std::slice::from_ref(&unsaved), Some(&unsaved));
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
        rename_entry_with_assets(
            root,
            Path::new("notes/新笔记.md"),
            Path::new("drafts/2026/已移动.md"),
        )
        .unwrap();
        assert!(!root.join("notes/新笔记.md").exists());
        assert!(root.join("drafts/2026/已移动.md").is_file());

        rename_entry_with_assets(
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
            rename_entry_with_assets(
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
        assert!(rename_entry_with_assets(root, Path::new("linked"), Path::new("moved")).is_err());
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
        // Production writes through tempfile::NamedTempFile::new_in, which
        // creates a random `.tmpXXXXXX` prefix and renames it into place. A
        // successful write must leave no partially written temporary file in
        // the state directory.
        let temporary_residue: Vec<String> = fs::read_dir(&data)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".tmp"))
            .collect();
        assert!(
            temporary_residue.is_empty(),
            "atomic recovery write left temporary files: {temporary_residue:?}"
        );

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
            tabs: vec![SessionTab::path_only(PathBuf::from(
                "/tmp/owned-workspace/a.md",
            ))],
            active_tab: Some(0),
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
    fn clear_session_keeps_unknown_versions_and_backs_up_known_or_malformed_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        ensure_data_dir(&data).unwrap();
        let path = data.join(SESSION_FILE);

        let preserved_contains = |bytes: &[u8]| {
            fs::read_dir(&data)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("session.recover.preserved-")
                })
                .any(|entry| fs::read(entry.path()).is_ok_and(|saved| saved == bytes))
        };

        let current = encode_session(&Session::default()).unwrap();
        fs::write(&path, &current).unwrap();
        clear_session_in(&data).unwrap();
        assert!(!path.exists(), "the current layout should be cleared");
        assert!(
            preserved_contains(&current),
            "the opt-out path must back the cleared layout up first"
        );

        // A missing or incomplete version marker is malformed, not a format
        // owned by a newer build. Clearing it preserves the previous opt-out
        // behavior without destroying the bytes.
        let malformed = [
            SESSION_FORMAT_PREFIX.to_vec(),
            SESSION_FORMAT_PREFIX[..SESSION_FORMAT_PREFIX.len() - 1].to_vec(),
            b"foreign session data".to_vec(),
        ];
        for existing in malformed {
            fs::write(&path, &existing).unwrap();
            clear_session_in(&data).unwrap();
            assert!(
                !path.exists(),
                "a malformed layout should be cleared after backup"
            );
            assert!(
                preserved_contains(&existing),
                "a malformed layout must be backed up before removal"
            );
        }

        // Retired layouts are removed on an explicit opt-out, but their bytes
        // remain recoverable under a preserved name.
        for version in [0, 1, 2, 3] {
            let existing = [SESSION_FORMAT_PREFIX, &[version], b"retired payload"].concat();
            fs::write(&path, &existing).unwrap();
            clear_session_in(&data).unwrap();
            assert!(
                !path.exists(),
                "retired version {version} should be cleared"
            );
            assert!(
                preserved_contains(&existing),
                "retired version {version} must be backed up first"
            );
        }
        for version in [SESSION_VERSION + 1, u8::MAX] {
            let existing = [SESSION_FORMAT_PREFIX, &[version], b"future payload"].concat();
            fs::write(&path, &existing).unwrap();
            clear_session_in(&data).unwrap();
            assert_eq!(
                fs::read(&path).unwrap(),
                existing,
                "future version {version} must remain byte-exact"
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
            tabs: vec![SessionTab::path_only(PathBuf::from("/tmp/workspace/a.md"))],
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
            tabs: vec![SessionTab {
                path: old_root.join("a.md"),
                mode: SessionMode::Rich,
                content_sha256: [1; 32],
                selection: Some(SessionSelection {
                    anchor_byte: 0,
                    cursor_byte: 1,
                }),
                editor_viewport: Some(SessionViewport {
                    source_line: 2,
                    intra_row: 0.5,
                }),
                reader_viewport: None,
                folded_headings: vec![1],
                bookmarks: vec![2],
            }],
            active_tab: Some(0),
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
        assert_eq!(
            session.tabs[0].path,
            new_root.join("a.md"),
            "open tab paths follow a workspace move"
        );
        assert_eq!(session.tabs[0].folded_headings, vec![1]);
        assert_eq!(session.tabs[0].bookmarks, vec![2]);
        assert_eq!(session.active_tab, Some(0));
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
            rename_entry_with_assets(&root, Path::new("notes/archive"), Path::new("moved"))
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
            rename_entry_with_assets(&root, Path::new("archive"), Path::new("archive/nested/new"))
                .is_err()
        );
        assert!(
            !root.join("archive/nested").exists(),
            "a rejected self-move must not create destination parents"
        );
    }

    fn note_with_asset(root: &Path, relative: &str) -> (PathBuf, String) {
        let note = root.join(relative);
        fs::write(&note, "# Note\n").unwrap();
        let link = crate::assets::import_bytes(&note, b"image-bytes", "png").unwrap();
        let content = format!("# Note\n\n{link}\n");
        fs::write(&note, &content).unwrap();
        (note, content)
    }

    fn only_file(directory: &Path) -> PathBuf {
        fs::read_dir(directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }

    #[test]
    fn renaming_a_note_moves_its_assets_and_rewrites_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, _) = note_with_asset(&root, "旧 笔记.md");
        let encoded_old = "%E6%97%A7-%E7%AC%94%E8%AE%B0.assets/图片.png";
        fs::write(
            &note,
            format!(
                "# Note\n![](旧-笔记.assets/图片.png)\n![x]({encoded_old})\n[ext](https://example.com/旧-笔记.assets/x.png)\n"
            ),
        )
        .unwrap();

        let notice =
            rename_entry_with_assets(&root, Path::new("旧 笔记.md"), Path::new("新 笔记.md"))
                .unwrap();
        assert!(!notice.is_dir);

        let moved = root.join("新 笔记.md");
        let text = fs::read_to_string(&moved).unwrap();
        assert!(text.contains("![](新-笔记.assets/图片.png)"), "{text}");
        assert!(
            text.contains("%E6%96%B0-%E7%AC%94%E8%AE%B0.assets/图片.png"),
            "{text}"
        );
        assert!(!text.contains("![](旧-笔记.assets"), "{text}");
        assert!(
            !text.contains("%E6%97%A7-%E7%AC%94%E8%AE%B0.assets"),
            "{text}"
        );
        assert!(
            text.contains("https://example.com/旧-笔记.assets/x.png"),
            "absolute URLs must not be rewritten: {text}"
        );

        let assets = root.join("新-笔记.assets");
        assert!(assets.is_dir());
        assert!(!root.join("旧-笔记.assets").exists());
        assert_eq!(fs::read(only_file(&assets)).unwrap(), b"image-bytes");
    }

    #[test]
    fn renaming_a_note_rewrites_sibling_notes_that_reference_its_assets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_, _) = note_with_asset(&root, "Old Note.md");
        let sibling = root.join("other.md");
        fs::write(
            &sibling,
            concat!(
                "# Other\n",
                "prose mentions Old-Note.assets/ but is not a link\n",
                "[image](Old-Note.assets/example.png)\n",
                "\n",
                "[definition]: Old-Note.assets/example.png\n",
                "```\n",
                "[fenced](Old-Note.assets/example.png)\n",
                "```\n",
                "prose continues\n",
                "[interrupting]: Old-Note.assets/example.png\n",
            ),
        )
        .unwrap();

        rename_entry_with_assets(&root, Path::new("Old Note.md"), Path::new("New Note.md"))
            .unwrap();

        let text = fs::read_to_string(&sibling).unwrap();
        assert!(
            text.contains("[image](New-Note.assets/example.png)"),
            "{text}"
        );
        assert!(
            text.contains("[definition]: New-Note.assets/example.png"),
            "{text}"
        );
        assert!(
            text.contains("prose mentions Old-Note.assets/ but is not a link"),
            "{text}"
        );
        assert!(
            text.contains("[fenced](Old-Note.assets/example.png)"),
            "fenced code must be left alone: {text}"
        );
        // A definition-looking line that directly continues a paragraph is
        // literal text, not a link reference definition, so it keeps the old
        // name. This is the CommonMark "cannot interrupt a paragraph" case.
        assert!(
            text.contains("[interrupting]: Old-Note.assets/example.png"),
            "a refdef that interrupts prose must not be rewritten: {text}"
        );
    }

    #[test]
    fn moving_a_note_rewrites_sibling_notes_to_the_new_asset_location() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::create_dir_all(root.join("archive")).unwrap();
        note_with_asset(&root, "notes/note.md");
        let sibling = root.join("notes/other.md");
        fs::write(&sibling, "[image](note.assets/example.png)\n").unwrap();

        rename_entry_with_assets(
            &root,
            Path::new("notes/note.md"),
            Path::new("archive/note.md"),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&sibling).unwrap(),
            "[image](../archive/note.assets/example.png)\n",
            "a sibling note must follow the assets to their new relative path"
        );

        // A rename combined with a move changes both the folder name and the
        // relative location the sibling needs.
        note_with_asset(&root, "notes/rename-me.md");
        let rename_sibling = root.join("notes/ref2.md");
        fs::write(&rename_sibling, "[image](rename-me.assets/example.png)\n").unwrap();
        rename_entry_with_assets(
            &root,
            Path::new("notes/rename-me.md"),
            Path::new("archive/renamed.md"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&rename_sibling).unwrap(),
            "[image](../archive/renamed.assets/example.png)\n"
        );
    }

    #[test]
    fn committed_link_rewrite_is_reported_as_a_durability_warning() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, _) = note_with_asset(&root, "old.md");
        let moved = root.join("new.md");

        fail_next_content_directory_sync();
        let notice =
            rename_entry_with_assets(&root, Path::new("old.md"), Path::new("new.md")).unwrap();

        // The content rename was committed before the injected sync failure, so
        // the note and its assets must stay at the new locations with new links.
        assert!(!note.exists(), "the note must not move back");
        let text = fs::read_to_string(&moved).unwrap();
        assert!(text.contains("new.assets/"), "{text}");
        assert!(!text.contains("old.assets/"), "{text}");
        assert!(root.join("new.assets").is_dir());
        assert!(!root.join("old.assets").exists());
        let warning = notice
            .durability_warning
            .as_deref()
            .expect("durability must be reported on the notice");
        assert!(
            warning.contains("持久"),
            "the warning must report unconfirmed durability: {warning}"
        );
    }

    #[test]
    fn a_concurrent_external_write_wins_over_the_moved_note_link_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, _) = note_with_asset(&root, "old.md");
        let moved = root.join("new.md");
        assert!(note.is_file());

        rewrite_file_before_replace(&moved, b"external edit\n".to_vec());
        let notice =
            rename_entry_with_assets(&root, Path::new("old.md"), Path::new("new.md")).unwrap();

        // The note was moved, but the external bytes must survive and the old
        // links must not have been rewritten over them.
        assert_eq!(fs::read_to_string(&moved).unwrap(), "external edit\n");
        let conflict = notice
            .rewrite_conflict
            .as_ref()
            .expect("the skipped rewrite must be reported");
        assert_eq!(conflict.path, moved);
        assert!(root.join("new.assets").is_dir());
        assert!(!root.join("old.assets").exists());
    }

    #[test]
    fn a_concurrent_sibling_write_is_reported_without_overwriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_, _) = note_with_asset(&root, "Old Note.md");
        let sibling = root.join("other.md");
        fs::write(&sibling, "[image](Old-Note.assets/example.png)\n").unwrap();
        let external = b"external sibling edit\n";

        rewrite_file_before_replace(&sibling, external.to_vec());
        let notice =
            rename_entry_with_assets(&root, Path::new("Old Note.md"), Path::new("New Note.md"))
                .unwrap();

        assert_eq!(fs::read(&sibling).unwrap(), external);
        assert!(notice.rewrite_conflict.is_none());
        assert_eq!(notice.conflicted_siblings, vec![sibling.clone()]);
        assert!(notice.rewritten_siblings.is_empty());
        let moved = fs::read_to_string(root.join("New Note.md")).unwrap();
        assert!(moved.contains("New-Note.assets/"), "{moved}");
    }

    #[test]
    fn a_rewritten_sibling_is_listed_for_open_tab_synchronization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (_, _) = note_with_asset(&root, "Old Note.md");
        let sibling = root.join("other.md");
        fs::write(&sibling, "[image](Old-Note.assets/example.png)\n").unwrap();

        let notice =
            rename_entry_with_assets(&root, Path::new("Old Note.md"), Path::new("New Note.md"))
                .unwrap();

        assert_eq!(notice.rewritten_siblings, vec![sibling.clone()]);
        assert_eq!(
            fs::read_to_string(&sibling).unwrap(),
            "[image](New-Note.assets/example.png)\n"
        );
    }

    #[test]
    fn a_failed_entry_rollback_reports_the_completed_move() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, _) = note_with_asset(&root, "old.md");
        let moved = root.join("new.md");

        fail_content_replace_not_committed_for(&moved);
        fail_next_move_back();
        let notice = rename_entry_with_assets(&root, Path::new("old.md"), Path::new("new.md"))
            .expect("the entry already moved and could not be moved back");

        assert!(!note.exists(), "the entry must stay at its destination");
        assert!(moved.is_file());
        let warning = notice
            .recovery_warning
            .as_deref()
            .expect("the failed rollback must be reported");
        assert!(
            warning.contains(&moved.display().to_string()),
            "the warning must name the moved path: {warning}"
        );
        assert!(root.join("new.assets").is_dir());
        assert!(!root.join("old.assets").exists());
    }

    #[test]
    fn a_failed_sibling_restore_reports_the_completed_move() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        note_with_asset(&root, "Old Note.md");
        let first = root.join("a.md");
        let second = root.join("b.md");
        fs::write(&first, "[image](Old-Note.assets/example.png)\n").unwrap();
        fs::write(&second, "[image](Old-Note.assets/example.png)\n").unwrap();
        let moved = root.join("New Note.md");

        fail_content_replace_not_committed_for(&second);
        fail_next_restore_rewrites();
        let notice =
            rename_entry_with_assets(&root, Path::new("Old Note.md"), Path::new("New Note.md"))
                .expect("the failed restore leaves the move in place");

        assert!(moved.is_file());
        assert_eq!(notice.rewritten_siblings, vec![first.clone()]);
        let warning = notice
            .recovery_warning
            .as_deref()
            .expect("the failed sibling restore must be reported");
        assert!(
            warning.contains(&moved.display().to_string()),
            "the warning must name the moved path: {warning}"
        );
        // The restore was abandoned, so the first sibling keeps the link text
        // written for the new asset location.
        assert_eq!(
            fs::read_to_string(&first).unwrap(),
            "[image](New-Note.assets/example.png)\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn content_replacement_refuses_a_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let target = root.join("target.md");
        fs::write(&target, "old\n").unwrap();
        let link = root.join("link.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let error = replace_file_contents(&link, "new\n", b"old\n").unwrap_err();
        assert!(matches!(error, ContentReplaceError::NotCommitted(_)));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "old\n",
            "the symlink target must not be rewritten"
        );
    }

    #[test]
    fn a_bom_note_preserves_the_bom_and_rewrites_first_line_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, _) = note_with_asset(&root, "old.md");
        // The first line is a fence: a BOM must not hide it from the rewriter.
        fs::write(
            &note,
            "\u{feff}```\n[code](old.assets/example.png)\n```\n[image](old.assets/example.png)\n",
        )
        .unwrap();

        rename_entry_with_assets(&root, Path::new("old.md"), Path::new("new.md")).unwrap();

        let text = fs::read_to_string(root.join("new.md")).unwrap();
        assert!(text.starts_with('\u{feff}'), "the BOM must be preserved");
        assert!(
            text.contains("[code](old.assets/example.png)"),
            "first-line fenced code must stay unchanged: {text}"
        );
        assert!(
            text.contains("[image](new.assets/example.png)"),
            "real links after the fence must be rewritten: {text}"
        );

        // A BOM followed by a first-line reference definition is recognized too.
        let (note, _) = note_with_asset(&root, "ref.md");
        fs::write(&note, "\u{feff}[img]: ref.assets/example.png\n").unwrap();
        rename_entry_with_assets(&root, Path::new("ref.md"), Path::new("renamed.md")).unwrap();
        let text = fs::read_to_string(root.join("renamed.md")).unwrap();
        assert!(text.contains("[img]: renamed.assets/example.png"), "{text}");
    }

    #[test]
    fn moving_a_note_or_a_folder_keeps_assets_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::create_dir_all(root.join("archive")).unwrap();
        let (_, content) = note_with_asset(&root, "notes/note.md");

        rename_entry_with_assets(
            &root,
            Path::new("notes/note.md"),
            Path::new("archive/note.md"),
        )
        .unwrap();
        assert!(!root.join("notes/note.md").exists());
        assert!(!root.join("notes/note.assets").exists());
        assert_eq!(
            fs::read_to_string(root.join("archive/note.md")).unwrap(),
            content,
            "a pure move keeps relative links valid without rewriting"
        );
        assert_eq!(
            fs::read(only_file(&root.join("archive/note.assets"))).unwrap(),
            b"image-bytes"
        );

        fs::create_dir_all(root.join("box/inner")).unwrap();
        let (_, folder_content) = note_with_asset(&root, "box/inner/b.md");
        rename_entry_with_assets(&root, Path::new("box"), Path::new("moved box")).unwrap();
        assert!(!root.join("box").exists());
        assert_eq!(
            fs::read_to_string(root.join("moved box/inner/b.md")).unwrap(),
            folder_content
        );
        assert_eq!(
            fs::read(only_file(&root.join("moved box/inner/b.assets"))).unwrap(),
            b"image-bytes"
        );
    }

    #[test]
    fn note_moves_reject_an_existing_destination_assets_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, content) = note_with_asset(&root, "a.md");
        fs::create_dir(root.join("dest")).unwrap();
        fs::create_dir(root.join("dest/a.assets")).unwrap();
        fs::write(root.join("dest/a.assets/keep.png"), b"keep").unwrap();

        let error =
            rename_entry_with_assets(&root, Path::new("a.md"), Path::new("dest/a.md")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&note).unwrap(), content);
        assert!(root.join("a.assets").is_dir());
        assert!(!root.join("dest/a.md").exists());
        assert_eq!(
            fs::read(root.join("dest/a.assets/keep.png")).unwrap(),
            b"keep"
        );

        fs::create_dir(root.join("b.assets")).unwrap();
        fs::write(root.join("b.assets/marker.png"), b"marker").unwrap();
        assert!(rename_entry_with_assets(&root, Path::new("a.md"), Path::new("b.md")).is_err());
        assert!(note.is_file());
        assert!(root.join("a.assets").is_dir());
        assert_eq!(
            fs::read(root.join("b.assets/marker.png")).unwrap(),
            b"marker"
        );
        assert!(!root.join("b.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn note_asset_moves_reject_symlinks_and_escaped_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.png"), b"outside").unwrap();

        let note = root.join("a.md");
        fs::write(&note, "note").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("a.assets")).unwrap();
        assert!(rename_entry_with_assets(&root, Path::new("a.md"), Path::new("b.md")).is_err());
        assert!(note.is_file());
        assert!(!root.join("b.md").exists());
        assert_eq!(
            fs::read(outside.path().join("outside.png")).unwrap(),
            b"outside"
        );

        fs::remove_file(root.join("a.assets")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();
        assert!(
            rename_entry_with_assets(&root, Path::new("a.md"), Path::new("linked/b.md")).is_err()
        );
        assert!(note.is_file());
        assert!(!outside.path().join("b.md").exists());

        let other = root.join("c.md");
        fs::write(&other, "note").unwrap();
        fs::create_dir(root.join("c.assets")).unwrap();
        fs::create_dir(root.join("dest")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("dest/c.assets")).unwrap();
        assert!(
            rename_entry_with_assets(&root, Path::new("c.md"), Path::new("dest/c.md")).is_err()
        );
        assert!(other.is_file());
        assert!(root.join("c.assets").is_dir());
        assert!(!root.join("dest/c.md").exists());
    }

    #[test]
    fn a_failed_note_move_restores_the_moved_assets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, content) = note_with_asset(&root, "a.md");
        let image = only_file(&root.join("a.assets"));

        // `b.assets` is both the requested note name and the new asset folder
        // name, so the asset folder and the note would collide: the note move
        // must fail and the already-moved assets must come back.
        let error =
            rename_entry_with_assets(&root, Path::new("a.md"), Path::new("b.assets")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);

        assert_eq!(fs::read_to_string(&note).unwrap(), content);
        assert_eq!(fs::read(&image).unwrap(), b"image-bytes");
        assert!(root.join("a.assets").is_dir());
        assert!(!root.join("b.assets").exists());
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
            .map(|entry| display_relative(&entry.relative))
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
            .map(|entry| display_relative(&entry.relative))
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
            .map(|matched| display_relative(&matched.entry.relative))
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
