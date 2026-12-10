//! Startup session and recovery restoration.

use super::*;

impl Inkling {
    pub fn restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut session_folder = None;
        let mut restore_tabs = Vec::new();
        if let Some(session) = self.startup_session.take() {
            if self.workspace_preferences.restore_startup == RestoreStartup::WorkspaceAndTabs {
                restore_tabs = workspace::session_restore_tabs(&session, |path| path.is_file());
                for tab in &session.tabs {
                    if !workspace::is_supported_document(&tab.path) {
                        crate::diagnostics::log_info(&format!(
                            "session restore skipped unsupported file: {}",
                            tab.path.display()
                        ));
                    } else if !tab.path.is_file() {
                        crate::diagnostics::log_info(&format!(
                            "session restore skipped missing file: {}",
                            tab.path.display()
                        ));
                    }
                }
                self.session_restore_active = session
                    .active_tab
                    .and_then(|index| session.tabs.get(index))
                    .map(|tab| tab.path.clone())
                    .filter(|active| restore_tabs.iter().any(|tab| &tab.path == active));
            }
            session_folder = session.workspace.filter(|folder| folder.is_dir());
        }
        if restore_tabs.is_empty() {
            self.session_restore_active = None;
            self.session_restoring = false;
        } else {
            self.session_restoring = true;
            self.session_restore_queue = restore_tabs.into();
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

    pub(super) fn restore_recovery_at_startup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_startup_recovery(workspace::read_recovery_for_startup(), window, cx);
    }

    pub(super) fn apply_startup_recovery(
        &mut self,
        result: io::Result<workspace::RecoveryStartup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let recovery = match result {
            Ok(workspace::RecoveryStartup::Loaded(Some(recovery))) => recovery,
            Ok(workspace::RecoveryStartup::Loaded(None)) => return,
            // Recovery records are never retired; the variant belongs to the
            // shared startup result type only.
            Ok(workspace::RecoveryStartup::Retired { .. }) => return,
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
    pub(super) fn restore_recovery_tabs(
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
            // The recovery restore created tabs and may have focused the last
            // one; do not leave a preedit on the tab this switch abandons.
            self.cancel_active_editor_composition(window, cx);
            self.capture_active_reader_anchor(cx);
            self.active = Some(index);
            self.focus_active_editor(window, cx);
        }
        self.update_title(window);
        cx.notify();
    }

    pub(super) fn open_next_session_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        while let Some(tab) = self.session_restore_queue.pop_front() {
            match editor_document_path(tab.path.clone()) {
                Ok(path) if path.is_file() => {
                    self.session_restore_current = Some(workspace::SessionTab {
                        path: path.clone(),
                        ..tab
                    });
                    self.open_document_path(path, None, window, cx);
                    return;
                }
                Ok(path) => {
                    crate::diagnostics::log_info(&format!(
                        "session restore skipped missing file: {}",
                        path.display()
                    ));
                }
                Err(path) => {
                    crate::diagnostics::log_info(&format!(
                        "session restore skipped unsupported file: {}",
                        path.display()
                    ));
                }
            }
        }
        self.session_restore_current = None;
        self.session_restoring = false;
        self.finish_session_restore(window, cx);
    }

