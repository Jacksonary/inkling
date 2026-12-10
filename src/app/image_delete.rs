//! Recycle an unreferenced imported image after its Markdown deletion saves.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Seek},
    path::{Path, PathBuf},
};

use gpui::{App, AppContext, Context, Window};
use pulldown_cmark::{Event, Tag};

use super::Inkling;
use crate::{
    assets,
    document::{Document, DocumentKind},
    rendering::{
        html_image_preview, image_syntax, local_image_path,
        markdown_input::{PositionedEvent, PositionedMarkdown, with_reference_protection_fragment},
        markdown_targets::target_start,
    },
    workspace,
};

#[derive(Default)]
pub(super) struct ImageDeletions {
    /// Images whose last live reference this note deleted, keyed by the
    /// canonical note path that owns the asset sidecar. The owner is part of
    /// the state so a rename or Save As can never redirect cleanup at the
    /// previous note's files.
    pending: BTreeMap<PathBuf, PendingImages>,
    undo: Vec<RecycledImage>,
}

#[derive(Default)]
struct PendingImages {
    /// Everything queued for this note, including edits not yet written.
    all: BTreeSet<PathBuf>,
    /// The subset covered by a successful durable save. Only these may be
    /// recycled, because an editor buffer alone is not a durable commit.
    durable: BTreeSet<PathBuf>,
    /// Revision of the newest save that proved `durable` remains
    /// unreferenced on disk.
    durable_revision: Option<u64>,
}

impl PendingImages {
    fn is_empty(&self) -> bool {
        self.all.is_empty()
    }
}

#[derive(Default)]
pub(super) struct ImageCleanupOutcome {
    pub(super) recycled: Vec<RecycledImage>,
    pub(super) failures: Vec<(PathBuf, io::Error)>,
}

/// Candidate snapshot for one durable write.
pub(super) struct ImageCleanupPlan {
    pub(super) note: PathBuf,
    pub(super) root: Option<PathBuf>,
    pub(super) candidates: BTreeSet<PathBuf>,
}

/// Whether every candidate could be checked against the saved text, the rest
/// of the disk, and every open note.
pub(super) enum ImageScan {
    Complete {
        note: PathBuf,
        /// The snapshot this scan covers. Every item in `checked` is safe to
        /// forget once the live open-note recheck has run.
        checked: BTreeSet<PathBuf>,
        /// Snapshot entries that still have no reference in the saved text or
        /// any other note on disk.
        unreferenced: BTreeSet<PathBuf>,
    },
    /// The scan could not reach a conclusion; retain every candidate for a
    /// later safe retry.
    Incomplete {
        note: PathBuf,
        checked: BTreeSet<PathBuf>,
    },
}

impl ImageScan {
    fn note(&self) -> &Path {
        match self {
            Self::Complete { note, .. } | Self::Incomplete { note, .. } => note,
        }
    }

    fn checked(&self) -> &BTreeSet<PathBuf> {
        match self {
            Self::Complete { checked, .. } | Self::Incomplete { checked, .. } => checked,
        }
    }
}

impl ImageCleanupPlan {
    /// Runs the blocking reference scan on a successful saved snapshot.
    pub(super) fn scan(self, saved: &str) -> ImageScan {
        let Self {
            note,
            root,
            candidates,
        } = self;
        let checked = candidates.clone();
        let mut unreferenced = candidates;
        // A file that is no longer inside this note's managed asset folder is
        // outside this cleanup's ownership; dropping it from the checked
        // snapshot follows the same rule as the live path check.
        unreferenced.retain(|path| is_managed_file(&note, path));
        remove_referenced_assets(&note, saved, &mut unreferenced);
        if unreferenced.is_empty() {
            return ImageScan::Complete {
                note,
                checked,
                unreferenced,
            };
        }
        let root = root
            .filter(|root| note.starts_with(root.as_path()))
            .or_else(|| note.parent().map(Path::to_path_buf));
        let Some(root) = root.and_then(|root| root.canonicalize().ok()) else {
            return ImageScan::Incomplete { note, checked };
        };
        // Explorer's scan omits hidden paths and reports partial results at
        // the entry cap. Hidden notes still count, and an incomplete check
        // keeps files for a later safe retry.
        if check_other_notes(root, &note, &mut unreferenced).is_err() {
            return ImageScan::Incomplete { note, checked };
        }
        ImageScan::Complete {
            note,
            checked,
            unreferenced,
        }
    }

    /// Re-reads the note's durable disk text before a retry. A dirty buffer is
    /// still checked separately against every open editor.
    pub(super) fn scan_disk(self) -> ImageScan {
        let note = self.note.clone();
        if let Ok((_, saved)) = Document::open(&note) {
            self.scan(&saved)
        } else {
            ImageScan::Incomplete {
                note,
                checked: self.candidates,
            }
        }
    }
}

impl ImageDeletions {
    pub(super) fn queue(&mut self, note: &Path, asset: PathBuf) {
        self.pending
            .entry(note.to_path_buf())
            .or_default()
            .all
            .insert(asset);
    }

    fn snapshot_all(&self, note: &Path) -> BTreeSet<PathBuf> {
        self.pending
            .get(note)
            .map_or_else(BTreeSet::new, |pending| pending.all.clone())
    }

