//! Desktop update preferences, scheduling, and settings controls.

use super::{DraftIo, Inkling, header::HeaderTooltip, ui_accent, ui_border, ui_ink, ui_muted};
use crate::{
    durability::{self, AtomicWriteOptions},
    update::{self, AvailableUpdate, Channel},
};
use gpui::{
    Context, FontWeight, PathPromptOptions, Role, SharedString, Window, canvas, div, prelude::*,
    px, rgb,
};
use std::{
    fs, io,
    io::Read as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const PREFS_FILE: &str = "updates.v1";
const GITHUB_URL: &str = "https://github.com/Jacksonary/inkling";
const GITEE_URL: &str = "https://gitee.com/weiguoliu/inkling";
const GITHUB_LICENSE_URL: &str = "https://github.com/Jacksonary/inkling/blob/main/LICENSE";
const ABOUT_APP_NAME: &str = "轻墨 Inkling";
const STARTUP_DELAY: Duration = Duration::from_secs(15);
const SCHEDULER_INTERVAL: Duration = Duration::from_secs(60 * 60);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Preferences {
    automatic: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self { automatic: true }
    }
}

impl Preferences {
    fn decode(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != "version=1" {
            return None;
        }
        let mut automatic_line = lines.next()?;
        // Earlier builds saved the selected channel before the automatic flag.
        if automatic_line.starts_with("channel=") {
            automatic_line = lines.next()?;
        }
        let automatic = match automatic_line.strip_prefix("automatic=")? {
            "true" => true,
            "false" => false,
            _ => return None,
        };
        lines.next().is_none().then_some(Self { automatic })
    }

    fn encode(self) -> String {
        format!("version=1\nautomatic={}\n", self.automatic)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Idle,
    Checking,
    PickingFolder,
    Downloading,
    #[cfg(target_os = "macos")]
    PreparingInstall,
}

#[derive(Default)]
enum Feedback {
    #[default]
    None,
    Current,
    CheckFailed,
    DownloadFailed,
    #[cfg(target_os = "macos")]
    InstallFailed,
}

pub(super) struct Updater {
    desktop: bool,
    configured: bool,
    preferences: Preferences,
    preferences_io: DraftIo,
    checked_at: Option<u64>,
    operation: Operation,
    manual_check: bool,
    available: Option<AvailableUpdate>,
    downloaded: Option<PathBuf>,
    feedback: Feedback,
    #[cfg(target_os = "macos")]
    install_eligible: bool,
    #[cfg(target_os = "macos")]
    prepared_install: Option<update::install_macos::PreparedInstall>,
}

impl Updater {
    pub(super) fn new(desktop: bool, directory: Option<&Path>) -> Self {
        let configured = desktop && update::is_configured();
        let mut preferences = Preferences::default();
        let mut checked_at = None;
        if configured {
            if let Some(directory) = directory {
                match read_preferences(directory) {
                    Ok(Some(saved)) => preferences = saved,
                    Ok(None) => {}
                    // A broken or newer file may contain an opt-out. Don't
                    // start network activity when it couldn't be read.
                    Err(error) => {
                        eprintln!("Inkling update settings: {error}");
                        preferences.automatic = false;
                    }
                }
                checked_at =
                    read_small_file(&directory.join(check_file(Channel::for_current_version())))
                        .ok()
                        .flatten()
                        .and_then(|text| text.trim().parse().ok());
            } else {
                preferences.automatic = false;
            }
        }
        Self {
            desktop,
            configured,
            preferences,
            preferences_io: DraftIo::new(),
            checked_at,
            operation: Operation::Idle,
            manual_check: false,
            available: None,
            downloaded: None,
            feedback: Feedback::None,
            #[cfg(target_os = "macos")]
            install_eligible: configured && update::install_macos::is_eligible_location(),
            #[cfg(target_os = "macos")]
            prepared_install: None,
        }
    }

