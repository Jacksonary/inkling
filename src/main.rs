#[macro_use]
mod i18n;
mod app;
mod assets;
mod document;
mod durability;
mod editor;
mod instance;
mod media;
mod media_remote;
mod reader;
mod rendering;
mod table_bench;
mod tables;
mod update;
mod workspace;

// Exercise the production editor with GPUI's offscreen window in Debug CI.
#[cfg(all(test, debug_assertions))]
#[path = "../tests/qa/editor-offscreen/mod.rs"]
mod editor_offscreen;

use std::{
    cell::RefCell, collections::VecDeque, env, ffi::OsStr, path::PathBuf, rc::Rc, time::Instant,
};

/// Compiled-profile metadata read by the packaging gate. The marker lives in
/// the executable itself; no user-facing CLI flag is added for verification.
const COMPILED_PROFILE_MARKER: &str = concat!(
    "INKLING_COMPILED_PROFILE_V1;profile=",
    env!("INKLING_COMPILED_PROFILE"),
    ";opt_level=",
    env!("INKLING_COMPILED_OPT_LEVEL"),
    ";debug=",
    env!("INKLING_COMPILED_DEBUG"),
    // Optimized builds may place another ASCII constant immediately after this one.
    ";end",
);
const COMPILED_VERSION_MARKER: &str = concat!(
    "INKLING_COMPILED_VERSION_V1;version=",
    env!("CARGO_PKG_VERSION"),
    ";end"
);

use app::Inkling;
use document::{Document, DocumentKind};
use gpui::{App, prelude::*};
use rendering::ExportFormat;

