use std::{env, path::PathBuf, sync::OnceLock, time::Instant};
use tauri::Manager;

struct Run {
    started: Instant,
    mode: String,
    path: PathBuf,
    keep_open: bool,
    exercise: bool,
    open_ms: OnceLock<f64>,
    output: Option<PathBuf>,
}

#[derive(serde::Serialize)]
struct Document {
    mode: String,
    text: String,
    read_ms: f64,
    exercise: bool,
}

#[tauri::command]
async fn read_document(run: tauri::State<'_, Run>) -> Result<Document, String> {
    eprintln!("stage: input requested");
    let path = run.path.clone();
    let mode = run.mode.clone();
    let exercise = run.exercise;
    tauri::async_runtime::spawn_blocking(move || {
        let t = Instant::now();
        let text = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
        Ok(Document {
            text,
            mode,
            exercise,
            read_ms: t.elapsed().as_secs_f64() * 1000.,
        })
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
fn stage(name: &str) {
    eprintln!("stage: {name}");
}

#[tauri::command]
fn report_open(run: tauri::State<'_, Run>) {
    let _ = run.open_ms.set(run.started.elapsed().as_secs_f64() * 1000.);
}

#[tauri::command]
fn save_probe(run: tauri::State<'_, Run>, text: String) -> Result<serde_json::Value, String> {
    use std::io::Write;
    let path = run
        .output
        .as_ref()
        .ok_or("启动时传 --output 选择保存副本的位置")?;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    drop(file);
    let saved = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "matches": saved == text.as_bytes() }))
}

#[tauri::command]
fn finish(run: tauri::State<'_, Run>, app: tauri::AppHandle, mut stats: serde_json::Value) {
    stats["elapsed_ms"] = run
        .open_ms
        .get()
        .copied()
        .unwrap_or_else(|| run.started.elapsed().as_secs_f64() * 1000.)
        .into();
    println!("{stats}");
    if !run.keep_open {
        app.exit(if stats.get("error").is_some() { 1 } else { 0 });
    }
}

fn main() {
    let started = Instant::now();
    let mut args = env::args_os().skip(1);
    let mode = args.next().and_then(|s| s.into_string().ok());
    let path = args.next().map(PathBuf::from);
    let (Some(mode), Some(path)) = (mode, path) else {
        eprintln!(
            "用法：inkling-tauri-benchmark source|live|rich|grid FILE.md [--keep-open] [--exercise] [--output PATH]"
        );
        std::process::exit(2);
    };
    if !matches!(mode.as_str(), "source" | "live" | "rich" | "grid") {
        eprintln!("模式必须为 source、live、rich 或 grid");
        std::process::exit(2);
    }
    let flags: Vec<_> = args.collect();
    let output = flags
        .windows(2)
        .find(|pair| pair[0] == "--output")
        .map(|pair| PathBuf::from(&pair[1]));
    let run = Run {
        started,
        mode,
        path,
        keep_open: flags.iter().any(|a| a == "--keep-open"),
        exercise: flags.iter().any(|a| a == "--exercise"),
        open_ms: OnceLock::new(),
        output,
    };
    tauri::Builder::default()
        .manage(run)
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                window.show()?;
                window.set_focus()?;
            }
            Ok(())
        })
        .on_page_load(|_, payload| eprintln!("stage: page {:?} {}", payload.event(), payload.url()))
        .invoke_handler(tauri::generate_handler![
            read_document,
            finish,
            report_open,
            stage,
            save_probe
        ])
        .run(tauri::generate_context!())
        .expect("open Tauri benchmark window");
}