    pub(super) fn has_update(&self) -> bool {
        self.available.is_some() && self.downloaded.is_none()
    }

    fn begin_check(&mut self, manual: bool, now: u64) -> Option<Channel> {
        if !self.configured {
            return None;
        }
        if self.operation == Operation::Checking && manual {
            // A manual check can observe the existing background request.
            self.manual_check = true;
            return None;
        }
        if self.operation != Operation::Idle
            || (!manual && (!self.preferences.automatic || !check_due(self.checked_at, now)))
        {
            return None;
        }
        self.checked_at = Some(now);
        self.operation = Operation::Checking;
        self.manual_check = manual;
        self.feedback = Feedback::None;
        Some(Channel::for_current_version())
    }

    fn finish_check(&mut self, result: Result<Option<AvailableUpdate>, update::UpdateError>) {
        let manual = self.manual_check;
        self.manual_check = false;
        self.operation = Operation::Idle;
        match result {
            Ok(Some(available)) => {
                if self.available.as_ref().map(AvailableUpdate::version)
                    != Some(available.version())
                {
                    self.downloaded = None;
                }
                self.available = Some(available);
            }
            Ok(None) => {
                self.available = None;
                self.downloaded = None;
                if manual {
                    self.feedback = Feedback::Current;
                }
            }
            Err(error) => {
                eprintln!("Inkling update check: {error}");
                if manual {
                    self.feedback = Feedback::CheckFailed;
                }
            }
        }
    }

    fn status(&self) -> Option<SharedString> {
        #[cfg(target_os = "macos")]
        if self.operation == Operation::PreparingInstall {
            return Some(tr!("正在准备安装更新…", "Preparing to install the update…").into());
        }
        if self.operation == Operation::Downloading {
            return Some(
                tr!(
                    "正在下载和验证更新…",
                    "Downloading and verifying the update…"
                )
                .into(),
            );
        }
        if self.manual_check {
            return Some(tr!("正在检查更新…", "Checking for updates…").into());
        }
        let feedback = match self.feedback {
            Feedback::None => None,
            Feedback::Current => Some(tr!("已是最新版本。", "Inkling is up to date.")),
            Feedback::CheckFailed => Some(tr!(
                "无法确认更新。请稍后重试。",
                "Couldn't confirm whether an update is available. Try again later.",
            )),
            Feedback::DownloadFailed => Some(tr!(
                "无法下载并验证更新。请重试或另选文件夹。",
                "Couldn't download and verify the update. Try again or choose another folder.",
            )),
            #[cfg(target_os = "macos")]
            Feedback::InstallFailed => Some(install_failed_message()),
        };
        if let Some(feedback) = feedback {
            return Some(feedback.into());
        }
        if self.downloaded.is_some() {
            #[cfg(target_os = "macos")]
            if self.install_eligible {
                return Some(
                    tr!(
                        "已验证下载。安装并重启前会保存文档或写入恢复副本。",
                        "Download verified. Inkling saves or creates recovery copies of open documents before restarting.",
                    )
                    .into(),
                );
            }
            return Some(install_instructions().into());
        }
        self.available.as_ref().map(|available| {
            let version = available.version();
            trf!(
                "新版本 {version} 可用。",
                "Version {version} is available.",
                version = version
            )
            .into()
        })
    }
}

impl Inkling {
    pub(super) fn schedule_update_checks(&self, window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(test) || !self.updater.configured {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let mut delay = STARTUP_DELAY;
            loop {
                cx.background_executor().timer(delay).await;
                let active = cx.update(|window, cx| {
                    this.update(cx, |this, cx| this.check_updates(false, window, cx))
                });
                if !matches!(active, Ok(Ok(()))) {
                    break;
                }
                delay = SCHEDULER_INTERVAL;
            }
        })
        .detach();
    }