    /// Restores the saved active tab once every queued document is open.
    pub(super) fn finish_session_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.session_restore_active.take();
        if let Some(index) = active
            .as_deref()
            .and_then(|path| self.open_tab_index_for_path(path))
        {
            if self.active != Some(index) {
                // `activate_tab` calls `set_typewriter` again, which can re-arm
                // the Source caret reveal. Re-queue the saved viewport so the
                // deferred restore runs after that and owns the first frame.
                if self.tabs[index].mode(cx) != Mode::Reading
                    && let Some(viewport) = self.tabs[index].editor_viewport
                {
                    self.tabs[index].pending_viewport = Some(viewport);
                    self.tabs[index].editor_restore_attempts = 0;
                }
                self.activate_tab(index, window, cx);
            } else if self
                .tabs
                .get(index)
                .is_some_and(|tab| tab.pending_viewport.is_some())
            {
                self.schedule_pending_editor_viewport(index, window, cx);
            }
        }
        // Write the restored snapshot once every queued tab is open, even when
        // the session recorded no active tab.
        self.persist_session(cx);
    }

    /// Capture the active Source/Rich viewport before a tab stops being
    /// active. Reader viewports are captured separately because the Reader is
    /// a shared entity.
    pub(super) fn capture_active_editor_viewport(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.active.filter(|index| *index < self.tabs.len()) else {
            return;
        };
        if self.tabs[index].mode(cx) == Mode::Reading {
            return;
        }
        // A restored viewport is authoritative until its deferred callback
        // runs on the first laid-out frame. Capturing the pre-layout top would
        // persist (0, 0) over the saved position.
        if self.tabs[index].pending_viewport.is_some() {
            return;
        }
        let editor = self.tabs[index].editor.clone();
        let viewport = editor.update(cx, |editor, cx| editor.viewport_anchor(cx));
        self.tabs[index].editor_viewport = Some(viewport);
    }

    pub(super) fn session_hash_for(&mut self, index: usize, cx: &Context<Self>) -> [u8; 32] {
        let revision = self.tabs[index].revision;
        if let Some((cached_revision, hash)) = self.tabs[index].session_hash
            && cached_revision == revision
        {
            return hash;
        }
        let hash = workspace::session_content_hash(&self.tabs[index].text(cx));
        self.tabs[index].session_hash = Some((revision, hash));
        hash
    }

    /// Apply one restored tab after its file has opened. `text` is the
    /// normalized document text used for the content hash comparison.
    pub(super) fn apply_restored_session_tab(
        &mut self,
        index: usize,
        tab: &workspace::SessionTab,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hash = workspace::session_content_hash(text);
        self.tabs[index].session_hash = Some((self.tabs[index].revision, hash));
        let content_matches = hash == tab.content_sha256;
        if content_matches {
            let line_count = text.split('\n').count();
            self.tabs[index].bookmarks = tab
                .bookmarks
                .iter()
                .filter_map(|line| usize::try_from(*line).ok())
                .filter(|line| *line > 0 && *line <= line_count)
                .collect();
            self.tabs[index].pending_viewport =
                tab.editor_viewport
                    .map(|viewport| crate::editor::ViewportAnchor {
                        source_line: viewport.source_line as usize,
                        intra_row: viewport.intra_row,
                    });
            self.tabs[index].editor_viewport = self.tabs[index].pending_viewport;
            let folds = tab
                .folded_headings
                .iter()
                .map(|line| *line as usize)
                .collect::<Vec<_>>();
            if !folds.is_empty() {
                let editor = self.tabs[index].editor.clone();
                editor.update(cx, |editor, cx| {
                    editor.set_folded_heading_lines(folds, window, cx);
                });
            }
        }
        // The mode is the only state retained when the file changed on disk.
        let mode = match tab.mode {
            workspace::SessionMode::Rich => Mode::Rich,
            workspace::SessionMode::Source => Mode::Source,
            workspace::SessionMode::Reading => Mode::Reading,
        };
        if self.active == Some(index) && self.tabs[index].mode(cx) != mode {
            self.set_mode(mode, window, cx);
        }
        if !content_matches {
            return;
        }
        // Set the Reader anchor after the mode switch: `apply_mode` seeds a
        // new Reading surface from the editor viewport, which would overwrite
        // the persisted Reading position.
        self.tabs[index].reader_anchor = tab.reader_viewport.map(|viewport| {
            crate::reader::ReaderViewportAnchor::new(
                viewport.source_line as usize,
                viewport.intra_row,
            )
        });
        self.tabs[index].reader_restore_pending =
            tab.reader_viewport.is_some() && mode == Mode::Reading;
        self.tabs[index].reader_restore_attempts = 0;
        if tab.reader_viewport.is_some() && self.tabs[index].mode(cx) == Mode::Reading {
            self.ensure_reader(index, window, cx);
            self.restore_reader_anchor(index, cx);
            self.schedule_pending_reader_anchor(index, window, cx);
        }
        if let Some(selection) = tab.selection {
            let editor = self.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| {
                editor.restore_session_selection(
                    selection.anchor_byte,
                    selection.cursor_byte,
                    window,
                    cx,
                );
            });
        }
        if self.active == Some(index) {
            self.schedule_pending_editor_viewport(index, window, cx);
        }
    }

    pub(super) fn schedule_pending_editor_viewport(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .tabs
            .get(index)
            .is_none_or(|tab| tab.pending_viewport.is_none())
        {
            return;
        }
        let entity = cx.entity().clone();
        // Wait for the current frame to finish; `restore_viewport_anchor`
        // tolerates an unknown viewport height and the first paint clamps it.
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.apply_pending_editor_viewport(index, window, cx);
            });
        });
    }

    pub(super) fn apply_pending_editor_viewport(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        if tab.mode(cx) == Mode::Reading {
            // Reading owns the viewport; a Source/Rich anchor must not be
            // replayed later when the tab next switches surfaces.
            tab.pending_viewport = None;
            return;
        }
        let Some(viewport) = tab.pending_viewport.take() else {
            return;
        };
        let editor = tab.editor.clone();
        editor.update(cx, |editor, cx| {
            editor.restore_viewport_anchor(viewport, cx)
        });
        let actual = editor.update(cx, |editor, cx| editor.viewport_anchor(cx));
        if actual.source_line.abs_diff(viewport.source_line) <= 1 {
            self.tabs[index].editor_viewport = Some(actual);
            self.tabs[index].editor_restore_attempts = 0;
        } else if self.tabs[index].editor_restore_attempts < 3 {
            // The Source row heights are built during the first paint. If this
            // callback ran before that layout, retry on the next frame.
            self.tabs[index].pending_viewport = Some(viewport);
            self.tabs[index].editor_restore_attempts += 1;
            self.schedule_pending_editor_viewport(index, window, cx);
        } else {
            self.tabs[index].editor_viewport = Some(viewport);
            self.tabs[index].editor_restore_attempts = 0;
        }
    }
}
