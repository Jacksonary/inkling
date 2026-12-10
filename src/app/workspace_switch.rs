//! Workspace folder switching and folder loading.

use super::*;

impl Inkling {
    pub fn open_folder(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompting
            || self.quit_requested
            || (self.busy && self.pending_workspace_switch.is_none())
        {
            return;
        }
        if self.reject_uncommitted_deferred_overlay(window, cx) {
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

    pub(super) fn advance_workspace_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                        this.drain_pending_external_presents(window, cx);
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

    pub(super) fn start_next_workspace_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn workspace_switch_save_finished(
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

    pub(super) fn cancel_workspace_switch(&mut self) {
        self.pending_workspace_switch = None;
        self.busy = false;
        self.workspace_switch_generation = self.workspace_switch_generation.wrapping_add(1);
        self.folder_scan_generation = self.folder_scan_generation.wrapping_add(1);
        // Watcher signals were dropped while the switch was pending. The old
        // workspace is still active, so queue one refresh to cover changes
        // made during the switch. A background startup is included: it may
        // not have stored the watcher yet, but the rescan does not need one.
        if (self.workspace_watch.is_some() || self.workspace_watch_starting)
            && self.folder.is_some()
        {
            self.workspace_rescan_coalescer
                .on_change(workspace_watch::WatchChange::Dirty);
            self.workspace_rescan_pending = true;
        }
    }

    pub(super) fn commit_workspace_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Defense in depth: the entry points reject uncommitted deferred input,
        // but a switch may still be queued while a surface appears. Never clear
        // the image editor or name prompt silently.
        if self.reject_uncommitted_deferred_overlay(window, cx) {
            self.cancel_workspace_switch();
            return;
        }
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
        // A palette origin belongs to a tab/editor from the outgoing
        // workspace. Keeping it would make the next palette close focus a
        // handle that is no longer in the rendered focus path.
        self.palette_return_focus = None;
        self.palette_reopen_origin = None;
        self.quick_return_focus = None;
        self.preferences_return_focus = None;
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
        // Invalidate any quiet scan that started before this switch. Without
        // this, an A→B→A sequence could let a slow scan for the old A publish
        // after the destination scan for the new A.
        self.folder_scan_generation = self.folder_scan_generation.wrapping_add(1);
        self.folder = Some(switch.path.clone());
        self.ensure_workspace_watch(&switch.path, window, cx);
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

    pub(super) fn load_folder(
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
                            this.ensure_workspace_watch(&path, window, cx);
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
                                    !this
                                        .entries
                                        .iter()
                                        .any(|entry| paths_match(&entry.path, &file.path))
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
                            } else {
                                // A manual Refresh must not leave settled
                                // search results pointing at deleted/renamed
                                // files; rerun the live query against the new
                                // entry list.
                                this.refresh_sidebar_search_after_workspace_change(window, cx);
                            }
                            this.reveal_sidebar_active();
                            if let FolderLoad::Refresh {
                                reveal_dir: Some(directory),
                            } = &load
                                && this
                                    .entries
                                    .iter()
                                    .any(|entry| paths_match(&entry.path, directory))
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

    pub(super) fn refresh_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(folder) = self.folder.clone() {
            self.load_folder(folder, FolderLoad::Refresh { reveal_dir: None }, window, cx);
        }
    }

    pub(super) fn refresh_folder_revealing(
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
}