    fn check_updates(&mut self, manual: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let Some(channel) = self.updater.begin_check(manual, now) else {
            if manual {
                cx.notify();
            }
            return;
        };
        let directory = self.state_dir.clone();
        let check = cx.background_spawn(async move {
            if let Some(directory) = directory {
                // Record attempts as well as successes, so a failed endpoint
                // doesn't get queried every time an offline session starts.
                if let Err(error) = write_atomic(&directory, check_file(channel), &now.to_string())
                {
                    eprintln!("Inkling update check timestamp: {error}");
                }
            }
            update::check(channel)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = check.await;
            _ = cx.update(|_, cx| {
                this.update(cx, |this, cx| {
                    this.updater.finish_check(result);
                    cx.notify();
                })
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn choose_update_preference(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.updater.configured {
            return;
        }
        let automatic = match value {
            "update-automatic-on" => true,
            "update-automatic-off" => false,
            _ => return,
        };
        let preferences = Preferences { automatic };
        if preferences == self.updater.preferences {
            return;
        }
        self.updater.preferences = preferences;
        cx.notify();

        let generation = self.updater.preferences_io.begin();
        let io = self.updater.preferences_io.clone();
        let directory = self.state_dir.clone();
        cx.spawn_in(window, async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    let _guard = io.lock();
                    if !io.is_current(generation) {
                        return Ok(());
                    }
                    save_preferences(directory.as_deref(), preferences)
                })
                .await;
            if let Err(error) = saved {
                eprintln!("Inkling update settings: {error}");
                _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| {
                        if this.updater.preferences_io.is_current(generation) {
                            this.show_alert(
                                tr!("未能保存更新设置", "Update settings weren't saved"),
                                tr!(
                                    "更改已对本次会话生效，重启后可能需要重新设置。",
                                    "Your changes apply to this session. You may need to set them again after restarting.",
                                ),
                                window,
                                cx,
                            );
                        }
                    })
                });
            }
        })
        .detach();
    }

    fn choose_update_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy
            || self.prompting
            || self.quit_requested
            || self.updater.operation != Operation::Idle
        {
            return;
        }
        let Some(update) = self.updater.available.clone() else {
            return;
        };
        self.updater.operation = Operation::PickingFolder;
        self.busy = true;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("选择更新下载文件夹", "Choose a folder for the update").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = picker.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.updater.operation = Operation::Idle;
                    this.busy = false;
                    match picked {
                        Ok(Ok(Some(paths))) if !this.quit_requested => {
                            if let Some(path) = paths.into_iter().next() {
                                this.download_update(update, path, window, cx);
                            }
                        }
                        Ok(Err(error)) => {
                            eprintln!("Inkling update folder picker: {error}");
                            this.updater.feedback = Feedback::DownloadFailed;
                        }
                        _ => {}
                    }
                    cx.notify();
                })
            });
        })
        .detach();
        cx.notify();
    }

    fn download_update(
        &mut self,
        available: AvailableUpdate,
        directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.updater.operation = Operation::Downloading;
        self.updater.feedback = Feedback::None;
        let download = cx.background_spawn(async move { update::download(&available, &directory) });
        cx.spawn_in(window, async move |this, cx| {
            let result = download.await;
            _ = cx.update(|_, cx| {
                this.update(cx, |this, cx| {
                    this.updater.operation = Operation::Idle;
                    match result {
                        Ok(path) => this.updater.downloaded = Some(path),
                        Err(error) => {
                            eprintln!("Inkling update download: {error}");
                            this.updater.feedback = Feedback::DownloadFailed;
                        }
                    }
                    cx.notify();
                })
            });
        })
        .detach();
        cx.notify();
    }

    #[cfg(target_os = "macos")]
    fn install_downloaded_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy
            || self.prompting
            || self.quit_requested
            || !self.updater.install_eligible
            || self.updater.operation != Operation::Idle
        {
            return;
        }
        let (Some(available), Some(archive)) = (
            self.updater.available.clone(),
            self.updater.downloaded.clone(),
        ) else {
            return;
        };
        self.updater.operation = Operation::PreparingInstall;
        self.updater.feedback = Feedback::None;
        let prepare = cx
            .background_spawn(async move { update::install_macos::prepare(&available, &archive) });
        cx.spawn_in(window, async move |this, cx| {
            let prepared = prepare.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    if this.quit_requested || this.busy || this.prompting {
                        this.updater.operation = Operation::Idle;
                    } else {
                        match prepared {
                            Ok(prepared) => {
                                this.updater.prepared_install = Some(prepared);
                                this.request_quit(window, cx);
                                if !this.quit_requested {
                                    // request_quit can refuse, for example if
                                    // the active table edit cannot be committed.
                                    this.cancel_pending_update_install(cx);
                                }
                            }
                            Err(error) => this.update_install_failed(error, window, cx),
                        }
                    }
                    cx.notify();
                })
            });
        })
        .detach();
        cx.notify();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn cancel_pending_update_install(&mut self, cx: &mut Context<Self>) {
        if self.updater.prepared_install.take().is_some() {
            self.updater.operation = Operation::Idle;
            cx.notify();
        }
    }

    #[cfg(all(target_os = "macos", test))]
    pub(super) fn set_pending_update_install_for_test(
        &mut self,
        prepared: update::install_macos::PreparedInstall,
    ) {
        self.updater.operation = Operation::PreparingInstall;
        self.updater.prepared_install = Some(prepared);
    }

    #[cfg(all(target_os = "macos", test))]
    pub(super) fn update_install_is_idle_for_test(&self) -> bool {
        self.updater.operation == Operation::Idle && self.updater.prepared_install.is_none()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn finish_pending_update_install(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(prepared) = self.updater.prepared_install.take() else {
            return true;
        };
        match prepared.spawn() {
            Ok(()) => true,
            Err(error) => {
                self.update_install_failed(error, window, cx);
                false
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn update_install_failed(
        &mut self,
        error: update::install_macos::InstallError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        eprintln!("Inkling update install: {error}");
        self.updater.operation = Operation::Idle;
        self.updater.feedback = Feedback::InstallFailed;
        self.show_alert(
            tr!("无法安装更新", "Couldn't install the update"),
            install_failed_message(),
            window,
            cx,
        );
    }

    pub(super) fn render_update_preferences(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let updater = &self.updater;
        if !updater.desktop {
            return None;
        }
        let version = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .debug_selector(|| "preferences-update-version".to_owned())
                    .text_size(px(12.))
                    .text_color(rgb(ui_muted()))
                    .child(env!("CARGO_PKG_VERSION")),
            )
            .when(updater.configured, |row| {
                row.child(self.update_check_button(cx))
            });
        let title = tr!("软件更新", "Software Updates");
        let current_version = tr!("当前版本", "Installed version");
        if !updater.configured {
            return Some(Self::preference_group(
                title,
                div()
                    .child(Self::preference_row(current_version, version))
                    .child(update_status_text(tr!(
                        "此版本的软件更新不可用。",
                        "Software updates are unavailable in this build.",
                    ))),
            ));
        }
        let busy = updater.operation != Operation::Idle;
        let mut buttons = div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap_2();
        if let Some(downloaded) = &updater.downloaded {
            let path = downloaded.clone();
            let label = if cfg!(target_os = "macos") {
                tr!("在 Finder 中显示", "Show in Finder")
            } else {
                tr!("显示下载文件", "Show Download")
            };
            buttons = buttons.child(
                self.update_button("preferences-update-download", label, cx)
                    .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path))),
            );
            #[cfg(target_os = "macos")]
            if updater.install_eligible {
                buttons = buttons.child(
                    self.update_button(
                        "preferences-update-install",
                        tr!("安装并重启", "Install and Restart"),
                        cx,
                    )
                    .when(!busy, |button| {
                        button.on_click(cx.listener(|this, _, window, cx| {
                            this.install_downloaded_update(window, cx);
                        }))
                    }),
                );
            }
        } else if let Some(available) = &updater.available {
            let notes = available.release_url();
            buttons = buttons
                .child(
                    self.update_button(
                        "preferences-update-notes",
                        tr!("发行说明", "Release Notes"),
                        cx,
                    )
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&notes))),
                )
                .child(
                    self.update_button(
                        "preferences-update-download",
                        tr!("下载更新…", "Download Update…"),
                        cx,
                    )
                    .when(!busy, |button| {
                        button.on_click(cx.listener(|this, _, window, cx| {
                            this.choose_update_folder(window, cx);
                        }))
                    }),
                );
        }
        let automatic = [
            (
                tr!("开启", "On"),
                updater.preferences.automatic,
                "update-automatic-on",
            ),
            (
                tr!("关闭", "Off"),
                !updater.preferences.automatic,
                "update-automatic-off",
            ),
        ];
        let status = updater.status().unwrap_or_default();
        Some(Self::preference_group(
            title,
            div()
                .child(Self::preference_row(current_version, version))
                .child(Self::preference_divider())
                .child(self.render_preference_choices(
                    tr!("自动检查更新", "Check for updates automatically"),
                    &automatic,
                    cx,
                ))
                .when(updater.available.is_some(), |section| {
                    section
                        .child(Self::preference_divider())
                        .child(Self::preference_row("", buttons))
                })
                .when(!status.is_empty(), |section| {
                    section.child(update_status_text(status.clone()))
                })
                .child(super::A11yLiveRegion::new(
                    "preferences-update-status-live",
                    status,
                )),
        ))
    }

    pub(super) fn render_about_preferences(
        &self,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        Self::preference_group(
            tr!("关于", "About"),
            div()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .px_3()
                        .py_2()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(ABOUT_APP_NAME),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(ui_muted()))
                                .child(tr!("原生 Markdown 编辑器", "A native Markdown editor")),
                        ),
                )
                .child(Self::preference_divider())
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .child(self.about_link(
                            cx,
                            "preferences-about-github",
                            "GitHub",
                            tr!(
                                "GitHub 仓库（在浏览器中打开）",
                                "GitHub repository (opens in browser)"
                            ),
                            GITHUB_URL,
                            true,
                        ))
                        .child(self.about_link(
                            cx,
                            "preferences-about-gitee",
                            "Gitee",
                            tr!(
                                "Gitee 镜像（在浏览器中打开）",
                                "Gitee mirror (opens in browser)"
                            ),
                            GITEE_URL,
                            false,
                        ))
                        .child(self.about_link(
                            cx,
                            "preferences-about-license",
                            tr!("许可证", "License"),
                            tr!("许可证（在浏览器中打开）", "License (opens in browser)"),
                            GITHUB_LICENSE_URL,
                            false,
                        )),
                ),
        )
    }

    fn about_link(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        label: &'static str,
        aria_label: &'static str,
        url: &'static str,
        primary: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let focus = self.preference_focus_handle(cx, id.to_owned());
        let handle = focus.handle.clone();
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .role(Role::Link)
            .aria_label(aria_label)
            .flex_none()
            .rounded(px(3.))
            .px(px(2.))
            .text_size(px(12.))
            .text_color(rgb(if primary { ui_ink() } else { ui_muted() }))
            .cursor_pointer()
            .focusable()
            .tab_stop(true)
            .track_focus(&handle)
            .hover(|link| link.text_color(rgb(ui_accent())))
            .focus_visible(|link| link.text_color(rgb(ui_accent())))
            .on_click(move |_, _, cx| cx.open_url(url))
            .child(label)
            .child(
                canvas(
                    move |bounds, _, _| focus.bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
    }

    fn update_check_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let label = tr!("检查更新", "Check for Updates");
        let color = rgb(ui_muted());
        self.preference_control(cx, "preferences-update-check")
            .debug_selector(|| "preferences-update-check".to_owned())
            .size(px(26.))
            .aria_label(label)
            .tooltip(move |_, cx| {
                cx.new(|_| HeaderTooltip {
                    label: label.into(),
                })
                .into()
            })
            .on_click(cx.listener(|this, _, window, cx| this.check_updates(true, window, cx)))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let width = crate::editor::icon::STROKE_14;
                        let color = color.into();
                        // Clockwise circular arrow, on the same 14px grid
                        // and with the same stroke as the shell controls.
                        crate::editor::icon::paint_round_polyline(
                            window,
                            bounds,
                            &[
                                (11.5, 5.),
                                (9.5, 2.8),
                                (6.6, 2.2),
                                (3.9, 3.4),
                                (2.5, 5.9),
                                (2.8, 8.8),
                                (4.7, 11.),
                                (7.5, 11.8),
                                (10.3, 10.7),
                                (11.4, 9.2),
                            ],
                            width,
                            1.15,
                            false,
                            color,
                        );
                        crate::editor::icon::paint_round_polyline(
                            window,
                            bounds,
                            &[(8.2, 5.2), (11.8, 5.2), (11.8, 1.7)],
                            width,
                            1.0,
                            false,
                            color,
                        );
                    },
                )
                .size(px(14.)),
            )
    }

    fn update_button(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        self.preference_control(cx, id)
            .debug_selector(move || id.to_owned())
            .px_2()
            .border_color(rgb(ui_border()))
            .aria_label(label)
            .child(label)
    }

    pub(super) fn render_update_announcement(&self) -> super::A11yLiveRegion {
        let message = if self.updater.has_update() && !self.preferences_visible {
            tr!(
                "有可用的轻墨更新。打开设置查看。",
                "An Inkling update is available. Open Settings for details.",
            )
        } else {
            ""
        };
        super::A11yLiveRegion::new("inkling-update-available-live", message.into())
    }

    pub(super) fn render_update_badge(&self) -> Option<gpui::Div> {
        self.updater.has_update().then(|| {
            div()
                .absolute()
                .top(px(3.))
                .right(px(3.))
                .size(px(6.))
                .rounded_full()
                .bg(rgb(ui_accent()))
        })
    }
}

