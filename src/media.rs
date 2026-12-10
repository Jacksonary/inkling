//! Asynchronous native media for the rich editor.
//!
//! [`MediaProvider`](crate::editor::MediaProvider) is deliberately synchronous:
//! Native Rich asks for a bitmap while laying out a frame. This provider
//! only looks in a small decoded cache and, on a miss, queues bounded work. A
//! background job reads and renders the asset, decodes it to RGBA, converts the
//! pixels to GPUI's BGRA layout, and posts a completion back to the UI thread.
//! The UI thread inserts the result and notifies the editor through its weak
//! entity handle. Document source is never copied here: only the one asset key
//! and source string are retained by a job.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, Weak},
    task::{Context, Poll, Waker},
    time::{Duration, Instant, SystemTime},
};

use gpui::{App, BackgroundExecutor, RenderImage, Rgba, SharedString, WeakEntity};
use image::ImageFormat;

use crate::{
    editor::{DiagramPreview, Editor, MediaBitmap, MediaProvider, theme::DocumentPalette},
    rendering::{
        AssetFormat, AssetKind, AssetTheme, RenderAsset, image_asset_from_bytes, local_image_path,
        render_asset_themed,
    },
};

/// A local image reference as interpreted by both interactive media caches.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LocalImageSource {
    source: String,
    base: Option<PathBuf>,
}

impl LocalImageSource {
    pub(crate) fn new(source: &str, document_path: Option<&Path>) -> Option<Self> {
        let text = source.trim();
        if text.is_empty() || text.starts_with("//") || text.starts_with("\\\\") {
            return None;
        }
        if text.contains(':') && !(cfg!(windows) && text.as_bytes().get(1) == Some(&b':')) {
            return None;
        }
        Some(Self {
            source: source.to_owned(),
            base: document_path.and_then(Path::parent).map(Path::to_path_buf),
        })
    }