fn main() {
    // Retain the compiled profile marker for package verification. `black_box`
    // keeps the exact bytes in optimized builds without a public output path.
    std::hint::black_box(COMPILED_PROFILE_MARKER);
    std::hint::black_box(COMPILED_VERSION_MARKER);
    let updates_marker = if matches!(option_env!("INKLING_RELEASE_UPDATES"), Some("1")) {
        "INKLING_COMPILED_UPDATES_V1;enabled=yes;end"
    } else {
        "INKLING_COMPILED_UPDATES_V1;enabled=no;end"
    };
    std::hint::black_box(updates_marker);

    // CLI, export, and diagnostics follow the device/global language. A normal
    // GUI replaces this with the saved or application-aware system choice once
    // it reads its state directory.
    i18n::set_lang(i18n::global_system_lang());
    let started = Instant::now();
    let mut arguments = env::args_os().skip(1);
    let argument = arguments.next();

    #[cfg(target_os = "macos")]
    if argument.as_deref() == Some(OsStr::new("--install-update-helper")) {
        if let Err(error) = update::install_macos::run_helper(arguments) {
            eprintln!("Inkling update: {error}");
            std::process::exit(2);
        }
        return;
    }

    if argument.as_deref() == Some(OsStr::new("--table-bench")) {
        if let Err(error) = table_bench::run(started, arguments) {
            eprintln!("{error}");
            std::process::exit(2);
        }
        return;
    }

    let export_kind = match argument.as_deref() {
        Some(flag) if flag == OsStr::new("--export-html") => Some(ExportFormat::Html),
        Some(flag) if flag == OsStr::new("--export-pdf") => Some(ExportFormat::Pdf),
        _ => None,
    };
    if let Some(kind) = export_kind {
        // Headless export follows the global device language, as documented.
        // It must not read a saved preference or reconcile desktop language
        // metadata; the process-wide language was already set above.
        let command = if kind == ExportFormat::Html {
            "--export-html"
        } else {
            "--export-pdf"
        };
        let Some(input) = arguments.next() else {
            eprintln!(
                "{}",
                trf!(
                    "用法：inkling {command} INPUT.md OUTPUT",
                    "Usage: inkling {command} INPUT.md OUTPUT",
                    command = command,
                )
            );
            std::process::exit(2);
        };
        let Some(output) = arguments.next() else {
            eprintln!(
                "{}",
                trf!(
                    "用法：inkling {command} INPUT.md OUTPUT",
                    "Usage: inkling {command} INPUT.md OUTPUT",
                    command = command,
                )
            );
            std::process::exit(2);
        };
        if arguments.next().is_some() {
            eprintln!(
                "{}",
                trf!(
                    "用法：inkling {command} INPUT.md OUTPUT",
                    "Usage: inkling {command} INPUT.md OUTPUT",
                    command = command,
                )
            );
            std::process::exit(2);
        }
        let input = PathBuf::from(input);
        let output = PathBuf::from(output);
        if output.exists() {
            eprintln!(
                "{}",
                trf!(
                    "输出文件已存在，未覆盖：{path}",
                    "The output file already exists and was not overwritten: {path}",
                    path = output.display(),
                )
            );
            std::process::exit(2);
        }
        let result = markdown_export_input(&input)
            .and_then(|input| Document::open(&input))
            .and_then(|(document, text)| {
                rendering::export(&text, Some(&document.path), &output, kind)
            });
        if let Err(error) = result {
            eprintln!(
                "{}",
                trf!("导出失败：{error}", "Export failed: {error}", error = error)
            );
            std::process::exit(2);
        }
        return;
    }

    let smoke = argument.as_deref() == Some(OsStr::new("--smoke-test"));
    let probe_source = argument.as_deref() == Some(OsStr::new("--probe-source"));
    let probe = probe_source || argument.as_deref() == Some(OsStr::new("--probe"));
    #[cfg(target_os = "macos")]
    let _installation_guard = if !smoke && !probe {
        match update::install_macos::guard_gui_startup() {
            Ok(guard) => guard,
            Err(error) => {
                eprintln!("Inkling update: {error}");
                return;
            }
        }
    } else {
        None
    };
    let probe_path = if probe {
        match arguments.next() {
            Some(path) => Some(PathBuf::from(path)),
            None => {
                eprintln!(
                    "{}",
                    tr!(
                        "用法：inkling [--probe | --probe-source] FILE.md [--exercise] [--keep-open]",
                        "Usage: inkling [--probe | --probe-source] FILE.md [--exercise] [--keep-open]",
                    )
                );
                std::process::exit(2);
            }
        }
    } else {
        None
    };
    let mut exercise = false;
    let mut keep_open = false;
    let mut launch_paths = VecDeque::new();
    let diagnostic_data;
    let primary;
    if smoke || probe {
        for flag in arguments {
            exercise |= flag == OsStr::new("--exercise");
            keep_open |= flag == OsStr::new("--keep-open");
        }
        // A diagnostic window may exercise recovery and session behavior,
        // but must not become a writer in the real user state directory.
        let scratch = tempfile::tempdir().unwrap_or_else(|error| launch_error(error));
        workspace::set_runtime_data_dir(scratch.path().to_path_buf());
        // Read-only: diagnostics resolve the scratch directory without ever
        // touching the real state directory or desktop language metadata.
        // Keep the global device language selected above instead of consulting
        // macOS's application-aware preferred-language list for a per-app
        // override.
        diagnostic_data = Some(scratch);
        primary = None;
    } else {
        diagnostic_data = None;
        launch_paths = argument
            .filter(|arg| arg != OsStr::new("--"))
            .into_iter()
            .chain(arguments)
            .map(std::path::absolute)
            .collect::<std::io::Result<_>>()
            .unwrap_or_else(|error| launch_error(error));
        let data_dir = workspace::app_data_dir().unwrap_or_else(|error| launch_error(error));
        // Read the saved UI language before the instance check so a forwarding
        // timeout is shown in the user's chosen language. This path performs no
        // state or desktop writes.
        app::read_language(&data_dir);
        primary = match instance::launch(&data_dir, launch_paths.make_contiguous()) {
            Ok(instance::Launch::Forwarded) => return,
            Ok(instance::Launch::Primary(primary)) => {
                workspace::set_runtime_data_dir(primary.data_dir().to_path_buf());
                Some(primary)
            }
            Err(error) => launch_error(error),
        };
    }
    if let Some(primary) = primary.as_ref() {
        // Only the primary GUI owns OS language reconciliation. Run it after
        // the IPC decision and before creating the native application, menus,
        // or windows. Diagnostics and forwarded launches never reach this
        // path. The entry re-reads language.v1 so a preference saved during
        // startup wins ties.
        app::sync_primary_language(primary.data_dir());
    }

    // Diagnostics already own a scratch state directory. Mark the window before
    // `diagnostic_data` is moved into the platform callback so language changes
    // made in Settings stay inside that scratch directory.
    let diagnostic = diagnostic_data.is_some();
    // Keep the primary guard on the main stack for the entire platform loop.
    // The async window task only needs the inbox path.
    let inbox = primary
        .as_ref()
        .map(|primary| primary.inbox().to_path_buf());
    let mut initial_queue = OpenQueue::default();
    initial_queue.enqueue(launch_paths);
    let launch = Rc::new(RefCell::new(initial_queue));
    let application = gpui_platform::application();
    #[cfg(target_os = "macos")]
    if primary.is_some() {
        let launch = launch.clone();
        application.on_open_urls(move |urls| {
            let mut launch = launch.borrow_mut();
            let paths: Vec<_> = urls
                .iter()
                .filter_map(|url| instance::file_url_path(url))
                .collect();
            launch.invalid_urls |= paths.len() != urls.len();
            launch.enqueue(paths);
            launch.activate_window = true;
        });
    }
    application.run(move |cx: &mut App| {
        if let Some(scratch) = diagnostic_data {
            let mut scratch = Some(scratch);
            cx.on_app_quit(move |_| {
                let scratch = scratch.take();
                async move { drop(scratch) }
            })
            .detach();
        }
        app::bind_keys(cx);
        #[cfg(target_os = "linux")]
        app::configure_platform_prompts(cx);
        if !smoke {
            app::set_menus(cx);
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let main_window = cx
            .open_window(app::window_options(cx), |window, cx| {
                let root = cx.new(|cx| {
                    if diagnostic {
                        Inkling::new_for_diagnostics(window, cx)
                    } else {
                        Inkling::new(window, cx)
                    }
                });
                let weak = root.downgrade();
                window.on_window_should_close(cx, move |window, cx| {
                    weak.update(cx, |this, cx| {
                        if this.has_unsaved() {
                            this.request_quit(window, cx);
                            false
                        } else {
                            true
                        }
                    })
                    .unwrap_or(true)
                });
                root.update(cx, |this, cx| {
                    if smoke {
                        app::smoke_test(this, window, cx);
                    } else if probe {
                        this.start_probe(
                            probe_path.expect("validated probe path"),
                            probe_source,
                            exercise,
                            keep_open,
                            window,
                            cx,
                        );
                    } else {
                        this.restore_session(window, cx);
                        launch.borrow_mut().dispatch(this, window, cx);
                    }
                });
                root
            })
            .expect("open Inkling window");
        if let Some(inbox) = inbox {
            let executor = cx.background_executor().clone();
            cx.spawn(async move |cx| {
                loop {
                    executor.timer(instance::POLL).await;
                    let pending = {
                        let inbox = inbox.clone();
                        executor
                            .spawn(async move { instance::collect(&inbox).unwrap_or_default() })
                            .await
                    };
                    let has_ipc = !pending.is_empty();
                    if has_ipc || launch.borrow().has_work() {
                        if main_window
                            .update(cx, |app, window, cx| {
                                if !app.accepts_external_open() {
                                    return;
                                }
                                let activate_window = {
                                    let mut launch = launch.borrow_mut();
                                    std::mem::take(&mut launch.activate_window)
                                };
                                if has_ipc || activate_window {
                                    cx.activate(true);
                                    window.activate_window();
                                }
                                let mut launch = launch.borrow_mut();
                                for request in pending {
                                    launch.enqueue(request.acknowledge());
                                }
                                launch.dispatch(app, window, cx);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            })
            .detach();
        }
        if smoke {
            // Smoke runs in the launch callback, before Linux starts its calloop
            // event loop. A quit requested there is cleared when the loop starts,
            // so request it from the foreground executor once the loop is live.
            cx.spawn(async move |cx| cx.update(|cx| cx.quit())).detach();
        }
        cx.activate(true);
    });
}

#[derive(Default)]
struct OpenQueue {
    paths: VecDeque<PathBuf>,
    invalid_urls: bool,
    additional_folders: bool,
    activate_window: bool,
}

impl OpenQueue {
    fn enqueue(&mut self, batch: impl IntoIterator<Item = PathBuf>) {
        let mut files = Vec::new();
        let mut folder = None;
        for path in batch {
            if path.is_dir() {
                if folder.is_none() {
                    folder = Some(path);
                } else if folder.as_ref() != Some(&path) {
                    self.additional_folders = true;
                }
            } else {
                files.push(path);
            }
        }
        // A workspace switch replaces the open tab list. Put the folder
        // before the files in this launch so those files remain open.
        self.paths.extend(folder);
        self.paths.extend(files);
    }

    fn has_work(&self) -> bool {
        !self.paths.is_empty()
            || self.invalid_urls
            || self.additional_folders
            || self.activate_window
    }

    fn dispatch(
        &mut self,
        app: &mut Inkling,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Inkling>,
    ) {
        app.open_external_paths(
            &mut self.paths,
            &mut self.invalid_urls,
            &mut self.additional_folders,
            window,
            cx,
        );
    }
}

fn markdown_export_input(path: &std::path::Path) -> std::io::Result<PathBuf> {
    let require_markdown = |path: &std::path::Path| {
        if DocumentKind::from_path(path).is_some_and(DocumentKind::is_markdown) {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                tr!(
                    "此操作仅支持 Markdown",
                    "This action requires a Markdown document"
                ),
            ))
        }
    };
    require_markdown(path)?;
    let path = path.canonicalize()?;
    require_markdown(&path)?;
    Ok(path)
}

fn launch_error(error: std::io::Error) -> ! {
    eprintln!(
        "{}",
        trf!(
            "无法启动轻墨：{error}",
            "Could not start Inkling: {error}",
            error = error,
        )
    );
    std::process::exit(2);
}