fn update_status_text(message: impl Into<SharedString>) -> gpui::Div {
    div()
        .px_3()
        .pb_2()
        .text_size(px(12.))
        .text_color(rgb(ui_muted()))
        .child(message.into())
}

fn install_instructions() -> &'static str {
    if cfg!(target_os = "macos") {
        tr!(
            "已验证下载。退出轻墨，解压文件，然后用新版替换“应用程序”中的 Inkling.app。",
            "Download verified. Quit Inkling, extract the archive, and replace Inkling.app in Applications.",
        )
    } else if cfg!(windows) {
        tr!(
            "已验证下载。退出轻墨，将压缩包解压到新文件夹，然后打开其中的 inkling.exe。",
            "Download verified. Quit Inkling, extract the archive into a new folder, and open inkling.exe.",
        )
    } else {
        tr!(
            "已验证下载。退出轻墨，解压归档，然后运行其中的 install.sh。",
            "Download verified. Quit Inkling, extract the archive, then run its install.sh.",
        )
    }
}

#[cfg(target_os = "macos")]
fn install_failed_message() -> &'static str {
    tr!(
        "自动安装未完成。可以重试，或在 Finder 中查看已验证的压缩包并手动安装。",
        "The update couldn't be installed automatically. Try again, or show the verified archive in Finder and install it manually.",
    )
}