    fn durable_snapshot(&self, note: &Path) -> BTreeSet<PathBuf> {
        let Some(pending) = self.pending.get(note) else {
            return BTreeSet::new();
        };
        if pending.durable_revision.is_none() {
            return BTreeSet::new();
        }
        pending
            .durable
            .intersection(&pending.all)
            .cloned()
            .collect()
    }

    fn mark_durable(&mut self, note: &Path, revision: u64, checked: &BTreeSet<PathBuf>) {
        {
            let Some(pending) = self.pending.get_mut(note) else {
                return;
            };
            let eligible = checked
                .iter()
                .filter(|asset| pending.all.contains(*asset))
                .cloned()
                .collect::<Vec<_>>();
            pending.durable.extend(eligible);
            pending.durable_revision = Some(revision);
        }
        self.prune_note(note);
    }

    /// Revokes durable proof for `note` while keeping every queued candidate
    /// pending. A committed save whose directory sync was not confirmed must
    /// not authorize recycling until a later durable save proves the snapshot
    /// again.
    pub(super) fn invalidate_durable(&mut self, note: &Path) {
        if let Some(pending) = self.pending.get_mut(note) {
            pending.durable.clear();
        }
        self.prune_note(note);
    }

    fn remove(&mut self, note: &Path, asset: &Path) {
        if let Some(pending) = self.pending.get_mut(note) {
            pending.all.remove(asset);
            pending.durable.remove(asset);
        }
        self.prune_note(note);
    }

    fn retain_pending(&mut self, note: &Path, keep: &BTreeSet<PathBuf>) {
        if let Some(pending) = self.pending.get_mut(note) {
            pending.all.retain(|asset| keep.contains(asset));
            pending.durable.retain(|asset| keep.contains(asset));
        }
        self.prune_note(note);
    }

    fn retain_note(&mut self, note: &Path) {
        self.pending.retain(|owner, _| owner.as_path() == note);
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
    }

    pub(super) fn pending_for(&self, note: &Path) -> BTreeSet<PathBuf> {
        self.pending
            .get(note)
            .map_or_else(BTreeSet::new, |pending| pending.all.clone())
    }

    fn prune_note(&mut self, note: &Path) {
        if self.pending.get(note).is_some_and(PendingImages::is_empty) {
            self.pending.remove(note);
        } else if let Some(pending) = self.pending.get_mut(note)
            && pending.durable.is_empty()
        {
            pending.durable_revision = None;
        }
    }
}

impl Inkling {
    pub(super) fn queue_image_deletion(&mut self, index: usize, source: &str, cx: &App) {
        let tab = &mut self.tabs[index];
        let Some(note) = tab.document.as_ref().map(|document| document.path.clone()) else {
            return;
        };
        let Some(asset) = managed_asset(&note, source) else {
            return;
        };
        // A subsequent keyboard edit removing some other occurrence must
        // never initiate cleanup of a file retained by this action.
        if !has_reference(&note, &tab.persistable_text(cx), &asset) {
            tab.image_deletions.retain_note(&note);
            tab.image_deletions.queue(&note, asset);
        }
    }

    /// Snapshots pending deletions for a direct save. Save As keeps the old
    /// base untouched and is handled separately by `retain_image_deletion_base`.
    pub(super) fn image_deletion_plan(&self, index: usize) -> Option<ImageCleanupPlan> {
        let tab = self.tabs.get(index)?;
        let note = tab.document.as_ref()?.path.clone();
        if tab.force_save_as || tab.external_changed {
            return None;
        }
        let candidates = tab.image_deletions.snapshot_all(&note);
        (!candidates.is_empty()).then(|| ImageCleanupPlan {
            note,
            root: self.folder.clone(),
            candidates,
        })
    }

    /// Drops candidates owned by a previous note base after a rename or Save
    /// As. Files are left in place: safety beats cleanup when ownership moved.
    pub(super) fn retain_image_deletion_base(&mut self, index: usize) {
        if let Some(note) = self.tabs[index].path().map(Path::to_owned) {
            self.tabs[index].image_deletions.retain_note(&note);
        } else {
            self.tabs[index].image_deletions.clear_pending();
        }
    }

    /// Completes the durable save that produced `scan`. Temporary blocks keep
    /// the candidates durable and pending so a safe event can retry them.
    pub(super) fn finish_image_deletions(
        &mut self,
        index: usize,
        saved_revision: u64,
        scan: ImageScan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_image_deletions_with(
            index,
            saved_revision,
            scan,
            window,
            cx,
            workspace::recycle_image_file,
        );
    }

