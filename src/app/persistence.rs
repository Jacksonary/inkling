//! Recovery copies, autosave and session/window persistence orchestration.

use super::*;

/// Merge the fields owned by a session snapshot into an on-disk session
/// document. Other fields (notably `recent_files`) are owned by the writer and
/// must be preserved so a save only touches the current snapshot's fields.
fn apply_session_snapshot(session: &mut workspace::Session, snapshot: &workspace::Session) {
    session.workspace = snapshot.workspace.clone();
    session.tabs = snapshot.tabs.clone();
    session.active_tab = snapshot.active_tab;
    session.focus_mode = snapshot.focus_mode;
    session.typewriter_mode = snapshot.typewriter_mode;
    session.sidebar_visible = snapshot.sidebar_visible;
    session.sidebar_width = snapshot.sidebar_width;
    session.window = snapshot.window;
    session.window_display_uuid = snapshot.window_display_uuid;
}

impl Inkling {
    pub(super) fn schedule_recovery_snapshot(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.tabs.iter().any(|tab| tab.dirty) {
            self.recovery_burst_started = None;
            return;
        }
        let now = Instant::now();
        let burst_started = *self.recovery_burst_started.get_or_insert(now);
        self.recovery_generation += 1;
        let generation = self.recovery_generation;
        let delay = save_delay(RECOVERY_DELAY_MS, RECOVERY_MAX_WAIT_MS, burst_started, now);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if !this.tabs.iter().any(|tab| tab.dirty) {
                        this.recovery_burst_started = None;
                        return;
                    }
                    // The newest edit owns the normal debounce. A forced write
                    // ignores a stale generation once the burst has waited as
                    // long as allowed, so long typing spills to disk.
                    let max_wait_elapsed = this.recovery_burst_started.is_some_and(|started| {
                        save_delay(
                            RECOVERY_DELAY_MS,
                            RECOVERY_MAX_WAIT_MS,
                            started,
                            Instant::now(),
                        )
                        .is_zero()
                    });
                    if this.recovery_generation == generation || max_wait_elapsed {
                        this.start_recovery_write(window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    pub(super) fn recovery_snapshot(&self, cx: &App) -> Option<RecoveryWrite> {
        let mut documents = Vec::new();
        let mut revisions = Vec::new();
        let mut active = None;
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            if !tab.dirty {
                continue;
            }
            let text = tab.persistable_text(cx);
            if tab
                .document
                .as_ref()
                .is_some_and(|document| document.matches_disk_text(&text))
            {
                // The committed bytes already match disk (an IME preedit or a
                // mark-only dirty flag is not recovery content).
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

    pub(super) fn start_recovery_write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.recovery_startup_blocked {
            return;
        }
        let Some(snapshot) = self.recovery_snapshot(cx) else {
            return;
        };
        // A snapshot is being taken now: the next edit starts a fresh burst so
        // the max-wait budget is measured from this write, not the previous one.
        self.recovery_burst_started = None;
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

    pub(super) fn start_auto_file_save(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        // This write covers the burst so far; later edits start a new one and
        // measure their own max-wait budget.
        self.tabs[index].autosave_burst_started = None;
        let text = self.tabs[index].persistable_text(cx);
        let revision = self.tabs[index].revision;
        self.tabs[index].saving = true;
        self.spawn_write(id, Some(document), None, text, revision, true, window, cx);
    }

    pub(super) fn spawn_clear_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.iter().any(|tab| tab.dirty) {
            return;
        }
        self.recovery_burst_started = None;
        if self.recovery_startup_blocked {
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

    /// Build a complete session snapshot on the UI thread. The background
    /// writer only serializes this value.
    pub(super) fn build_session_snapshot(&mut self, cx: &mut Context<Self>) -> workspace::Session {
        self.capture_active_reader_anchor(cx);
        self.capture_active_editor_viewport(cx);
        let restore_tabs =
            self.workspace_preferences.restore_startup == RestoreStartup::WorkspaceAndTabs;
        let indices = if restore_tabs {
            self.tabs
                .iter()
                .enumerate()
                .filter(|(_, tab)| {
                    tab.document.is_some()
                        && !tab.dirty
                        && !tab.external_changed
                        && !tab.force_save_as
                        && !tab.is_preview()
                        && tab.path().is_some()
                })
                .map(|(index, _)| index)
                .take(100)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut tabs = Vec::with_capacity(indices.len());
        let mut active_tab = None;
        for index in indices {
            let (path, mode, selection, folds, bookmarks, viewport, reader_viewport) = {
                let tab = &self.tabs[index];
                let (anchor, cursor) = tab.editor.read(cx).mode_entry_selection();
                (
                    tab.path().expect("filtered to saved paths").to_path_buf(),
                    match tab.mode(cx) {
                        Mode::Rich => workspace::SessionMode::Rich,
                        Mode::Source => workspace::SessionMode::Source,
                        Mode::Reading => workspace::SessionMode::Reading,
                    },
                    workspace::SessionSelection {
                        anchor_byte: anchor as u64,
                        cursor_byte: cursor as u64,
                    },
                    tab.editor
                        .read(cx)
                        .folded_heading_lines()
                        .into_iter()
                        .filter_map(|line| u32::try_from(line).ok())
                        .collect::<Vec<_>>(),
                    tab.bookmarks
                        .iter()
                        .filter_map(|line| u32::try_from(*line).ok())
                        .filter(|line| *line > 0)
                        .collect::<Vec<_>>(),
                    tab.editor_viewport
                        .map(|viewport| workspace::SessionViewport {
                            source_line: viewport.source_line as u32,
                            intra_row: viewport.intra_row,
                        }),
                    tab.reader_anchor.map(|anchor| workspace::SessionViewport {
                        source_line: anchor.source_line as u32,
                        intra_row: anchor.intra_row,
                    }),
                )
            };
            if self.active == Some(index) {
                active_tab = Some(tabs.len());
            }
            let content_sha256 = self.session_hash_for(index, cx);
            tabs.push(workspace::SessionTab {
                path,
                mode,
                content_sha256,
                selection: Some(selection),
                editor_viewport: viewport,
                reader_viewport,
                folded_headings: folds,
                bookmarks,
            });
        }
        workspace::Session {
            workspace: self.folder.clone(),
            tabs,
            active_tab,
            recent_files: Vec::new(),
            focus_mode: self.focus_mode,
            typewriter_mode: self.typewriter_mode,
            sidebar_visible: self.sidebar_visible,
            sidebar_width: self.sidebar_width,
            window: self.session_window,
            window_display_uuid: self.session_window_uuid,
        }
    }

    pub(super) fn persist_session(&mut self, cx: &mut Context<Self>) {
        if self.startup_session.is_some()
            || !self.session_restore_queue.is_empty()
            || self.session_restore_current.is_some()
            || self.session_restoring
            || self.session_restore_active.is_some()
        {
            return;
        }
        if self.workspace_preferences.restore_startup == RestoreStartup::None {
            return;
        }
        let snapshot = self.build_session_snapshot(cx);
        // The 2 s capture loop runs while idle. Skip the fsync-heavy write when
        // nothing in the snapshot changed; a failed write leaves the previous
        // successful snapshot in place so the next tick retries.
        if self.last_persisted_session.as_ref() == Some(&snapshot) {
            return;
        }
        let written_snapshot = snapshot.clone();
        let paths = snapshot
            .tabs
            .iter()
            .map(|tab| tab.path.clone())
            .collect::<Vec<_>>();
        let generation = self.session_io.begin();
        let io = self.session_io.clone();
        let write = cx.background_spawn(async move {
            let _guard = io.lock();
            if !io.is_current(generation) {
                return Ok(());
            }
            let mut session = match workspace::read_session() {
                Ok(session) => session.unwrap_or_default(),
                // A retired v1-v3 snapshot is backed up by `write_session`
                // before this build replaces it with a v4 document. Refusing
                // here would leave a long-running app unable to persist any
                // session until the next launch.
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                    workspace::Session::default()
                }
                Err(error) => return Err(error),
            };
            apply_session_snapshot(&mut session, &snapshot);
            for path in paths.iter().rev() {
                workspace::remember_recent(&mut session, path, 100);
            }
            workspace::write_session(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = write.await;
            _ = this.update(cx, |this, cx| {
                if !this.session_io.is_current(generation) {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.session_write_alerted = false;
                        this.last_persisted_session = Some(written_snapshot);
                    }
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

    /// Whether the live window still occupies the geometry chosen for a
    /// fallback display at startup. If so, the saved session geometry must be
    /// left untouched until the user actually moves, resizes, or unmaximizes.
    pub(super) fn window_matches_startup_fallback(
        &mut self,
        window: &Window,
        fallback: workspace::SessionWindow,
    ) -> bool {
        if window.is_fullscreen() {
            // Fullscreen is never persisted; leave the saved restore geometry
            // and the guard in place even when X11 reports Windowed bounds.
            return true;
        }
        let windowed = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => Some((
                f32::from(bounds.origin.x),
                f32::from(bounds.origin.y),
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
            )),
            WindowBounds::Maximized(_) | WindowBounds::Fullscreen(_) => None,
        };
        let platform_maximized = matches!(window.window_bounds(), WindowBounds::Maximized(_));
        let is_maximized = window.is_maximized();
        if matches!(window.window_bounds(), WindowBounds::Fullscreen(_)) {
            // Fullscreen is never persisted; leave the saved restore geometry
            // and the guard in place.
            return true;
        }
        if platform_maximized || is_maximized {
            self.session_window_startup_max_seen = true;
        }
        let matched = startup_fallback_matches(
            fallback,
            windowed,
            platform_maximized,
            is_maximized,
            self.session_window_startup_max_seen,
        );
        let (keep, mismatches) = startup_fallback_transition_grace(
            fallback.state == workspace::SessionWindowState::Maximized,
            self.session_window_startup_max_seen,
            platform_maximized,
            is_maximized,
            matched,
            self.session_window_startup_unmatched_frames,
        );
        self.session_window_startup_unmatched_frames = mismatches;
        keep
    }

    /// Window move/resize/maximize arrives in bursts. Save after a short quiet
    /// period, but never let a continuous drag defer the write for more than
    /// two seconds.
    pub(super) fn remember_window_bounds(&mut self, window: &Window, cx: &App) {
        // X11 can report Windowed bounds while the window is in fullscreen.
        // Never persist that frame as ordinary geometry.
        if !window_geometry_is_persistable(
            window.visibility().is_visible(),
            window.is_fullscreen(),
            &window.window_bounds(),
        ) {
            return;
        }
        let bounds = window.window_bounds();
        // Minimized/hidden windows can report stale or full-screen frames.
        // Keep the last known restore geometry instead.
        if !window_bounds_are_rememberable(window.visibility().is_visible(), &bounds) {
            return;
        }
        if let Some(fallback) = self.session_window_startup_fallback
            && self.window_matches_startup_fallback(window, fallback)
        {
            // Do not clear the guard until the startup fallback has actually
            // moved or the zoom has landed; otherwise the saved geometry and
            // display UUID are overwritten by the temporary fallback.
            return;
        }
        self.session_window_startup_fallback = None;
        self.session_window_startup_max_seen = false;
        self.session_window_startup_unmatched_frames = 0;
        let platform_maximized = matches!(bounds, WindowBounds::Maximized(_));
        if window_zoom_transition_frozen(
            Instant::now(),
            self.window_zoom_restore_until,
            platform_maximized,
            window.is_maximized(),
        ) {
            return;
        }
        self.window_zoom_restore_until = None;
        // X11 may report a fullscreen/maximize transition as ordinary Windowed
        // bounds before `_NET_WM_STATE` arrives. Defer the first couple of
        // display-filling frames instead of persisting them as windowed.
        let display_visible = window.display(cx).map(|display| display.visible_bounds());
        if !window.is_maximized() && window_is_display_filling(&bounds, display_visible) {
            self.session_window_display_filling_frames =
                self.session_window_display_filling_frames.saturating_add(1);
            if self.session_window_display_filling_frames < 2 {
                return;
            }
        } else {
            self.session_window_display_filling_frames = 0;
        }
        let maximized = window_is_effectively_maximized(&bounds)
            || window_zoom_pose(cfg!(target_os = "macos"), window.is_maximized(), &bounds);
        let now = Instant::now();
        let rapid = self
            .last_windowed_observation
            .is_some_and(|last| now.saturating_duration_since(last) <= Duration::from_millis(300));
        if !maximized {
            if !rapid {
                // A quiet frame begins a new burst; remember the last stable
                // size so a following zoom animation cannot overwrite it.
                self.windowed_pre_burst = self.last_windowed_bounds;
                self.windowed_burst_start_restore = self.last_windowed_bounds;
            } else if self.windowed_burst_start_restore.is_none() {
                // The burst started less than 300ms after the previous frame:
                // keep the frame immediately before the burst.
                self.windowed_burst_start_restore = self.last_windowed_bounds;
            }
        }
        self.last_windowed_observation = Some(now);
        let restore_before_zoom = windowed_restore_before_zoom(
            maximized,
            self.windowed_burst_start_restore,
            self.windowed_pre_burst,
            self.last_windowed_bounds,
        );
        let bounds = match bounds {
            WindowBounds::Windowed(bounds) | WindowBounds::Maximized(bounds) => bounds,
            // Fullscreen is not restorable. Keep the last windowed geometry.
            WindowBounds::Fullscreen(_) => return,
        };
        let current = workspace::SessionWindow {
            state: workspace::SessionWindowState::Windowed,
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        };
        let (last_windowed, session) =
            workspace::merge_observed_window_bounds(restore_before_zoom, maximized, current);
        self.last_windowed_bounds = last_windowed;
        self.session_window = Some(session);
        if maximized {
            // A maximized frame says nothing reliable about which display will
            // own the restored window; keep the saved identity.
            return;
        }
        // `Window::display` can briefly be `None` during a fullscreen or Space
        // transition. Keeping the previous UUID avoids persisting `None` over a
        // valid display identity; a later event will refresh it.
        self.session_window_uuid = observed_display_uuid(
            self.session_window_uuid,
            window
                .display(cx)
                .and_then(|display| session_display_uuid(display.as_ref())),
        );
    }

    pub(super) fn observe_window_bounds_change(&mut self, window: &Window, cx: &mut Context<Self>) {
        let previous = self.session_window;
        let previous_uuid = self.session_window_uuid;
        self.remember_window_bounds(window, cx);
        if self.session_window == previous && self.session_window_uuid == previous_uuid {
            return;
        }
        self.schedule_session_window_save(cx);
    }

    pub(super) fn schedule_session_window_save(&mut self, cx: &mut Context<Self>) {
        self.session_window_generation = self.session_window_generation.wrapping_add(1);
        let generation = self.session_window_generation;
        let now = Instant::now();
        let started = *self.session_window_debounce_started.get_or_insert(now);
        if now.saturating_duration_since(started) >= Duration::from_secs(2) {
            self.session_window_debounce_started = None;
            self.persist_session(cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            _ = this.update(cx, |this, cx| {
                if this.session_window_generation != generation {
                    return;
                }
                this.session_window_debounce_started = None;
                this.persist_session(cx);
            });
        })
        .detach();
    }

    /// Capture selection/viewport while the user is idle. Tab switches and quit
    /// capture immediately as well.
    pub(super) fn start_session_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let keep_running = cx
                    .update(|window, cx| {
                        let visible = window.visibility().is_visible();
                        this.update(cx, |this, cx| {
                            let (persist, keep_running) =
                                session_capture_tick(this.quit_requested, visible);
                            if persist {
                                this.persist_session(cx);
                            }
                            keep_running
                        })
                        .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        })
        .detach();
    }

    /// Apply or dismiss the image properties panel before quitting. Returns
    /// false when a bad width or conflict kept the panel open. The system-quit
    /// path cannot cancel termination, so it also records the lost input in
    /// diagnostics rather than dropping it silently.
    pub(super) fn settle_image_editor_for_quit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.image_editor.is_none() {
            return true;
        }
        if self.deferred_overlay_has_uncommitted_input(cx) {
            let alt = self.image_alt_input.read(cx).content.clone();
            let width = self.image_width_input.read(cx).content.clone();
            self.apply_image_properties(window, cx);
            if self.image_editor.is_some() {
                crate::diagnostics::log_error(&format!(
                    "quit kept unsubmitted image properties (alt={alt:?}, width={width:?})"
                ));
            }
        } else {
            self.close_image_editor(window, cx);
        }
        self.image_editor.is_none()
    }

    /// Best-effort shutdown for paths that bypass `request_quit` (Dock Quit,
    /// logout/restart). The platform callback cannot cancel termination, so
    /// settle the table editor, write one recovery snapshot synchronously, and
    /// flush the session before the process exits.
    pub(crate) fn flush_for_system_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_active_editor_composition(window, cx);
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            crate::diagnostics::log_error(
                "system quit could not commit the open table editor; uncommitted cell text was not persisted",
            );
        }
        let _ = self.settle_image_editor_for_quit(window, cx);
        if self.sidebar_name_prompt.is_some() {
            crate::diagnostics::log_error(
                "system quit discarded an unsubmitted sidebar name prompt",
            );
        }
        self.system_quit_flushing = true;
        {
            // Invalidate and serialize against any in-flight recovery write or
            // clear. The platform termination window is bounded, so a stuck
            // disk lock is skipped (best effort) instead of blocking forever.
            let generation = self.draft_io.begin();
            match self.draft_io.lock_best_effort(SHUTDOWN_IO_TIMEOUT) {
                Some(_guard) => {
                    if !self.draft_io.is_current(generation) {
                        crate::diagnostics::log_error(
                            "system-quit recovery skipped: a newer draft I/O generation took over",
                        );
                    } else if !self.recovery_startup_blocked {
                        match self.recovery_snapshot(cx) {
                            Some(snapshot) => {
                                if let Err(error) = workspace::write_recovery_best_effort(
                                    &snapshot.recovery,
                                    SHUTDOWN_IO_TIMEOUT,
                                ) {
                                    crate::diagnostics::log_error(&format!(
                                        "system-quit recovery write failed: {error}"
                                    ));
                                }
                            }
                            None => {
                                // No dirty tabs: do not leave a stale recovery
                                // file that the next launch would restore again.
                                if let Err(error) =
                                    workspace::clear_recovery_best_effort(SHUTDOWN_IO_TIMEOUT)
                                {
                                    crate::diagnostics::log_error(&format!(
                                        "system-quit recovery clear failed: {error}"
                                    ));
                                }
                            }
                        }
                    }
                }
                None => crate::diagnostics::log_error(
                    "system-quit recovery skipped: draft I/O lock still held after 300ms",
                ),
            }
        }
        self.flush_session(window, cx);
        self.system_quit_flushing = false;
    }

    /// Write the session synchronously for the final window close. Background
    /// serialization may not get another turn once the platform loop exits.
    pub(crate) fn flush_session(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.remember_window_bounds(window, cx);
        if self.workspace_preferences.restore_startup == RestoreStartup::None {
            return;
        }
        if !self.session_restore_queue.is_empty()
            || self.session_restore_current.is_some()
            || self.session_restoring
            || self.startup_session.is_some()
        {
            return;
        }
        let snapshot = self.build_session_snapshot(cx);
        let generation = self.session_io.begin();
        let best_effort = self.system_quit_flushing;
        let guard = if best_effort {
            match self.session_io.lock_best_effort(SHUTDOWN_IO_TIMEOUT) {
                Some(guard) => guard,
                None => {
                    crate::diagnostics::log_error(
                        "system-quit session flush skipped: session I/O lock still held after 300ms",
                    );
                    return;
                }
            }
        } else {
            self.session_io.lock()
        };
        let _guard = guard;
        if !self.session_io.is_current(generation) {
            return;
        }
        let mut session = match workspace::read_session() {
            Ok(session) => session.unwrap_or_default(),
            Err(error) => {
                crate::diagnostics::log_error(&format!(
                    "final session read failed, writing a fresh snapshot: {error}"
                ));
                workspace::Session::default()
            }
        };
        apply_session_snapshot(&mut session, &snapshot);
        let paths = session
            .tabs
            .iter()
            .rev()
            .map(|tab| tab.path.clone())
            .collect::<Vec<_>>();
        for path in paths {
            workspace::remember_recent(&mut session, &path, 100);
        }
        let write = if best_effort {
            workspace::write_session_best_effort(&session, SHUTDOWN_IO_TIMEOUT)
        } else {
            workspace::write_session(&session)
        };
        match write {
            Ok(()) => self.last_persisted_session = Some(snapshot),
            Err(error) => {
                crate::diagnostics::log_error(&format!("final session write failed: {error}"));
            }
        }
    }
}