fn check_file(channel: Channel) -> &'static str {
    match channel {
        Channel::Stable => "updates-last-stable.v1",
        Channel::Beta => "updates-last-beta.v1",
        Channel::Alpha => "updates-last-alpha.v1",
    }
}

fn check_due(last: Option<u64>, now: u64) -> bool {
    // Let a reversed wall clock recover immediately. Do not trust a future
    // timestamp to suppress checks indefinitely.
    last.and_then(|last| now.checked_sub(last))
        .is_none_or(|elapsed| elapsed >= CHECK_INTERVAL.as_secs())
}

fn read_small_file(path: &Path) -> io::Result<Option<String>> {
    const LIMIT: u64 = 256;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > LIMIT {
        return Err(io::Error::other("invalid update state file"));
    }
    let mut text = String::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::other("update state file is too large"));
    }
    Ok(Some(text))
}

fn read_preferences(directory: &Path) -> io::Result<Option<Preferences>> {
    read_small_file(&directory.join(PREFS_FILE))?
        .map(|text| {
            Preferences::decode(&text).ok_or_else(|| io::Error::other("invalid update settings"))
        })
        .transpose()
}

fn save_preferences(directory: Option<&Path>, preferences: Preferences) -> io::Result<()> {
    let directory = directory.ok_or_else(|| io::Error::other("missing app data directory"))?;
    // Preserve malformed files and settings written by a newer build.
    read_preferences(directory)?;
    write_atomic(directory, PREFS_FILE, &preferences.encode())
}