    pub(super) fn finish_image_deletions_with(
        &mut self,
        index: usize,
        saved_revision: u64,
        scan: ImageScan,
        window: &mut Window,
        cx: &mut Context<Self>,
        recycle: impl Fn(&Path) -> io::Result<()>,
    ) {
        let Some(note) = self.tabs[index]
            .document
            .as_ref()
            .map(|document| document.path.clone())
        else {
            return;
        };
        // The scan belongs to the durable text of this write. Never apply it
        // to a different note base; a rename or Save As must leave those
        // files alone.
        if scan.note() != note.as_path() {
            self.tabs[index].image_deletions.retain_note(&note);
            return;
        }
        if self.tabs[index].committed_disk_revision != saved_revision {
            // A newer save owns the current disk snapshot. Do not recreate
            // durable proof for an older scan: an uncertain save has revoked
            // that proof until another durable write proves the snapshot.
            return;
        }
        self.tabs[index].image_deletions.retain_note(&note);
        // The write that produced this scan succeeded durably, so this
        // snapshot may authorize cleanup even when a temporary
        // import/conflict/busy state prevents moving files now.
        self.tabs[index]
            .image_deletions
            .mark_durable(&note, saved_revision, scan.checked());
        if self.tabs[index].force_save_as
            || self.tabs[index].external_changed
            || self.image_imports_inflight != 0
        {
            // Leave candidates durable and pending. Import completion and the
            // next successful save are the safe retry points.
            return;
        }
        let open_notes: Vec<_> = self
            .tabs
            .iter()
            .filter(|tab| tab.document_kind() == DocumentKind::Markdown)
            .filter_map(|tab| Some((tab.path()?.to_owned(), tab.persistable_text(cx))))
            .collect();
        let outcome = apply_image_cleanup(
            &mut self.tabs[index].image_deletions,
            &note,
            scan,
            &open_notes,
            recycle,
        );
        self.tabs[index]
            .image_deletions
            .undo
            .extend(outcome.recycled);
        for (_, error) in outcome.failures {
            // The candidate remains queued for a later safe event. Alerting is
            // useful because the link is already gone from a durable save.
            self.show_alert(
                trf!("无法移到{destination}", "Couldn't move to {destination}", destination = workspace::recycle_destination()),
                trf!("图片链接已删除，文件仍在原位置。\n\n{error}", "The image link was removed; the file is still in its original location.\n\n{error}", error = error),
                window,
                cx,
            );
        }
    }

    /// Plans a retry only for candidates proven by a durable save while the
    /// tab is not saving, conflicted, or forced Save As. Returns one snapshot
    /// per eligible tab; the caller performs the blocking scan.
    pub(super) fn retry_image_deletion_plans(&self) -> Vec<(u64, ImageCleanupPlan)> {
        if self.image_imports_inflight != 0 {
            return Vec::new();
        }
        self.tabs
            .iter()
            .filter_map(|tab| {
                if tab.saving || tab.force_save_as || tab.external_changed {
                    return None;
                }
                if tab.document_kind() != DocumentKind::Markdown {
                    return None;
                }
                let note = tab.document.as_ref()?.path.clone();
                let candidates = tab.image_deletions.durable_snapshot(&note);
                if candidates.is_empty() {
                    return None;
                }
                Some((
                    tab.id,
                    ImageCleanupPlan {
                        note,
                        root: self.folder.clone(),
                        candidates,
                    },
                ))
            })
            .collect()
    }