    /// Only call from a background job. Re-resolve even if the cached image was
    /// missing so replacements and newly created images take the usual path.
    pub(crate) fn version(&self) -> LocalImageVersion {
        let checked_at = Instant::now();
        let stamp = local_image_path(&self.source, self.base.as_deref())
            .and_then(std::fs::metadata)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|metadata| {
                #[cfg(unix)]
                use std::os::unix::fs::MetadataExt;
                FileStamp {
                    len: metadata.len(),
                    modified: metadata.modified().ok(),
                    #[cfg(unix)]
                    identity: (
                        metadata.dev(),
                        metadata.ino(),
                        metadata.ctime(),
                        metadata.ctime_nsec(),
                    ),
                    #[cfg(windows)]
                    created: metadata.created().ok(),
                }
            });
        LocalImageVersion { checked_at, stamp }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalImageVersion {
    checked_at: Instant,
    stamp: Option<FileStamp>,
}

impl LocalImageVersion {
    pub(crate) fn changed_by(self, observed: Self) -> bool {
        observed.checked_at >= self.checked_at && observed.stamp != self.stamp
    }
}

pub(crate) type LocalImageVersions = HashMap<LocalImageSource, LocalImageVersion>;

pub(crate) fn poll_local_images(sources: HashSet<LocalImageSource>) -> LocalImageVersions {
    sources
        .into_iter()
        .map(|source| {
            let version = source.version();
            (source, version)
        })
        .collect()
}

/// Resource limits for one provider (normally one editor/tab).
#[derive(Clone, Copy, Debug)]
pub struct MediaLimits {
    /// Total RGBA bytes retained by decoded entries.
    pub max_cache_bytes: usize,
    /// Total decoded pixels retained by decoded entries.
    pub max_cache_pixels: u64,
    /// Maximum number of successful or failed entries.
    pub max_cache_items: usize,
    /// Maximum number of queued plus running lookups.
    pub max_jobs: usize,
    /// Maximum lookups executed concurrently.
    pub max_concurrent_jobs: usize,
    /// How long a malformed asset is remembered before another lookup can retry.
    pub failure_retry_after: Duration,
}

/// Conservative defaults sized for a desktop editor with several tabs.
pub const DEFAULT_LIMITS: MediaLimits = MediaLimits {
    max_cache_bytes: 96 * 1024 * 1024,
    max_cache_pixels: 24_000_000,
    max_cache_items: 96,
    max_jobs: 24,
    max_concurrent_jobs: 4,
    failure_retry_after: Duration::from_secs(8),
};

impl Default for MediaLimits {
    fn default() -> Self {
        DEFAULT_LIMITS
    }
}

/// Create a provider using [`DEFAULT_LIMITS`].
///
/// Install it with
/// `editor.set_media_provider(media::new(editor.downgrade(), cx), cx)`.
pub fn new(editor: WeakEntity<Editor>, cx: &mut App) -> Rc<NativeMediaProvider> {
    new_with_limits(editor, DEFAULT_LIMITS, cx)
}

/// Create a provider with explicit cache and queue bounds.
pub fn new_with_limits(
    editor: WeakEntity<Editor>,
    limits: MediaLimits,
    cx: &mut App,
) -> Rc<NativeMediaProvider> {
    Rc::new(NativeMediaProvider::create(editor, limits, cx))
}

/// Concrete provider type for hosts that prefer not to coerce immediately.
pub struct NativeMediaProvider {
    inner: Rc<ProviderInner>,
}

pub(crate) enum GalleryImageStatus {
    Loading,
    RetryWhenAvailable,
    Ready(MediaBitmap),
    Failed,
}

impl NativeMediaProvider {
    /// Construct the concrete provider. Most hosts can use [`new`].
    pub fn create(editor: WeakEntity<Editor>, limits: MediaLimits, cx: &mut App) -> Self {
        let limits = sanitize_limits(limits);
        let executor = cx.to_async().background_executor().clone();
        let state = Arc::new(Mutex::new(CacheState::new(limits)));
        let completions = Arc::new(CompletionChannel::new());

        // This task owns the only receiver. It never walks or copies document
        // content and exits as soon as the editor/provider is released.
        let ui_state = Arc::clone(&state);
        let ui_completions = Arc::clone(&completions);
        let ui_executor = executor.clone();
        let ui_editor = editor.clone();
        cx.spawn(async move |cx| {
            while let Some(event) = ui_completions.recv().await {
                let mut next_jobs = Vec::new();
                let mut image_ready = None;
                let mut changed_images = HashSet::new();
                {
                    let mut state = lock(&ui_state);
                    match event {
                        CompletionEvent::Rendered {
                            generation,
                            key,
                            result,
                            local_version,
                        } => {
                            let accepted = state.finish(generation, key.clone(), result.clone());
                            if key.kind == MediaKind::Image && accepted {
                                let bitmap = result.ok().map(CachedMedia::into_bitmap);
                                if let Some(version) = local_version
                                    && state.remember_local_image(&key, version, bitmap.as_ref())
                                {
                                    changed_images.insert(key.source.clone());
                                }
                                image_ready = Some((SharedString::from(key.source), bitmap));
                            }
                        }
                        CompletionEvent::ImagesChanged(sources) => changed_images = sources,
                        CompletionEvent::Repaint => {}
                    }
                    while let Some(job) = state.take_next_job() {
                        next_jobs.push(job);
                    }
                }

                for job in next_jobs {
                    spawn_job(&ui_executor, Arc::clone(&ui_completions), job);
                }

                let notified = ui_editor.update(cx, |editor, cx| {
                    if !changed_images.is_empty() {
                        editor.invalidate_local_images(&changed_images, cx);
                    }
                    if let Some((source, media)) = image_ready {
                        cx.emit(crate::editor::EditorEvent::ImageMediaReady { source, media });
                    }
                    cx.notify();
                });
                if notified.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            inner: Rc::new(ProviderInner {
                state,
                completions,
                executor,
            }),
        }
    }

    pub(crate) fn collect_local_images(
        &self,
        document_path: Option<&Path>,
        sources: &mut HashSet<LocalImageSource>,
    ) {
        let mut state = lock(&self.inner.state);
        state.prune_local_images();
        sources.extend(
            state
                .local_images
                .keys()
                .filter(|key| key.document_path.as_deref() == document_path)
                .filter_map(MediaKey::local_image),
        );
    }

    pub(crate) fn apply_local_image_versions(&self, versions: &LocalImageVersions) {
        let changed = lock(&self.inner.state).invalidate_local_images(versions);
        if !changed.is_empty() {
            self.inner
                .completions
                .send(CompletionEvent::ImagesChanged(changed));
        }
    }

    /// Notifications only inspect the path-keyed cache. The host requests
    /// work when the user selects an image, or retries that same explicit
    /// selection when its first request could not enter a full queue.
    pub(crate) fn gallery_image_status(
        &self,
        source: &str,
        document_path: Option<&Path>,
        request: bool,
    ) -> GalleryImageStatus {
        let key = MediaKey::new(MediaKind::Image, source, document_path, AssetTheme::Light);
        if request {
            match self.request_status(MediaKind::Image, source, document_path) {
                MediaStatus::Ready(media) => GalleryImageStatus::Ready(media.into_bitmap()),
                MediaStatus::Failed(_) => GalleryImageStatus::Failed,
                MediaStatus::Pending(_) if lock(&self.inner.state).pending.contains(&key) => {
                    GalleryImageStatus::Loading
                }
                MediaStatus::Pending(_) => GalleryImageStatus::RetryWhenAvailable,
            }
        } else {
            match lock(&self.inner.state).lookup(&key) {
                Lookup::Hit(media) => GalleryImageStatus::Ready(media.into_bitmap()),
                Lookup::FreshFailure(_) => GalleryImageStatus::Failed,
                Lookup::Placeholder(_) | Lookup::Miss => GalleryImageStatus::Loading,
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn gallery_image_is_queued(
        &self,
        source: &str,
        document_path: Option<&Path>,
    ) -> bool {
        let key = MediaKey::new(MediaKind::Image, source, document_path, AssetTheme::Light);
        lock(&self.inner.state).pending.contains(&key)
    }

    fn request(
        &self,
        kind: MediaKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> Option<CachedMedia> {
        match self.request_status(kind, source, document_path) {
            MediaStatus::Pending(media) | MediaStatus::Failed(media) => media,
            MediaStatus::Ready(media) => Some(media),
        }
    }

    fn request_status(
        &self,
        kind: MediaKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> MediaStatus {
        let geometry;
        {
            let mut state = lock(&self.inner.state);
            let theme = if kind.is_themed() {
                state.theme
            } else {
                AssetTheme::Light
            };
            let key = MediaKey::new(kind, source, document_path, theme);
            geometry = match state.lookup(&key) {
                Lookup::Hit(media) => return MediaStatus::Ready(media),
                Lookup::FreshFailure(media) => return MediaStatus::Failed(media),
                Lookup::Placeholder(media) => Some(media),
                Lookup::Miss => state.ensure_placeholder(&key),
            };
            if state.pending.contains(&key)
                || state.queue.len() + state.running >= state.limits.max_jobs
            {
                return MediaStatus::Pending(geometry);
            }
            let mut job = Job::new(&key, state.generation);
            job.max_pixels = state.render_pixel_budget();
            state.pending.insert(key);
            state.queue.push_back(job);
        }
        self.inner.pump();
        MediaStatus::Pending(geometry)
    }

    fn diagram(
        &self,
        kind: AssetKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> Option<MediaBitmap> {
        let kind = MediaKind::from_diagram(kind)?;
        match self.request(kind, source, document_path)? {
            CachedMedia::Bitmap(bitmap) => Some(bitmap),
            CachedMedia::Image(image) => Some(bitmap_from_image(image)),
        }
    }
}

impl ProviderInner {
    fn pump(&self) {
        loop {
            let job = {
                let mut state = lock(&self.state);
                let Some(job) = state.take_next_job() else {
                    return;
                };
                job
            };
            spawn_job(&self.executor, Arc::clone(&self.completions), job);
        }
    }

    fn set_theme(&self, theme: AssetTheme) {
        let changed = lock(&self.state).switch_theme(theme);
        if changed {
            // `set_theme` is synchronous and has no GPUI context. The UI task
            // already owns one, so use the completion channel to schedule the
            // repaint after the current frame.
            self.completions.send(CompletionEvent::Repaint);
        }
    }
}

impl Drop for ProviderInner {
    fn drop(&mut self) {
        // Without this wake the UI task could otherwise stay parked forever
        // when a tab closes during an idle period.
        self.completions.close();
    }
}

// The tab and editor share the same concrete provider so the tab's existing
// background poll can observe it without changing the editor contract.
impl<T: MediaProvider + ?Sized> MediaProvider for Rc<T> {
    fn set_theme(&self, theme: AssetTheme) {
        (**self).set_theme(theme);
    }

    fn image(&self, source: &str, document_path: Option<&Path>) -> Option<Arc<RenderImage>> {
        (**self).image(source, document_path)
    }

    fn display_math(&self, latex: &str, document_path: Option<&Path>) -> Option<MediaBitmap> {
        (**self).display_math(latex, document_path)
    }

    fn mermaid(&self, source: &str, document_path: Option<&Path>) -> Option<MediaBitmap> {
        (**self).mermaid(source, document_path)
    }

    fn diagram(
        &self,
        kind: AssetKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> Option<MediaBitmap> {
        (**self).diagram(kind, source, document_path)
    }

    fn diagram_preview(
        &self,
        kind: AssetKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> DiagramPreview {
        (**self).diagram_preview(kind, source, document_path)
    }
}

impl MediaProvider for NativeMediaProvider {
    fn set_theme(&self, theme: AssetTheme) {
        self.inner.set_theme(theme);
    }

    fn image(&self, source: &str, document_path: Option<&Path>) -> Option<Arc<RenderImage>> {
        match self.request(MediaKind::Image, source, document_path) {
            Some(CachedMedia::Image(image)) => Some(image),
            Some(CachedMedia::Bitmap(bitmap)) => Some(bitmap.image),
            None => None,
        }
    }

    fn display_math(&self, latex: &str, document_path: Option<&Path>) -> Option<MediaBitmap> {
        match self.request_status(MediaKind::Math, latex, document_path) {
            MediaStatus::Ready(media) => Some(media.into_bitmap()),
            MediaStatus::Pending(_) | MediaStatus::Failed(_) => None,
        }
    }

    fn mermaid(&self, source: &str, document_path: Option<&Path>) -> Option<MediaBitmap> {
        NativeMediaProvider::diagram(self, AssetKind::Mermaid, source, document_path)
    }

    fn diagram(
        &self,
        kind: AssetKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> Option<MediaBitmap> {
        NativeMediaProvider::diagram(self, kind, source, document_path)
    }

    fn diagram_preview(
        &self,
        kind: AssetKind,
        source: &str,
        document_path: Option<&Path>,
    ) -> DiagramPreview {
        let Some(kind) = MediaKind::from_diagram(kind) else {
            return DiagramPreview::Failed;
        };
        match self.request_status(kind, source, document_path) {
            MediaStatus::Pending(footprint) => {
                DiagramPreview::Pending(footprint.map(CachedMedia::into_bitmap))
            }
            MediaStatus::Ready(media) => DiagramPreview::Ready(media.into_bitmap()),
            MediaStatus::Failed(_) => DiagramPreview::Failed,
        }
    }
}

struct ProviderInner {
    state: Arc<Mutex<CacheState>>,
    completions: Arc<CompletionChannel>,
    executor: BackgroundExecutor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MediaKind {
    Image,
    Math,
    Mermaid,
    PlantUml,
    Markmap,
}

impl MediaKind {
    fn from_diagram(kind: AssetKind) -> Option<Self> {
        match kind {
            AssetKind::Mermaid => Some(Self::Mermaid),
            AssetKind::PlantUml => Some(Self::PlantUml),
            AssetKind::Markmap => Some(Self::Markmap),
            AssetKind::Math | AssetKind::Image => None,
        }
    }

    fn asset_kind(self) -> AssetKind {
        match self {
            Self::Image => AssetKind::Image,
            Self::Math => AssetKind::Math,
            Self::Mermaid => AssetKind::Mermaid,
            Self::PlantUml => AssetKind::PlantUml,
            Self::Markmap => AssetKind::Markmap,
        }
    }

    fn is_themed(self) -> bool {
        !matches!(self, Self::Image)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MediaKey {
    document_path: Option<PathBuf>,
    kind: MediaKind,
    source: String,
    theme: AssetTheme,
}

impl MediaKey {
    fn new(kind: MediaKind, source: &str, document_path: Option<&Path>, theme: AssetTheme) -> Self {
        Self {
            document_path: document_path.map(Path::to_path_buf),
            kind,
            source: source.to_owned(),
            theme: if kind.is_themed() {
                theme
            } else {
                AssetTheme::Light
            },
        }
    }

    fn footprint_key(&self) -> Self {
        let mut key = self.clone();
        key.theme = AssetTheme::Light;
        key
    }

    fn local_image(&self) -> Option<LocalImageSource> {
        (self.kind == MediaKind::Image)
            .then(|| LocalImageSource::new(&self.source, self.document_path.as_deref()))
            .flatten()
    }
}

#[derive(Clone, Debug)]
struct Job {
    key: MediaKey,
    max_pixels: u64,
    generation: u64,
}

impl Job {
    fn new(key: &MediaKey, generation: u64) -> Self {
        Self {
            key: key.clone(),
            max_pixels: DEFAULT_LIMITS.max_cache_pixels,
            generation,
        }
    }
}

enum Lookup {
    Hit(CachedMedia),
    /// A transparent raster with the previous themed render's dimensions. It
    /// keeps the editor's geometry stable while the replacement renders, but
    /// never paints stale theme colors.
    Placeholder(CachedMedia),
    /// A negative cache entry. Any retained placeholder is returned so failed
    /// themed renders do not collapse the document back to raw source.
    FreshFailure(Option<CachedMedia>),
    Miss,
}

enum MediaStatus {
    Pending(Option<CachedMedia>),
    Ready(CachedMedia),
    Failed(Option<CachedMedia>),
}

#[derive(Clone)]
enum CachedMedia {
    Image(Arc<RenderImage>),
    Bitmap(MediaBitmap),
}

impl CachedMedia {
    fn into_bitmap(self) -> MediaBitmap {
        match self {
            Self::Image(image) => bitmap_from_image(image),
            Self::Bitmap(bitmap) => bitmap,
        }
    }
}

struct CacheEntry {
    media: Option<CachedMedia>,
    bytes: usize,
    pixels: u64,
    last_used: u64,
    failed_at: Option<Instant>,
    placeholder: bool,
}

struct WatchedImage {
    version: LocalImageVersion,
    // Native Rich or the preview can still hold the raster after a provider
    // eviction. Keep watching only while a consumer (or this cache) has it.
    bitmap: Option<Weak<RenderImage>>,
}

/// The geometry of the last successful render, independent of its colors.
/// Theme switches remove the stale bitmap but keep these dimensions so the
/// next lookup can reserve the same space with a transparent raster.
#[derive(Clone)]
struct MediaFootprint {
    width: u32,
    height: u32,
    logical_width: f32,
    logical_height: f32,
    last_used: u64,
}

struct CacheState {
    cache: HashMap<MediaKey, CacheEntry>,
    local_images: HashMap<MediaKey, WatchedImage>,
    footprints: HashMap<MediaKey, MediaFootprint>,
    pending: HashSet<MediaKey>,
    queue: VecDeque<Job>,
    running: usize,
    cache_bytes: usize,
    cache_pixels: u64,
    access_clock: u64,
    limits: MediaLimits,
    theme: AssetTheme,
    generation: u64,
}

impl CacheState {
    fn new(limits: MediaLimits) -> Self {
        Self {
            cache: HashMap::new(),
            local_images: HashMap::new(),
            footprints: HashMap::new(),
            pending: HashSet::new(),
            queue: VecDeque::new(),
            running: 0,
            cache_bytes: 0,
            cache_pixels: 0,
            access_clock: 0,
            limits,
            theme: AssetTheme::Light,
            generation: 0,
        }
    }

    fn render_pixel_budget(&self) -> u64 {
        self.limits
            .max_cache_pixels
            .min((self.limits.max_cache_bytes / 4) as u64)
            .max(1)
    }

    fn prune_local_images(&mut self) {
        self.local_images.retain(|key, image| {
            self.cache.contains_key(key)
                || image
                    .bitmap
                    .as_ref()
                    .is_some_and(|bitmap| bitmap.strong_count() != 0)
        });
    }

    fn remember_local_image(
        &mut self,
        key: &MediaKey,
        version: LocalImageVersion,
        media: Option<&MediaBitmap>,
    ) -> bool {
        self.prune_local_images();
        let image = WatchedImage {
            version,
            bitmap: media.map(|bitmap| Arc::downgrade(&bitmap.image)),
        };
        self.local_images
            .insert(key.clone(), image)
            .is_some_and(|previous| previous.version.changed_by(version))
    }

    fn invalidate_local_images(&mut self, versions: &LocalImageVersions) -> HashSet<String> {
        let stale = self
            .local_images
            .iter()
            .filter_map(|(key, image)| {
                let observed = versions.get(&key.local_image()?)?;
                image.version.changed_by(*observed).then(|| key.clone())
            })
            .collect::<Vec<_>>();
        let mut changed = HashSet::new();
        for key in stale {
            self.local_images.remove(&key);
            if let Some(entry) = self.cache.remove(&key) {
                self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
                self.cache_pixels = self.cache_pixels.saturating_sub(entry.pixels);
            }
            changed.insert(key.source);
        }
        changed
    }

    fn switch_theme(&mut self, theme: AssetTheme) -> bool {
        if self.theme == theme {
            return false;
        }

        let previous = self.theme;
        self.theme = theme;
        self.generation = self.generation.wrapping_add(1);

        // Theme is part of every themed key, so results for the old appearance
        // can never be mistaken for the new one. Drop them as well as queued
        // work to keep the bounded cache and queue available to the new theme.
        let stale_keys = self
            .cache
            .keys()
            .filter(|key| key.theme == previous && key.kind.is_themed())
            .cloned()
            .collect::<Vec<_>>();
        for key in stale_keys {
            if let Some(entry) = self.cache.remove(&key) {
                self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
                self.cache_pixels = self.cache_pixels.saturating_sub(entry.pixels);
            }
        }
        self.queue
            .retain(|job| job.key.theme != previous || !job.key.kind.is_themed());
        self.pending
            .retain(|key| key.theme != previous || !key.kind.is_themed());
        true
    }

    fn finish(
        &mut self,
        generation: u64,
        key: MediaKey,
        result: Result<CachedMedia, String>,
    ) -> bool {
        self.running = self.running.saturating_sub(1);
        self.pending.remove(&key);
        if generation != self.generation {
            // The appearance changed while this render was running. Discard it
            // without publishing a stale bitmap; the next frame requests the
            // current theme through its own cache key.
            return false;
        }
        match result {
            Ok(media) => self.insert_ready(key, media),
            Err(_) => self.insert_failure(key),
        }
        true
    }

    fn lookup(&mut self, key: &MediaKey) -> Lookup {
        self.access_clock = self.access_clock.wrapping_add(1);
        let now = Instant::now();
        let retry_after = self.limits.failure_retry_after;
        let Some(entry) = self.cache.get_mut(key) else {
            return Lookup::Miss;
        };
        entry.last_used = self.access_clock;

        if entry
            .failed_at
            .is_some_and(|failed_at| now.duration_since(failed_at) < retry_after)
        {
            return Lookup::FreshFailure(entry.media.clone());
        }
        if let Some(media) = &entry.media {
            return if entry.placeholder {
                Lookup::Placeholder(media.clone())
            } else {
                Lookup::Hit(media.clone())
            };
        }

        // Expired negative entries are dropped so a repaired file can be tried
        // again. Other entries are kept as ordinary LRU hints.
        self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
        self.cache_pixels = self.cache_pixels.saturating_sub(entry.pixels);
        self.cache.remove(key);
        Lookup::Miss
    }

    fn take_next_job(&mut self) -> Option<Job> {
        if self.running >= self.limits.max_concurrent_jobs {
            return None;
        }
        let job = self.queue.pop_front()?;
        self.running += 1;
        Some(job)
    }

    fn insert_ready(&mut self, key: MediaKey, media: CachedMedia) {
        let (bytes, pixels) = cached_cost(&media);
        if bytes > self.limits.max_cache_bytes || pixels > self.limits.max_cache_pixels {
            // Never let one result push the decoded cache past its hard bound.
            self.insert_entry(key, None, 0, 0, Some(Instant::now()), false);
            return;
        }

        self.remember_footprint(&key, &media);
        self.insert_entry(key, Some(media), bytes, pixels, None, false);
        self.evict_to_limits();
    }

    fn insert_failure(&mut self, key: MediaKey) {
        // A theme switch deliberately removed the old colors. If a transparent
        // footprint is already installed, keep it through a failed render so
        // the fallback does not expand raw source or move surrounding rows.
        let (media, bytes, pixels, placeholder) = self
            .cache
            .get(&key)
            .filter(|entry| entry.placeholder)
            .and_then(|entry| {
                entry
                    .media
                    .clone()
                    .map(|media| (media, entry.bytes, entry.pixels))
            })
            .map_or((None, 0, 0, false), |(media, bytes, pixels)| {
                (Some(media), bytes, pixels, true)
            });
        self.insert_entry(key, media, bytes, pixels, Some(Instant::now()), placeholder);
        self.evict_to_limits();
    }

    fn insert_entry(
        &mut self,
        key: MediaKey,
        media: Option<CachedMedia>,
        bytes: usize,
        pixels: u64,
        failed_at: Option<Instant>,
        placeholder: bool,
    ) {
        if let Some(old) = self.cache.remove(&key) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes);
            self.cache_pixels = self.cache_pixels.saturating_sub(old.pixels);
        }
        self.access_clock = self.access_clock.wrapping_add(1);
        self.cache_bytes = self.cache_bytes.saturating_add(bytes);
        self.cache_pixels = self.cache_pixels.saturating_add(pixels);
        self.cache.insert(
            key,
            CacheEntry {
                media,
                bytes,
                pixels,
                last_used: self.access_clock,
                failed_at,
                placeholder,
            },
        );
    }

    fn remember_footprint(&mut self, key: &MediaKey, media: &CachedMedia) {
        if !key.kind.is_themed() {
            return;
        }
        let image = match media {
            CachedMedia::Image(image) => image,
            CachedMedia::Bitmap(bitmap) => &bitmap.image,
        };
        let (width, height) = image_dimensions(image);
        if width == 0 || height == 0 {
            return;
        }
        let (logical_width, logical_height) = match media {
            CachedMedia::Image(_) => (width as f32, height as f32),
            CachedMedia::Bitmap(bitmap) => (bitmap.width, bitmap.height),
        };
        self.access_clock = self.access_clock.wrapping_add(1);
        self.footprints.insert(
            key.footprint_key(),
            MediaFootprint {
                width,
                height,
                logical_width,
                logical_height,
                last_used: self.access_clock,
            },
        );
        self.trim_footprints();
    }

    /// Install a transparent stand-in that has the previous render's pixel and
    /// logical dimensions. The key stays a cache miss for the renderer, so a
    /// real themed asset replaces it as soon as its background job finishes.
    fn ensure_placeholder(&mut self, key: &MediaKey) -> Option<CachedMedia> {
        if !key.kind.is_themed() {
            return None;
        }
        let footprint_key = key.footprint_key();
        let footprint = self.footprints.get(&footprint_key)?.clone();
        self.access_clock = self.access_clock.wrapping_add(1);
        if let Some(footprint) = self.footprints.get_mut(&footprint_key) {
            footprint.last_used = self.access_clock;
        }
        // Diagram and math consumers receive logical dimensions separately, so
        // a one-pixel transparent raster is enough to reserve their geometry.
        // Images (which are theme-independent today) would need the real pixel
        // size because Native Rich derives their logical size from that raster.
        let image = Arc::new(transparent_render_image(
            if key.kind == MediaKind::Image {
                footprint.width
            } else {
                1
            },
            if key.kind == MediaKind::Image {
                footprint.height
            } else {
                1
            },
        ));
        let media = match key.kind {
            MediaKind::Image => CachedMedia::Image(image),
            _ => CachedMedia::Bitmap(MediaBitmap {
                image,
                width: footprint.logical_width,
                height: footprint.logical_height,
            }),
        };
        let (bytes, pixels) = cached_cost(&media);
        if bytes > self.limits.max_cache_bytes || pixels > self.limits.max_cache_pixels {
            return None;
        }
        self.insert_entry(key.clone(), Some(media.clone()), bytes, pixels, None, true);
        self.evict_to_limits();
        Some(media)
    }

    fn trim_footprints(&mut self) {
        while self.footprints.len() > self.limits.max_cache_items {
            let Some(oldest) = self
                .footprints
                .iter()
                .min_by_key(|(_, footprint)| footprint.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.footprints.remove(&oldest);
        }
    }

    fn evict_to_limits(&mut self) {
        while self.cache_bytes > self.limits.max_cache_bytes
            || self.cache_pixels > self.limits.max_cache_pixels
            || self.cache.len() > self.limits.max_cache_items
        {
            let Some(oldest) = self
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.cache.remove(&oldest) {
                self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
                self.cache_pixels = self.cache_pixels.saturating_sub(entry.pixels);
            }
        }
    }
}

enum CompletionEvent {
    Rendered {
        generation: u64,
        key: MediaKey,
        result: Result<CachedMedia, String>,
        local_version: Option<LocalImageVersion>,
    },
    ImagesChanged(HashSet<String>),
    Repaint,
}

fn spawn_job(executor: &BackgroundExecutor, completions: Arc<CompletionChannel>, job: Job) {
    executor
        .spawn(async move {
            let local_version = job.key.local_image().map(|source| source.version());
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render(&job)))
                .unwrap_or_else(
                    |_| Err(tr!("媒体渲染器崩溃", "Media renderer crashed").to_owned()),
                );
            completions.send(CompletionEvent::Rendered {
                generation: job.generation,
                key: job.key,
                result,
                local_version,
            });
        })
        .detach();
}

fn is_https_image_source(source: &str) -> bool {
    source
        .trim()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

fn render(job: &Job) -> Result<CachedMedia, String> {
    if job.key.source.len() > 512 * 1024 {
        return Err(tr!(
            "媒体源码超过渲染上限",
            "Media source exceeds the render limit"
        )
        .to_owned());
    }

    let base_dir = job.key.document_path.as_deref().and_then(Path::parent);
    let asset = if job.key.kind == MediaKind::Image && is_https_image_source(&job.key.source) {
        // Rich shares Reading's bounded HTTPS fetch and native decoder. Export
        // never reaches this module, so its offline policy is unchanged.
        let bytes = crate::media_remote::fetch_https_image(&job.key.source)
            .map_err(|error| error.to_string())?;
        image_asset_from_bytes(bytes).map_err(|error| error.to_string())?
    } else {
        render_asset_themed(
            &job.key.source,
            job.key.kind.asset_kind(),
            base_dir,
            AssetFormat::Png,
            job.key.theme,
        )
        .map_err(|error| error.to_string())?
    };
    let math_ink = (job.key.kind == MediaKind::Math)
        .then(|| default_math_ink(job.key.theme))
        .flatten();
    let decoded = decode_asset(asset, job.max_pixels, math_ink)?;
    if job.key.kind == MediaKind::Image {
        Ok(CachedMedia::Image(decoded.image))
    } else {
        Ok(CachedMedia::Bitmap(MediaBitmap {
            image: decoded.image,
            width: decoded.logical_width,
            height: decoded.logical_height,
        }))
    }
}

struct DecodedMedia {
    image: Arc<RenderImage>,
    logical_width: f32,
    logical_height: f32,
}

fn decode_image_error(error: impl std::fmt::Display) -> String {
    eprintln!("image decode failed: {error}");
    tr!("无法解码图片", "Could not decode the image").to_owned()
}

fn decode_asset(
    asset: RenderAsset,
    max_pixels: u64,
    math_ink: Option<[u8; 3]>,
) -> Result<DecodedMedia, String> {
    // Keep the localized format error at this layer, then share the decoder,
    // EXIF orientation, pixel budget and math-ink recoloring with Reading.
    let format = image::guess_format(&asset.bytes).map_err(decode_image_error)?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(trf!(
            "不支持的媒体格式：{format}",
            "Unsupported media format: {format}",
            format = format!("{format:?}")
        ));
    }

    let decoded = crate::rendering::image_decode::decode_render_asset(&asset, max_pixels, math_ink)
        .map_err(decode_image_error)?;
    let source_width = decoded.source_width;
    let source_height = decoded.source_height;
    let mut rgba = decoded.rgba;
    for pixel in rgba.as_chunks_mut::<4>().0 {
        // GPUI's RenderImage contract is BGRA while image decodes as RGBA.
        pixel.swap(0, 2);
    }

    let raster_width = rgba.width().max(1);
    let raster_height = rgba.height().max(1);
    let source_scale = if asset.pixel_scale.is_finite() && asset.pixel_scale > 0. {
        asset.pixel_scale
    } else {
        1.
    };
    let downscale_x = raster_width as f32 / source_width as f32;
    let downscale_y = raster_height as f32 / source_height as f32;
    let effective_scale_x = (source_scale * downscale_x).max(0.01);
    let effective_scale_y = (source_scale * downscale_y).max(0.01);

    let frame = image::Frame::new(rgba);
    let frames = std::iter::once(frame).collect::<Vec<_>>();
    Ok(DecodedMedia {
        image: Arc::new(RenderImage::new(frames)),
        logical_width: raster_width as f32 / effective_scale_x,
        logical_height: raster_height as f32 / effective_scale_y,
    })
}

fn default_math_ink(theme: AssetTheme) -> Option<[u8; 3]> {
    (theme == AssetTheme::Dark).then(|| {
        let color = Rgba::from(DocumentPalette::for_dark(true).body);
        [
            (color.r * 255.).round() as u8,
            (color.g * 255.).round() as u8,
            (color.b * 255.).round() as u8,
        ]
    })
}

fn transparent_render_image(width: u32, height: u32) -> RenderImage {
    let frame = image::Frame::new(image::RgbaImage::from_pixel(
        width.max(1),
        height.max(1),
        image::Rgba([0, 0, 0, 0]),
    ));
    RenderImage::new(std::iter::once(frame).collect::<Vec<_>>())
}

fn image_dimensions(image: &Arc<RenderImage>) -> (u32, u32) {
    let size = image.size(0);
    (size.width.0.max(0) as u32, size.height.0.max(0) as u32)
}

fn bitmap_from_image(image: Arc<RenderImage>) -> MediaBitmap {
    let (width, height) = image_dimensions(&image);
    MediaBitmap {
        image,
        width: width as f32,
        height: height as f32,
    }
}

fn cached_cost(media: &CachedMedia) -> (usize, u64) {
    let image = match media {
        CachedMedia::Image(image) => image,
        CachedMedia::Bitmap(bitmap) => &bitmap.image,
    };
    let bytes = image.as_bytes(0).map(<[u8]>::len).unwrap_or(0);
    let (width, height) = image_dimensions(image);
    (bytes, u64::from(width) * u64::from(height))
}

fn sanitize_limits(mut limits: MediaLimits) -> MediaLimits {
    limits.max_cache_bytes = limits.max_cache_bytes.max(1);
    limits.max_cache_pixels = limits.max_cache_pixels.max(1);
    limits.max_cache_items = limits.max_cache_items.max(1);
    limits.max_jobs = limits.max_jobs.max(1);
    limits.max_concurrent_jobs = limits.max_concurrent_jobs.clamp(1, limits.max_jobs);
    limits
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A tiny single-consumer async queue. It avoids adding a dependency while
/// letting one UI task wake exactly when a renderer completion is posted.
struct CompletionChannel {
    inner: Mutex<CompletionChannelState>,
}

struct CompletionChannelState {
    items: VecDeque<CompletionEvent>,
    waker: Option<Waker>,
    closed: bool,
}

impl CompletionChannel {
    fn new() -> Self {
        Self {
            inner: Mutex::new(CompletionChannelState {
                items: VecDeque::new(),
                waker: None,
                closed: false,
            }),
        }
    }

    fn send(&self, completion: CompletionEvent) -> bool {
        let waker = {
            let mut state = lock(&self.inner);
            if state.closed {
                return false;
            }
            state.items.push_back(completion);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    fn close(&self) {
        let waker = {
            let mut state = lock(&self.inner);
            state.closed = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn recv(&self) -> RecvCompletion<'_> {
        RecvCompletion { channel: self }
    }
}

struct RecvCompletion<'a> {
    channel: &'a CompletionChannel,
}

impl Future for RecvCompletion<'_> {
    type Output = Option<CompletionEvent>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.channel.inner);
        if let Some(completion) = state.items.pop_front() {
            return Poll::Ready(Some(completion));
        }
        if state.closed {
            return Poll::Ready(None);
        }
        let replace = state
            .waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(cx.waker()));
        if replace {
            state.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl fmt::Debug for NativeMediaProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeMediaProvider")
            .field("limits", &lock(&self.inner.state).limits)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::DynamicImage;

    use super::*;

    fn png_asset(width: u32, height: u32, pixel_scale: f32) -> RenderAsset {
        let source = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([10, 20, 30, 255]),
        ));
        let mut png = Cursor::new(Vec::new());
        source
            .write_to(&mut png, ImageFormat::Png)
            .expect("encode PNG");
        RenderAsset {
            bytes: png.into_inner(),
            mime: "image/png",
            pixel_scale,
            width,
            height,
        }
    }

    fn jpeg_with_orientation(width: u32, height: u32, orientation: u16) -> RenderAsset {
        let source = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([10, 20, 30, 255]),
        ));
        let mut jpeg = Cursor::new(Vec::new());
        source
            .write_to(&mut jpeg, ImageFormat::Jpeg)
            .expect("encode JPEG");
        let jpeg = jpeg.into_inner();

        // Minimal little-endian EXIF APP1 segment carrying only IFD0 tag 0x0112.
        let mut exif = vec![0xFF, 0xE1, 0x00, 0x22];
        exif.extend_from_slice(b"Exif\0\0");
        exif.extend_from_slice(&[b'I', b'I', 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00]);
        exif.extend_from_slice(&[0x01, 0x00]);
        exif.extend_from_slice(&[0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00]);
        exif.extend_from_slice(&orientation.to_le_bytes());
        exif.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let mut bytes = Vec::with_capacity(jpeg.len() + exif.len());
        bytes.extend_from_slice(&jpeg[..2]);
        bytes.extend_from_slice(&exif);
        bytes.extend_from_slice(&jpeg[2..]);
        RenderAsset {
            bytes,
            mime: "image/jpeg",
            pixel_scale: 1.0,
            width,
            height,
        }
    }

    fn bitmap(image: Arc<RenderImage>) -> CachedMedia {
        CachedMedia::Bitmap(MediaBitmap {
            image,
            width: 1.,
            height: 1.,
        })
    }

    #[test]
    fn only_https_image_sources_take_the_remote_fetch_path() {
        assert!(is_https_image_source(
            "https://miaoyan.app/assets/notes/liaozhai.jpg"
        ));
        assert!(is_https_image_source("  HTTPS://example.com/a.png  "));
        assert!(!is_https_image_source("http://example.com/a.png"));
        assert!(!is_https_image_source("file:///etc/passwd"));
        assert!(!is_https_image_source("data:image/png;base64,AAAA"));
        assert!(!is_https_image_source("/i/local.png"));
        assert!(!is_https_image_source("assets/local.png"));
    }

    #[test]
    fn decodes_png_into_gpui_bgra_layout() {
        let image = decode_asset(png_asset(2, 1, 1.0), DEFAULT_LIMITS.max_cache_pixels, None)
            .expect("decode PNG");
        assert_eq!(image_dimensions(&image.image), (2, 1));
        assert_eq!(
            image.image.as_bytes(0).expect("frame bytes"),
            &[30, 20, 10, 255, 30, 20, 10, 255]
        );
    }

    #[test]
    fn bitmap_dimensions_are_logical_after_scale_and_downsample() {
        let decoded = decode_asset(png_asset(8, 4, 2.0), 2, None).expect("decode scaled PNG");
        assert_eq!(image_dimensions(&decoded.image), (2, 1));
        assert_eq!((decoded.logical_width, decoded.logical_height), (4., 2.));
    }

    #[test]
    fn decode_matches_the_shared_reader_pipeline_and_pixel_budget() {
        let png = png_asset(8, 4, 2.0);
        let shared =
            crate::rendering::image_decode::decode_render_asset(&png, 8, None).expect("shared PNG");
        assert_eq!((shared.source_width, shared.source_height), (8, 4));
        let media = decode_asset(png, 8, None).expect("media PNG");
        assert_eq!(
            image_dimensions(&media.image),
            (shared.rgba.width(), shared.rgba.height())
        );
        assert!(u64::from(shared.rgba.width()) * u64::from(shared.rgba.height()) <= 8);

        // EXIF Rotate90: both paths must measure the oriented 4x8 source.
        let rotated = jpeg_with_orientation(8, 4, 6);
        let shared = crate::rendering::image_decode::decode_render_asset(&rotated, 8, None)
            .expect("shared oriented JPEG");
        assert_eq!((shared.source_width, shared.source_height), (4, 8));
        let media = decode_asset(rotated, 8, None).expect("media oriented JPEG");
        assert_eq!(
            image_dimensions(&media.image),
            (shared.rgba.width(), shared.rgba.height())
        );
        assert_eq!(
            (media.logical_width, media.logical_height),
            (shared.source_width as f32, shared.source_height as f32)
        );
    }

    #[test]
    fn dark_math_ink_matches_the_document_body_palette() {
        assert_eq!(default_math_ink(AssetTheme::Light), None);
        let body = Rgba::from(DocumentPalette::for_dark(true).body);
        let expected = [
            (body.r * 255.).round() as u8,
            (body.g * 255.).round() as u8,
            (body.b * 255.).round() as u8,
        ];
        assert_eq!(default_math_ink(AssetTheme::Dark), Some(expected));
    }

    #[test]
    fn math_recoloring_preserves_alpha_and_explicit_attributes() {
        let mut rgba = image::RgbaImage::from_raw(
            3,
            1,
            vec![
                0, 0, 0, 96, // default black ink
                255, 0, 0, 128, // explicit red attribute
                17, 17, 17, 255, // not part of the default black ink range
            ],
        )
        .expect("RGBA fixture");
        let ink = default_math_ink(AssetTheme::Dark).expect("dark ink");
        crate::rendering::image_decode::recolor_math_ink(&mut rgba, ink);
        assert_eq!(rgba.get_pixel(0, 0).0, [ink[0], ink[1], ink[2], 96]);
        assert_eq!(rgba.get_pixel(1, 0).0, [255, 0, 0, 128]);
        assert_eq!(rgba.get_pixel(2, 0).0, [17, 17, 17, 255]);
    }

    #[test]
    fn rendered_explicit_math_color_survives_dark_ink_replacement() {
        let asset = render_asset_themed(
            r"\textcolor{#ff0000}{x} + y",
            AssetKind::Math,
            None,
            AssetFormat::Png,
            AssetTheme::Dark,
        )
        .expect("explicit colored math");
        let decoded = decode_asset(
            asset,
            DEFAULT_LIMITS.max_cache_pixels,
            default_math_ink(AssetTheme::Dark),
        )
        .expect("decode themed math");
        let bytes = decoded.image.as_bytes(0).expect("math pixels");
        let has_explicit_red = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0] < 40 && pixel[1] < 40 && pixel[2] > 150 && pixel[3] > 0);
        assert!(has_explicit_red, "explicit red math ink must be preserved");
    }

    #[test]
    fn renders_math_and_every_diagram_kind_off_the_ui_path() {
        let cases = [
            (
                MediaKind::Math,
                r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}".to_owned(),
            ),
            (
                MediaKind::Mermaid,
                "flowchart LR\nA[Inkling] --> B[Rich]".to_owned(),
            ),
            (
                MediaKind::PlantUml,
                "@startuml\nparticipant A\nparticipant B\nA -> B: Message\n@enduml".to_owned(),
            ),
            (
                MediaKind::Markmap,
                "# Plan\n## Rich\n- Native\n## Reader\n- Offline".to_owned(),
            ),
        ];
        for (kind, source) in cases {
            let key = MediaKey::new(kind, &source, None, AssetTheme::Dark);
            let media = render(&Job::new(&key, 0)).expect("native media bitmap");
            let CachedMedia::Bitmap(media) = media else {
                panic!("{kind:?} must be a bitmap");
            };
            assert!(
                media.width > 0. && media.height > 0.,
                "{kind:?} has logical dimensions"
            );
        }
    }

    #[test]
    fn malformed_and_unsafe_images_are_ordinary_errors() {
        let insecure = MediaKey::new(
            MediaKind::Image,
            "http://example.com/a.png",
            None,
            AssetTheme::Light,
        );
        assert!(render(&Job::new(&insecure, 0)).is_err());

        let malformed = decode_asset(
            RenderAsset {
                bytes: b"not an image".to_vec(),
                mime: "image/png",
                pixel_scale: 1.0,
                width: 0,
                height: 0,
            },
            DEFAULT_LIMITS.max_cache_pixels,
            None,
        );
        assert!(malformed.is_err());
    }

    #[test]
    fn cache_keys_include_document_path_kind_source_and_theme() {
        let first = MediaKey::new(
            MediaKind::Image,
            "asset.png",
            Some(Path::new("/notes/first.md")),
            AssetTheme::Light,
        );
        let second = MediaKey::new(
            MediaKind::Image,
            "asset.png",
            Some(Path::new("/notes/second.md")),
            AssetTheme::Light,
        );
        let math = MediaKey::new(
            MediaKind::Math,
            "asset.png",
            Some(Path::new("/notes/first.md")),
            AssetTheme::Light,
        );
        let dark_math = MediaKey::new(
            MediaKind::Math,
            "asset.png",
            Some(Path::new("/notes/first.md")),
            AssetTheme::Dark,
        );
        let dark_image = MediaKey::new(
            MediaKind::Image,
            "asset.png",
            Some(Path::new("/notes/first.md")),
            AssetTheme::Dark,
        );
        assert_ne!(first, second);
        assert_ne!(first, math);
        assert_ne!(math, dark_math);
        assert_eq!(first, dark_image, "plain images are theme independent");
    }

    #[test]
    fn theme_switch_invalidates_themed_cache_and_queued_work() {
        let mut state = CacheState::new(DEFAULT_LIMITS);
        let image_key = MediaKey::new(MediaKind::Image, "asset.png", None, AssetTheme::Light);
        let math_key = MediaKey::new(MediaKind::Math, r"x^2", None, AssetTheme::Light);
        state.insert_ready(image_key.clone(), bitmap(Arc::new(empty_render_image())));
        state.insert_ready(math_key.clone(), bitmap(Arc::new(empty_render_image())));
        state.pending.insert(math_key.clone());
        state.queue.push_back(Job::new(&math_key, state.generation));

        assert!(state.switch_theme(AssetTheme::Dark));
        assert!(!state.switch_theme(AssetTheme::Dark));
        assert!(state.cache.contains_key(&image_key));
        assert!(!state.cache.contains_key(&math_key));
        assert!(state.queue.is_empty());
        assert!(!state.pending.contains(&math_key));
    }

    #[test]
    fn theme_switch_reuses_geometry_with_a_transparent_placeholder() {
        let mut state = CacheState::new(DEFAULT_LIMITS);
        let light = MediaKey::new(MediaKind::Math, r"x^2", None, AssetTheme::Light);
        let rendered = MediaBitmap {
            image: Arc::new(sized_render_image(8, 4, [220, 40, 20, 255])),
            width: 320.,
            height: 160.,
        };
        state.insert_ready(light.clone(), CachedMedia::Bitmap(rendered));

        assert!(state.switch_theme(AssetTheme::Dark));
        assert!(!state.cache.contains_key(&light), "old colors are dropped");

        let dark = MediaKey::new(MediaKind::Math, r"x^2", None, AssetTheme::Dark);
        let placeholder = state
            .ensure_placeholder(&dark)
            .expect("theme footprint retains the old logical size");
        let CachedMedia::Bitmap(placeholder) = placeholder else {
            panic!("math placeholders stay logical bitmaps");
        };
        assert_eq!(image_dimensions(&placeholder.image), (1, 1));
        assert_eq!((placeholder.width, placeholder.height), (320., 160.));
        assert!(
            placeholder
                .image
                .as_bytes(0)
                .is_some_and(|bytes| bytes.iter().all(|byte| *byte == 0)),
            "the stand-in must not paint the previous theme's colors"
        );
        assert!(matches!(state.lookup(&dark), Lookup::Placeholder(_)));
        assert!(
            state
                .cache
                .get(&dark)
                .is_some_and(|entry| entry.placeholder),
            "repeated layout measurements reuse the same reserved raster"
        );
    }

    #[test]
    fn failed_themed_render_keeps_the_reserved_footprint() {
        let mut state = CacheState::new(DEFAULT_LIMITS);
        let light = MediaKey::new(MediaKind::Mermaid, "flowchart LR", None, AssetTheme::Light);
        state.insert_ready(
            light,
            CachedMedia::Bitmap(MediaBitmap {
                image: Arc::new(sized_render_image(10, 6, [10, 10, 10, 255])),
                width: 500.,
                height: 300.,
            }),
        );
        state.switch_theme(AssetTheme::Dark);
        let dark = MediaKey::new(MediaKind::Mermaid, "flowchart LR", None, AssetTheme::Dark);
        state.ensure_placeholder(&dark).expect("placeholder");
        state.insert_failure(dark.clone());

        let Lookup::FreshFailure(Some(CachedMedia::Bitmap(media))) = state.lookup(&dark) else {
            panic!("a failed render should retain transparent geometry");
        };
        assert_eq!(image_dimensions(&media.image), (1, 1));
        assert_eq!((media.width, media.height), (500., 300.));
    }

    #[test]
    fn stale_theme_render_results_are_discarded() {
        let mut state = CacheState::new(DEFAULT_LIMITS);
        let old_generation = state.generation;
        let key = MediaKey::new(MediaKind::Math, r"x^2", None, AssetTheme::Light);
        state.switch_theme(AssetTheme::Dark);
        assert!(!state.finish(
            old_generation,
            key.clone(),
            Ok(bitmap(Arc::new(empty_render_image()))),
        ));
        assert!(!state.cache.contains_key(&key));

        let current = MediaKey::new(MediaKind::Math, r"x^2", None, AssetTheme::Dark);
        assert!(state.finish(
            state.generation,
            current.clone(),
            Ok(bitmap(Arc::new(empty_render_image()))),
        ));
        assert!(state.cache.contains_key(&current));
    }

    #[test]
    fn cache_enforces_item_bound() {
        let mut limits = DEFAULT_LIMITS;
        limits.max_cache_items = 2;
        let mut state = CacheState::new(limits);
        for source in ["a.png", "b.png", "c.png"] {
            let key = MediaKey::new(MediaKind::Image, source, None, AssetTheme::Light);
            let frame = image::Frame::new(image::RgbaImage::from_pixel(
                1,
                1,
                image::Rgba([0, 0, 0, 0]),
            ));
            let frames = std::iter::once(frame).collect::<Vec<_>>();
            state.insert_ready(key, CachedMedia::Image(Arc::new(RenderImage::new(frames))));
        }
        assert_eq!(state.cache.len(), 2);
    }

    fn sized_render_image(width: u32, height: u32, rgba: [u8; 4]) -> RenderImage {
        let frame = image::Frame::new(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba(rgba),
        ));
        RenderImage::new(std::iter::once(frame).collect::<Vec<_>>())
    }

    fn empty_render_image() -> RenderImage {
        sized_render_image(1, 1, [0, 0, 0, 0])
    }
}