fn write_atomic(directory: &Path, name: &str, text: &str) -> io::Result<()> {
    durability::write_atomic(
        &directory.join(name),
        text.as_bytes(),
        &AtomicWriteOptions {
            create_parent: true,
            ..AtomicWriteOptions::default()
        },
    )?
    .into_result()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_updater() -> Updater {
        let mut updater = Updater::new(false, None);
        updater.configured = true;
        updater
    }

    #[test]
    fn automatic_checks_follow_installed_version_wait_a_day_and_join_manual_requests() {
        let mut updater = configured_updater();
        let start = 1_000_000;
        let day = CHECK_INTERVAL.as_secs();
        let channel = Channel::for_current_version();
        assert_eq!(updater.begin_check(false, start), Some(channel));
        assert!(updater.begin_check(true, start).is_none());
        assert!(updater.manual_check);
        updater.finish_check(Err(update::UpdateError::Network));
        assert!(matches!(updater.feedback, Feedback::CheckFailed));
        assert!(updater.begin_check(false, start + day - 1).is_none());

        assert_eq!(updater.begin_check(false, start + day), Some(channel));
        updater.finish_check(Ok(None));
        assert!(matches!(updater.feedback, Feedback::None));

        updater.preferences.automatic = false;
        assert!(updater.begin_check(false, start + day * 2).is_none());
        assert_eq!(updater.begin_check(true, start + day), Some(channel));
        assert!(check_due(Some(start), start - 1));
    }

    #[test]
    fn update_settings_round_trip_and_preserve_unknown_versions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        assert!(read_preferences(path).unwrap().is_none());
        let preferences = Preferences { automatic: false };
        fs::write(
            path.join(PREFS_FILE),
            "version=1\nchannel=alpha\nautomatic=false\n",
        )
        .unwrap();
        assert!(read_preferences(path).unwrap() == Some(preferences));
        save_preferences(Some(path), preferences).unwrap();
        assert!(read_preferences(path).unwrap() == Some(preferences));
        assert_eq!(
            fs::read_to_string(path.join(PREFS_FILE)).unwrap(),
            "version=1\nautomatic=false\n",
        );

        let newer = "version=2\nchannel=stable\nautomatic=true\n";
        fs::write(path.join(PREFS_FILE), newer).unwrap();
        assert!(save_preferences(Some(path), preferences).is_err());
        assert_eq!(fs::read_to_string(path.join(PREFS_FILE)).unwrap(), newer);
    }

    #[test]
    fn diagnostics_have_no_manual_or_automatic_update_path() {
        let mut updater = Updater::new(false, None);
        assert!(!updater.desktop);
        assert!(updater.begin_check(true, 1_000_000).is_none());
        assert!(updater.begin_check(false, 1_000_000).is_none());
    }
}
