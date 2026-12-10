//! Window shell construction: startup state, appearance, inputs, focus handles and the initial subscription graph.

use super::*;

impl Inkling {
    pub(super) fn new_shell(
        window: &mut Window,
        cx: &mut Context<Self>,
        diagnostic: bool,
        startup: StartupState,
    ) -> Self {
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
        let window_bounds_events = cx.observe_window_bounds(window, |this, window, cx| {
            this.observe_window_bounds_change(window, cx);
        });
        let window_activation_events = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.persist_session(cx);
            }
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
        let workspace_preferences = startup.preferences;
        let resolved_window = startup.resolved_window;
        let resolved_display_uuid = startup.resolved_display_uuid;
        let restored_session = startup.session;
        let session_alert = startup.session_alert;
        let session_write_alerted = startup.session_write_alerted;
        let focus_mode = restored_session
            .as_ref()
            .is_some_and(|session| session.focus_mode);
        let typewriter_mode = restored_session
            .as_ref()
            .is_some_and(|session| session.typewriter_mode);
        let sidebar_visible = restored_session
            .as_ref()
            .is_none_or(|session| session.sidebar_visible);
        let sidebar_width = restored_session
            .as_ref()
            .and_then(|session| session.sidebar_width);
        let saved_window_uuid = restored_session
            .as_ref()
            .and_then(|session| session.window_display_uuid);
        let restore_uses_saved_display =
            saved_window_uuid.is_some() && resolved_display_uuid == saved_window_uuid;
        // A launch on a fallback display (the saved monitor is disconnected or
        // was never identified) must keep the session's saved geometry. Only
        // the live window uses the clamped fallback for this run.
        let (restored_window, restored_window_uuid) = if restore_uses_saved_display {
            (
                resolved_window
                    .or_else(|| restored_session.as_ref().and_then(|session| session.window)),
                saved_window_uuid,
            )
        } else if restored_session.is_some() {
            (
                restored_session.as_ref().and_then(|session| session.window),
                saved_window_uuid,
            )
        } else {
            (resolved_window, None)
        };
        let session_window_startup_fallback = (restored_session.is_some()
            && !restore_uses_saved_display)
            .then_some(resolved_window)
            .flatten();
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
                SearchEvent::Cancelled => this.escape_sidebar_search(window, cx),
                SearchEvent::Next => this.move_sidebar_search_selection(1, cx),
                SearchEvent::Previous => this.move_sidebar_search_selection(-1, cx),
            },
        );
        let sidebar_include_input = cx.new(|cx| {
            SearchInput::new_with(
                "sidebar-include",
                tr!("包含文件（逗号分隔）…", "Include files (comma separated)…"),
                tr!("侧边栏搜索包含文件过滤", "Sidebar search include filter"),
                window,
                cx,
            )
            .centered_line()
        });
        let sidebar_include_events = cx.subscribe_in(
            &sidebar_include_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => this.sidebar_search_filters_changed(window, cx),
                SearchEvent::Submitted => this.submit_sidebar_search(window, cx),
                SearchEvent::Cancelled => this.escape_sidebar_search(window, cx),
                _ => {}
            },
        );
        let sidebar_exclude_input = cx.new(|cx| {
            SearchInput::new_with(
                "sidebar-exclude",
                tr!("排除文件（逗号分隔）…", "Exclude files (comma separated)…"),
                tr!("侧边栏搜索排除文件过滤", "Sidebar search exclude filter"),
                window,
                cx,
            )
            .centered_line()
        });
        let sidebar_exclude_events = cx.subscribe_in(
            &sidebar_exclude_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Changed => this.sidebar_search_filters_changed(window, cx),
                SearchEvent::Submitted => this.submit_sidebar_search(window, cx),
                SearchEvent::Cancelled => this.escape_sidebar_search(window, cx),
                _ => {}
            },
        );
        let sidebar_replace_input = cx.new(|cx| {
            SearchInput::new_with(
                "sidebar-replace",
                tr!("替换为…", "Replace with…"),
                tr!("跨文件替换文本", "Replace across files"),
                window,
                cx,
            )
            .centered_line()
        });
        let sidebar_replace_events = cx.subscribe_in(
            &sidebar_replace_input,
            window,
            |this, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Submitted => this.start_sidebar_replace_all(window, cx),
                SearchEvent::Cancelled => this.escape_sidebar_search(window, cx),
                SearchEvent::Changed => this.sidebar_replace_text_changed(cx),
                _ => {}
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
        let status_bar = cx.new(|_| status_bar::StatusBar::default());
        let menu_bar_focus = cx.focus_handle();
        let quick_focus = cx.focus_handle();
        let image_preview_focus = cx.focus_handle();
        let image_preview_properties_focus = cx.focus_handle();
        let image_preview_close_focus = cx.focus_handle();
        let image_reset_focus = cx.focus_handle();
        let image_cancel_focus = cx.focus_handle();
        let image_apply_focus = cx.focus_handle();
        let image_preset_focuses = std::array::from_fn(|_| cx.focus_handle());
        let outline_focus = cx.focus_handle();
        let sidebar_focus = cx.focus_handle();
        let sidebar_container_focus = cx.focus_handle();
        let sidebar_toggle_focus = cx.focus_handle();
        let workspace_picker_trigger_focus = cx.focus_handle();
        let sidebar_search_toggle_focus = cx.focus_handle();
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
            sidebar_include_input,
            sidebar_exclude_input,
            sidebar_replace_input,
            _sidebar_include_events: sidebar_include_events,
            _sidebar_exclude_events: sidebar_exclude_events,
            _sidebar_replace_events: sidebar_replace_events,
            find_input,
            replace_input,
            _find_events: find_events,
            _replace_events: replace_events,
            status_bar,
            find: FindState::default(),
            palette_visible: false,
            palette_selection: 0,
            palette_scroll: ScrollHandle::new(),
            palette_return_focus: None,
            palette_reopen_origin: None,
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
            tab_overflow: None,
            tab_overflow_focus: cx.focus_handle(),
            tabs_scroll: ScrollHandle::new(),
            sidebar_focus,
            sidebar_container_focus,
            sidebar_toggle_focus,
            workspace_picker_trigger_focus,
            sidebar_search_toggle_focus,
            sidebar_scroll: gpui::UniformListScrollHandle::new(),
            sidebar_browse_scroll: None,
            sidebar_search_scroll: ScrollHandle::new(),
            busy: false,
            pending_preview_open: None,
            pending_image_imports: BTreeMap::new(),
            image_drop_marker: None,
            image_drop_generation: 0,
            folder_scan_generation: 0,
            workspace_watch: None,
            recent_self_writes: Arc::new(workspace_watch::SelfWriteRegistry::new()),
            workspace_watch_starting: false,
            workspace_watch_generation: 0,
            workspace_watch_retry_at: None,
            workspace_watch_retry_attempts: 0,
            workspace_watch_healthy_since: None,
            workspace_watch_rescan_after_restart: false,
            workspace_watch_lifecycle: Default::default(),
            workspace_rescan_coalescer: workspace_watch::RescanCoalescer::new(),
            workspace_rescan_pending: false,
            last_workspace_rescan: None,
            workspace_switch_generation: 0,
            pending_workspace_switch: None,
            recent_workspaces,
            image_imports_inflight: 0,
            image_import_tabs_inflight: BTreeMap::new(),
            discarded_image_import_tabs: std::collections::HashSet::new(),
            external_open_blocked_notified: false,
            image_restores_inflight: 0,
            draft_io: DraftIo::new(),
            recovery_generation: 0,
            recovery_burst_started: None,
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
            pending_external_presents: VecDeque::new(),
            root_ready: false,
            focus_handle,
            menu_bar: MenuBarState::default(),
            menu_bar_focus,
            _menu_bar_focus_events: None,
            _sidebar_menu_focus_events: None,
            #[cfg(test)]
            force_menu_bar: false,
            quick_focus,
            native_menu_state: None,
            probe: None,
            session_restore_queue: VecDeque::new(),
            session_restore_current: None,
            session_restoring: false,
            session_restore_active: None,
            session_window_generation: 0,
            session_window_debounce_started: None,
            session_window: restored_window,
            session_window_uuid: restored_window_uuid,
            session_window_startup_fallback,
            session_window_startup_max_seen: false,
            session_window_startup_unmatched_frames: 0,
            session_window_display_filling_frames: 0,
            window_zoom_restore_until: restored_window
                .filter(|window| window.state == workspace::SessionWindowState::Maximized)
                .map(|_| Instant::now() + Duration::from_millis(400)),
            last_windowed_bounds: restored_window,
            windowed_pre_burst: None,
            windowed_burst_start_restore: None,
            last_windowed_observation: None,
            last_persisted_session: None,
            _window_bounds_events: window_bounds_events,
            _window_activation_events: window_activation_events,
            external_polling_started: false,
            table_view: None,
            table_focus: None,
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
            document_pane_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            image_preview_properties_focus,
            image_preview_close_focus,
            image_reset_focus,
            image_cancel_focus,
            image_apply_focus,
            image_preset_focuses,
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
            system_quit_flushing: false,
            state_dir,
            #[cfg(any(target_os = "macos", test))]
            language_scope,
            language_preference,
            #[cfg(test)]
            language_platform_writer: None,
            updater,
            preferences_visible: false,
            preferences_placement: FloatingPanel,
            preferences_shortcuts_visible: false,
            preferences_focus: cx.focus_handle(),
            preferences_return_focus: None,
            preferences_focus_handles: RefCell::new(BTreeMap::new()),
            preferences_tab_order: RefCell::new(Vec::new()),
            preferences_scroll: ScrollHandle::new(),
            preferences_shortcuts_scroll: ScrollHandle::new(),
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
        let menu_bar_focus = this.menu_bar_focus.clone();
        this._menu_bar_focus_events =
            Some(cx.on_focus_out(&menu_bar_focus, window, |this, _, _, cx| {
                // Focus already left the bar; never pull it back.
                this.dismiss_menu_bar_from_focus_out(cx);
            }));
        let sidebar_menu_focus = this.sidebar_menu_focus.clone();
        this._sidebar_menu_focus_events =
            Some(
                cx.on_focus_out(&sidebar_menu_focus, window, |this, _, _, cx| {
                    // Focus already left the menu; never pull it back.
                    this.dismiss_sidebar_menu_from_focus_out(cx);
                }),
            );
        this.start_external_polling(window, cx);
        this.start_workspace_watch_polling(window, cx);
        this.schedule_update_checks(window, cx);
        this.restore_recovery_at_startup(window, cx);
        this.start_session_capture(window, cx);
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
}