    /// Safe retry point for import completion and other settled operations.
    pub(super) fn retry_image_deletions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A rename or Save As may have moved a tab away from the base that
        // queued its candidates while no save or import was running. Forget
        // those stale entries instead of ever recycling through a new base.
        for tab in &mut self.tabs {
            let note = tab.path().map(Path::to_owned);
            if let Some(note) = note {
                tab.image_deletions.retain_note(&note);
            } else {
                tab.image_deletions.clear_pending();
            }
        }
        for (id, plan) in self.retry_image_deletion_plans() {
            // Bind the durable revision at plan time. If a newer save
            // commits while this disk scan runs, its completion owns the
            // decision and this stale scan must not apply.
            let Some(index) = self.tab_index(id) else {
                continue;
            };
            let saved_revision = self.tabs[index].committed_disk_revision;
            let scan = cx.background_spawn(async move { plan.scan_disk() });
            cx.spawn_in(window, async move |this, cx| {
                let scan = scan.await;
                _ = cx.update(|window, cx| {
                    _ = this.update(cx, |this, cx| {
                        let Some(index) = this.tab_index(id) else {
                            return;
                        };
                        this.finish_image_deletions(index, saved_revision, scan, window, cx);
                    });
                });
            })
            .detach();
        }
    }

    pub(super) fn restore_deleted_images(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[index];
        let Some(note) = tab.path().map(Path::to_owned) else {
            return;
        };
        tab.image_deletions.retain_note(&note);
        if tab.image_deletions.pending_for(&note).is_empty() && tab.image_deletions.undo.is_empty()
        {
            return;
        }
        let text = tab.persistable_text(cx);
        let mut unreferenced = tab
            .image_deletions
            .pending_for(&note)
            .into_iter()
            .chain(
                tab.image_deletions
                    .undo
                    .iter()
                    .map(|image| image.path.clone()),
            )
            .collect::<BTreeSet<_>>();
        remove_referenced_assets(&note, &text, &mut unreferenced);
        tab.image_deletions.retain_pending(&note, &unreferenced);
        let images = tab
            .image_deletions
            .undo
            .extract_if(.., |image| !unreferenced.contains(&image.path))
            .collect::<Vec<_>>();
        if images.is_empty() {
            return;
        }
        let id = tab.id;
        self.image_restores_inflight += 1;
        let restore_note = note.clone();
        let restore = cx.background_spawn(async move {
            // Recovery writes into the same `<note>.assets` directory as
            // imports; hold the per-directory lock so a concurrent import's
            // created diff cannot claim this restored file.
            let asset_dir = restore_note
                .parent()
                .map(|parent| parent.join(assets::asset_directory_name(&restore_note)));
            let dir_lock = asset_dir.as_deref().map(super::image_import_dir_lock);
            let _guard = dir_lock
                .as_ref()
                .map(|lock| lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
            images
                .into_iter()
                .filter_map(|mut image| image.restore().err().map(|error| (image, error)))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let failures = restore.await;
            _ = cx.update(|window, cx| {
                _ = this.update(cx, |this, cx| {
                    this.image_restores_inflight -= 1;
                    if let Some(index) = this.tab_index(id) {
                        if let Some((_, error)) = failures.first() {
                            this.show_alert(
                                tr!("无法恢复图片文件", "Couldn't restore the image file"),
                                trf!(
                                    "图片链接已恢复，可从系统的{destination}中恢复文件。\n\n{error}",
                                    "The image link was restored. You can recover the file from the {destination}.\n\n{error}",
                                    destination = workspace::recycle_destination(),
                                    error = error,
                                ),
                                window,
                                cx,
                            );
                        }
                        this.tabs[index]
                            .image_deletions
                            .undo
                            .extend(failures.into_iter().map(|(image, _)| image));
                        let editor = this.tabs[index].editor.clone();
                        editor.update(cx, |editor, cx| editor.refresh_image_media(cx));
                        if let Some(host) = this.reader.as_ref().filter(|host| host.tab_id == id) {
                            host.entity
                                .update(cx, |reader, cx| reader.refresh_image_media(cx));
                        }
                    }
                    this.try_finish_quit(window, cx);
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

/// Applies one completed scan to the note's pending set. `recycle` is injected
/// so tests can use a temporary fake instead of the user's real trash.
pub(super) fn apply_image_cleanup(
    deletions: &mut ImageDeletions,
    note: &Path,
    scan: ImageScan,
    open_notes: &[(PathBuf, String)],
    recycle: impl Fn(&Path) -> io::Result<()>,
) -> ImageCleanupOutcome {
    deletions.retain_note(note);
    let ImageScan::Complete {
        note: scanned_note,
        checked,
        mut unreferenced,
    } = scan
    else {
        return ImageCleanupOutcome::default();
    };
    if scanned_note.as_path() != note {
        return ImageCleanupOutcome::default();
    }
    let still_pending = deletions.pending_for(note);
    unreferenced.retain(|asset| still_pending.contains(asset));
    // Open editors may have changed after the disk scan, including this note
    // when newer typing arrived while the write was running.
    for (path, text) in open_notes {
        remove_referenced_assets(path, text, &mut unreferenced);
        if unreferenced.is_empty() {
            break;
        }
    }
    let mut outcome = ImageCleanupOutcome::default();
    for asset in checked {
        if !still_pending.contains(&asset) {
            continue;
        }
        if !unreferenced.contains(&asset) {
            // Still referenced (or no longer a managed file): genuinely safe
            // to forget without moving anything.
            deletions.remove(note, &asset);
            continue;
        }
        match RecycledImage::new(asset.clone(), &recycle) {
            Ok(image) => {
                deletions.remove(note, &asset);
                outcome.recycled.push(image);
            }
            // The file is already gone; there is nothing left to recycle.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                deletions.remove(note, &asset);
            }
            // Retain this candidate for a later safe event.
            Err(error) => outcome.failures.push((asset, error)),
        }
    }
    outcome
}

fn managed_asset(note: &Path, source: &str) -> Option<PathBuf> {
    let path = local_image_path(source, note.parent()).ok()?;
    if !is_managed_file(note, &path) {
        return None;
    }
    path.canonicalize().ok()
}

fn is_managed_file(note: &Path, path: &Path) -> bool {
    let Some(note_dir) = note.parent() else {
        return false;
    };
    let expected = note_dir.join(assets::asset_directory_name(note));
    let Some(parent) = path.parent() else {
        return false;
    };
    if !fs::symlink_metadata(&expected).is_ok_and(|metadata| metadata.is_dir())
        || !fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir())
        || !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
    {
        return false;
    }
    expected
        .canonicalize()
        .ok()
        .zip(parent.canonicalize().ok())
        .is_some_and(|(expected, parent)| expected == parent)
}

/// Test and inspection helper for a one-shot scan. Production cleanup uses
/// `ImageCleanupPlan::scan` so an incomplete scan can be distinguished from a
/// genuine all-referenced result and retained for retry.
#[cfg(test)]
pub(super) fn unreferenced_assets(
    note: &Path,
    saved: &str,
    root: Option<&Path>,
    assets: BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    let plan = ImageCleanupPlan {
        note: note.to_path_buf(),
        root: root.map(Path::to_path_buf),
        candidates: assets,
    };
    match plan.scan(saved) {
        ImageScan::Complete { unreferenced, .. } => unreferenced,
        ImageScan::Incomplete { .. } => BTreeSet::new(),
    }
}

fn check_other_notes(root: PathBuf, note: &Path, assets: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    // Explorer's scan omits hidden paths and reports partial results at the
    // entry cap. Hidden notes still count, and an incomplete check keeps files.
    const MAX_ENTRIES: usize = 50_000;
    const MAX_DEPTH: usize = 64;
    let mut seen = 0;
    let mut directories = vec![(root, 0)];
    while let Some((directory, depth)) = directories.pop() {
        if depth > MAX_DEPTH {
            return Err(io::Error::other(tr!(
                "图片引用查找超出文件夹层级限制",
                "Image reference search exceeded the folder depth limit"
            )));
        }
        for entry in fs::read_dir(directory)? {
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err(io::Error::other(tr!(
                    "图片引用查找超出文件数量限制",
                    "Image reference search exceeded the file count limit"
                )));
            }
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                directories.push((path, depth + 1));
            } else if kind.is_file()
                && path != note
                && DocumentKind::from_path(&path) == Some(DocumentKind::Markdown)
            {
                let (_, text) = Document::open(&path)?;
                remove_referenced_assets(&path, &text, assets);
                if assets.is_empty() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

pub(super) fn has_reference(note: &Path, text: &str, asset: &Path) -> bool {
    scan_reference_sources(text, |source| {
        visit_local_paths(note, source, |path| path == asset)
    })
}

fn remove_referenced_assets(note: &Path, text: &str, assets: &mut BTreeSet<PathBuf>) {
    if assets.is_empty() {
        return;
    }
    scan_reference_sources(text, |source| {
        visit_local_paths(note, source, |path| {
            assets.remove(path);
            assets.is_empty()
        })
    });
}

fn visit_local_paths(note: &Path, source: &str, mut visit: impl FnMut(&Path) -> bool) -> bool {
    let Ok(path) = local_image_path(source, note.parent()) else {
        return false;
    };
    if visit(&path) || path.canonicalize().is_ok_and(|path| visit(&path)) {
        return true;
    }
    // A recycled file is absent, but its directory can still canonicalize
    // when undo finds a differently spelled reference.
    path.file_name()
        .zip(path.parent().and_then(|parent| parent.canonicalize().ok()))
        .is_some_and(|(name, parent)| visit(&parent.join(name)))
}

/// One raw scan per note. This is deliberately independent of render_html:
/// even a literal HTML reference can keep a managed asset from being removed.
fn scan_reference_sources(text: &str, mut visit: impl FnMut(&str) -> bool) -> bool {
    let input = PositionedMarkdown::new(text);
    let mut saw_opaque_label = false;
    if input
        .front_matter_span()
        .is_some_and(|span| scan_opaque_fragment(&text[span], &mut saw_opaque_label, &mut visit))
    {
        return true;
    }
    input.with_stream(|mut stream| {
        let hit = stream.events_by_ref().any(|positioned| {
            let may_hide_markup = match &positioned.event {
                Event::InlineMath(_) | Event::DisplayMath(_) => true,
                Event::Start(Tag::Heading {
                    id, classes, attrs, ..
                }) => id.is_some() || !classes.is_empty() || !attrs.is_empty(),
                _ => false,
            };
            if may_hide_markup {
                return scan_opaque_fragment(
                    &text[positioned.span],
                    &mut saw_opaque_label,
                    &mut visit,
                );
            }
            scan_direct_reference(text, &positioned, &mut visit)
        });
        // A label in an isolated fragment can be defined elsewhere in the
        // note. Keep known destinations when the fragment was ambiguous.
        hit || (saw_opaque_label
            && stream
                .reference_definitions()
                .any(|def| visit(def.destination)))
    })
}

fn scan_direct_reference(
    source: &str,
    positioned: &PositionedEvent<'_>,
    visit: &mut impl FnMut(&str) -> bool,
) -> bool {
    if let Some(target) = target_start(&positioned.event) {
        return visit(target.destination);
    }
    match &positioned.event {
        Event::Start(Tag::Paragraph) => {
            image_syntax::obsidian_embed(&source[positioned.span.clone()])
                .is_some_and(|(src, _)| visit(src))
        }
        Event::Html(html) | Event::InlineHtml(html) => html
            .lines()
            .filter_map(html_image_preview)
            .any(|(src, _)| visit(&src)),
        _ => false,
    }
}

fn scan_opaque_fragment(
    raw: &str,
    saw_opaque_label: &mut bool,
    visit: &mut impl FnMut(&str) -> bool,
) -> bool {
    let has_label = raw.contains('[');
    let has_html_image = || {
        raw.as_bytes()
            .windows(b"<img".len())
            .any(|bytes| bytes.eq_ignore_ascii_case(b"<img"))
    };
    if !has_label && !has_html_image() {
        return false;
    }
    *saw_opaque_label |= has_label;
    // The legacy scan did not remove front matter or enable math/heading
    // attributes. Apply that protection only to the original hidden bytes.
    with_reference_protection_fragment(raw, |mut stream| {
        stream
            .events_by_ref()
            .any(|event| scan_direct_reference(raw, &event, visit))
            || stream
                .reference_definitions()
                .any(|def| visit(def.destination))
    })
}

pub(super) struct RecycledImage {
    path: PathBuf,
    // Keep a read handle for editor undo without holding image bytes in memory.
    file: File,
}

impl RecycledImage {
    fn new(path: PathBuf, recycle: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<Self> {
        let file = File::open(&path)?;
        recycle(&path)?;
        Ok(Self { path, file })
    }

    fn restore(&mut self) -> io::Result<()> {
        let parent = self.path.parent().ok_or_else(|| {
            io::Error::other(tr!(
                "无法确定图片的位置",
                "Couldn't determine the image location"
            ))
        })?;
        if parent.canonicalize()? != parent || !fs::symlink_metadata(parent)?.is_dir() {
            return Err(io::Error::other(tr!(
                "图片原来的文件夹已不存在或已更改",
                "The image's original folder no longer exists or has changed"
            )));
        }
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.is_file() => return Ok(()),
            Ok(_) => {
                return Err(io::Error::other(tr!(
                    "原位置已被其他文件占用",
                    "The original location is occupied by another file"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.file.rewind()?;
        let mut restored = tempfile::NamedTempFile::new_in(parent)?;
        io::copy(&mut self.file, restored.as_file_mut())?;
        restored
            .as_file()
            .set_permissions(self.file.metadata()?.permissions())?;
        restored.as_file().sync_all()?;
        restored.persist_noclobber(&self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_asset_is_kept_until_last_reference_across_notes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let sidecar = root.join("note.assets");
        let asset = sidecar.join("photo space.png");
        fs::create_dir(&sidecar).unwrap();
        fs::write(&asset, b"image bytes").unwrap();
        fs::write(&note, "").unwrap();
        let nested = root.join(".hidden");
        fs::create_dir(&nested).unwrap();
        let other = nested.join("other.md");

        let own_source = "![image](./note.assets/photo%20space.png){width=80}";
        let other_source = "![image][asset]\n\n[asset]: ../note.assets/photo%20space.png";
        let assets = BTreeSet::from([asset.clone()]);
        assert_eq!(
            managed_asset(&note, "note.assets/photo%20space.png"),
            Some(asset.clone())
        );
        assert!(unreferenced_assets(&note, own_source, None, assets.clone()).is_empty());
        fs::write(&other, other_source).unwrap();
        assert!(unreferenced_assets(&note, "", None, assets.clone()).is_empty());
        fs::write(&other, "").unwrap();
        assert_eq!(unreferenced_assets(&note, "", None, assets.clone()), assets);
        assert!(managed_asset(&other, "../note.assets/photo%20space.png").is_none());
    }

    #[test]
    fn live_obsidian_and_space_path_images_prevent_recycling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let other = root.join("other.md");
        let directory = root.join("note.assets");
        fs::create_dir(&directory).unwrap();
        let asset = directory.join("photo space.png");
        fs::write(&asset, b"image").unwrap();
        let candidates = BTreeSet::from([asset.clone()]);

        fs::write(&other, "![[note.assets/photo space.png|240px]]\n").unwrap();
        assert!(unreferenced_assets(&note, "", Some(&root), candidates.clone()).is_empty());
        fs::write(&other, "![caption](note.assets/photo space.png)\n").unwrap();
        assert!(unreferenced_assets(&note, "", Some(&root), candidates.clone()).is_empty());

        fs::write(
            &other,
            "```md\n![[note.assets/photo space.png|240px]]\n```\n",
        )
        .unwrap();
        assert_eq!(
            unreferenced_assets(&note, "", Some(&root), candidates.clone()),
            candidates
        );
    }

    #[test]
    fn raw_disabled_html_and_both_nested_targets_protect_assets_in_one_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let directory = root.join("note.assets");
        fs::create_dir(&directory).unwrap();
        let [raw, inner, outer, orphan] =
            ["raw.png", "inner.png", "outer.png", "orphan.png"].map(|name| directory.join(name));
        let mut assets = BTreeSet::new();
        for path in [&raw, &inner, &outer, &orphan] {
            fs::write(path, b"image").unwrap();
            assets.insert(path.clone());
        }
        let source = "---\nrender_html: false\n---\n\n<img src=\"note.assets/raw.png\">\n\n[![alt](note.assets/inner.png)](note.assets/outer.png)\n";
        remove_referenced_assets(&note, source, &mut assets);
        assert_eq!(assets, BTreeSet::from([orphan]));

        let mut seen = Vec::new();
        assert!(scan_reference_sources(source, |src| {
            seen.push(src.to_owned());
            true
        }));
        assert_eq!(seen, ["note.assets/raw.png"]);
    }

    #[test]
    fn legacy_links_and_images_still_protect_assets_in_opaque_spans() {
        use pulldown_cmark::{Options, Parser};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let directory = root.join("note.assets");
        fs::create_dir(&directory).unwrap();
        let [link, image, visible, orphan] =
            ["link.png", "image.png", "visible.png", "orphan.png"].map(|name| directory.join(name));
        let mut candidates = BTreeSet::new();
        for path in [&link, &image, &visible, &orphan] {
            fs::write(path, b"image").unwrap();
            candidates.insert(path.clone());
        }

        let fixtures = [
            "---\ntitle: 已记 [链接](note.assets/link.png) ![图](note.assets/image.png)\n---\n",
            "$formula [链接](note.assets/link.png) ![图](note.assets/image.png)$\n",
            "$formula [链接][ref] ![图][pic]$\n\n[ref]: note.assets/link.png\n[pic]: note.assets/image.png\n",
        ];
        for hidden in fixtures {
            let source = format!("{hidden}\n[visible](note.assets/visible.png)\n");
            // Witness the actual old scan on the same bytes, then verify that
            // the canonical parse hides these targets and retention keeps them.
            let legacy = Parser::new_ext(
                &source,
                Options::ENABLE_GFM | Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES,
            )
            .filter_map(|event| target_start(&event).map(|target| target.destination.to_owned()))
            .collect::<BTreeSet<_>>();
            for expected in [
                "note.assets/link.png",
                "note.assets/image.png",
                "note.assets/visible.png",
            ] {
                assert!(legacy.contains(expected), "{hidden:?}: {legacy:?}");
            }
            let canonical = PositionedMarkdown::new(source.as_str()).with_stream(|stream| {
                stream
                    .events()
                    .filter_map(|event| {
                        target_start(&event.event).map(|target| target.destination.to_owned())
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(canonical, ["note.assets/visible.png"]);
            let mut assets = candidates.clone();
            remove_referenced_assets(&note, &source, &mut assets);
            assert_eq!(assets, BTreeSet::from([orphan.clone()]), "{hidden:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn managed_asset_never_follows_directory_or_file_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let note = root.join("note.md");
        let sidecar = root.join("note.assets");
        let shared = root.join("shared");
        let image = shared.join("external.png");
        fs::create_dir(&shared).unwrap();
        fs::write(&image, b"shared image").unwrap();
        std::os::unix::fs::symlink(&shared, &sidecar).unwrap();
        assert!(managed_asset(&note, "note.assets/external.png").is_none());
        fs::remove_file(&sidecar).unwrap();
        fs::create_dir(&sidecar).unwrap();
        std::os::unix::fs::symlink(&image, sidecar.join("external.png")).unwrap();
        assert!(managed_asset(&note, "note.assets/external.png").is_none());
    }

    #[test]
    fn editor_can_restore_the_recycled_file_without_overwriting_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let asset = root.join("photo.png");
        let recycled = root.join("recycled.png");
        fs::write(&asset, b"original bytes").unwrap();
        let mut undo =
            RecycledImage::new(asset.clone(), |path| fs::rename(path, &recycled)).unwrap();
        assert!(!asset.exists());
        undo.restore().unwrap();
        assert_eq!(fs::read(&asset).unwrap(), b"original bytes");
        fs::write(&asset, b"another file").unwrap();
        undo.restore().unwrap();
        assert_eq!(fs::read(&asset).unwrap(), b"another file");
    }
    fn note_with_asset(root: &Path, name: &str, asset: &str) -> (PathBuf, PathBuf) {
        let note = root.join(name);
        let sidecar = root.join(assets::asset_directory_name(&note));
        fs::create_dir_all(&sidecar).unwrap();
        let asset = sidecar.join(asset);
        fs::write(&note, "").unwrap();
        fs::write(&asset, b"image bytes").unwrap();
        (note, asset)
    }

    #[test]
    fn durable_deletion_waits_for_a_safe_retry_then_recycles_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, asset) = note_with_asset(&root, "note.md", "photo.png");
        let trash = root.join("fake-trash");
        fs::create_dir(&trash).unwrap();

        let mut deletions = ImageDeletions::default();
        deletions.queue(&note, asset.clone());
        // A buffer edit alone is not durable enough to move the file.
        assert!(deletions.durable_snapshot(&note).is_empty());

        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.snapshot_all(&note),
        };
        let scan = plan.scan("");
        // Simulate a successful save whose cleanup is blocked by an import:
        // only the durable marker is recorded and the file stays in place.
        deletions.mark_durable(&note, 7, scan.checked());
        assert_eq!(
            deletions.durable_snapshot(&note),
            BTreeSet::from([asset.clone()])
        );
        assert!(asset.is_file());

        // Safe retry: re-read disk and open editors, then recycle through an
        // injected temporary path instead of the user's real trash.
        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.durable_snapshot(&note),
        };
        let scan = plan.scan_disk();
        let outcome = apply_image_cleanup(
            &mut deletions,
            &note,
            scan,
            &[(note.clone(), String::new())],
            |path| fs::rename(path, trash.join(path.file_name().unwrap())),
        );
        assert_eq!(outcome.recycled.len(), 1);
        assert!(outcome.failures.is_empty());
        assert!(!asset.exists());
        assert!(trash.join("photo.png").is_file());
        assert!(deletions.pending_for(&note).is_empty());
    }

    #[test]
    fn reference_reappearing_after_the_scan_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, asset) = note_with_asset(&root, "note.md", "photo.png");
        let mut deletions = ImageDeletions::default();
        deletions.queue(&note, asset.clone());
        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.snapshot_all(&note),
        };
        let scan = plan.scan("");
        deletions.mark_durable(&note, 1, scan.checked());

        let open_notes = [(
            note.clone(),
            "Restored ![photo](note.assets/photo.png)\n".to_owned(),
        )];
        let outcome = apply_image_cleanup(&mut deletions, &note, scan, &open_notes, |path| {
            fs::rename(path, root.join("should-not-exist.png"))
        });
        assert!(outcome.recycled.is_empty());
        assert!(outcome.failures.is_empty());
        assert!(asset.is_file());
        // The live reference is a genuine pass: cleanup may forget it.
        assert!(deletions.pending_for(&note).is_empty());
    }

    #[test]
    fn incomplete_disk_scan_is_a_failure_that_retains_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, asset) = note_with_asset(&root, "note.md", "photo.png");
        let broken = root.join("broken.md");
        fs::write(&broken, [0xff, 0xfe, 0x00]).unwrap();

        let mut deletions = ImageDeletions::default();
        deletions.queue(&note, asset.clone());
        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.snapshot_all(&note),
        };
        let scan = plan.scan("");
        assert!(matches!(scan, ImageScan::Incomplete { .. }));
        deletions.mark_durable(&note, 2, scan.checked());
        let outcome = apply_image_cleanup(
            &mut deletions,
            &note,
            scan,
            &[(note.clone(), String::new())],
            |path| fs::rename(path, root.join("wrong.png")),
        );
        assert!(outcome.recycled.is_empty());
        assert!(asset.is_file());
        assert_eq!(
            deletions.pending_for(&note),
            BTreeSet::from([asset.clone()])
        );

        // Once the incomplete note is readable/removed, the retry succeeds.
        fs::remove_file(&broken).unwrap();
        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.durable_snapshot(&note),
        };
        let scan = plan.scan_disk();
        assert!(matches!(scan, ImageScan::Complete { .. }));
        let outcome = apply_image_cleanup(
            &mut deletions,
            &note,
            scan,
            &[(note.clone(), String::new())],
            |path| fs::rename(path, root.join("retried.png")),
        );
        assert_eq!(outcome.recycled.len(), 1);
        assert!(!asset.exists());
        assert!(root.join("retried.png").is_file());
    }

    #[test]
    fn a_previous_rename_or_save_as_base_never_owns_the_old_assets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (old_note, asset) = note_with_asset(&root, "old.md", "photo.png");
        let new_note = root.join("new.md");
        fs::write(&new_note, "").unwrap();
        assert!(!is_managed_file(&new_note, &asset));

        let mut deletions = ImageDeletions::default();
        deletions.queue(&old_note, asset.clone());
        let plan = ImageCleanupPlan {
            note: old_note.clone(),
            root: Some(root.clone()),
            candidates: deletions.snapshot_all(&old_note),
        };
        let stale_scan = plan.scan("");
        deletions.mark_durable(&old_note, 3, stale_scan.checked());
        // Rename/Save As moves the tab to the new base. The old candidates must
        // be forgotten without touching their files.
        deletions.retain_note(&new_note);
        assert!(deletions.pending_for(&old_note).is_empty());
        assert!(asset.is_file());

        // Even an old in-flight scan is ignored when applied to the new base.
        deletions.queue(&old_note, asset.clone());
        let scan = ImageCleanupPlan {
            note: old_note.clone(),
            root: Some(root.clone()),
            candidates: deletions.snapshot_all(&old_note),
        }
        .scan("");
        let outcome = apply_image_cleanup(
            &mut deletions,
            &new_note,
            scan,
            &[(new_note.clone(), String::new())],
            |path| fs::rename(path, root.join("wrong.png")),
        );
        assert!(outcome.recycled.is_empty());
        assert!(asset.is_file());
        assert!(deletions.pending_for(&new_note).is_empty());
    }

    #[test]
    fn save_as_boundary_does_not_clobber_and_starts_a_new_base() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, asset) = note_with_asset(&root, "note.md", "photo.png");
        let existing = root.join("existing.md");
        fs::write(&existing, "keep this\n").unwrap();
        let (document, _) = Document::open(&existing).unwrap();
        let error = match Document::save_as(&existing, "replacement\n", document.format) {
            Ok(_) => panic!("Save As must not overwrite an existing file"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "keep this\n");

        let mut deletions = ImageDeletions::default();
        deletions.queue(&note, asset.clone());
        deletions.retain_note(&existing);
        assert!(deletions.pending_for(&note).is_empty());
        assert!(asset.is_file());
    }
    #[test]
    fn recycle_failure_keeps_the_durable_candidate_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (note, asset) = note_with_asset(&root, "note.md", "photo.png");
        let mut deletions = ImageDeletions::default();
        deletions.queue(&note, asset.clone());
        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.snapshot_all(&note),
        };
        let scan = plan.scan("");
        deletions.mark_durable(&note, 4, scan.checked());
        let outcome = apply_image_cleanup(
            &mut deletions,
            &note,
            scan,
            &[(note.clone(), String::new())],
            |_| Err(io::Error::other("busy")),
        );
        assert!(outcome.recycled.is_empty());
        assert_eq!(outcome.failures.len(), 1);
        assert!(asset.is_file());
        assert_eq!(
            deletions.pending_for(&note),
            BTreeSet::from([asset.clone()])
        );

        let plan = ImageCleanupPlan {
            note: note.clone(),
            root: Some(root.clone()),
            candidates: deletions.durable_snapshot(&note),
        };
        let scan = plan.scan_disk();
        let outcome = apply_image_cleanup(
            &mut deletions,
            &note,
            scan,
            &[(note.clone(), String::new())],
            |path| fs::rename(path, root.join("retried.png")),
        );
        assert_eq!(outcome.recycled.len(), 1);
        assert!(!asset.exists());
        assert!(root.join("retried.png").is_file());
    }
}
