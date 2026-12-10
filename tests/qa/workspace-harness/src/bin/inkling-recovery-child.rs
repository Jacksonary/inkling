//! Deliberately small process used by the crash-recovery acceptance verifier.
//!
//! `seed` writes a known previous snapshot and exits. `write` publishes a
//! pre-write ready marker, performs the production `StateStore` snapshot write,
//! then publishes a completion marker and sleeps forever. Publishing readiness
//! before the write lets the parent SIGKILL this exact process inside the
//! atomic-write window instead of only after the snapshot is complete.
//! `restore` performs the production startup read and copies the recovered
//! draft bytes to the requested output path.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process, thread,
};

use inkling_qa_workspace::crash_fixture;

const PROTOCOL: &str = "inkling-crash-recovery-v1";

fn main() {
    if let Err(error) = run() {
        eprintln!("inkling-recovery-child: {error}");
        process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let command = args
        .next()
        .ok_or("missing command: expected seed, write, or restore")?;
    match command.to_str() {
        Some("seed") => seed_command(args.collect()),
        Some("write") => write_command(args.collect()),
        Some("restore") => restore_command(args.collect()),
        _ => Err("unknown command: expected seed, write, or restore".into()),
    }
}

fn read_draft(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let draft = fs::read(path)?;
    String::from_utf8(draft)
        .map_err(|error| format!("draft is not UTF-8: {error}").into())
}

fn seed_command(args: Vec<std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let [data_dir, workspace_root, note_path, draft_path] = args.as_slice() else {
        return Err(
            "usage: inkling-recovery-child seed <data-dir> <workspace> <note> <draft>".into(),
        );
    };
    let draft_text = read_draft(Path::new(draft_path))?;
    crash_fixture::write_dirty_draft(
        Path::new(data_dir),
        Path::new(workspace_root),
        Path::new(note_path),
        &draft_text,
    )?;
    Ok(())
}

fn marker(phase: &str, nonce: &std::ffi::OsStr, bytes: usize) -> String {
    format!(
        "protocol={PROTOCOL}\npid={}\nnonce={}\nbytes={bytes}\nphase={phase}\n",
        process::id(),
        nonce.to_string_lossy(),
    )
}

fn write_command(args: Vec<std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let [
        data_dir,
        workspace_root,
        note_path,
        draft_path,
        ready_path,
        done_path,
        nonce,
    ] = args.as_slice()
    else {
        return Err("usage: inkling-recovery-child write <data-dir> <workspace> <note> <draft> <ready> <done> <nonce>".into());
    };
    let draft_text = read_draft(Path::new(draft_path))?;
    let bytes = draft_text.len();

    // Publish readiness before entering the production write. The parent uses
    // this only to learn the PID and byte count; it waits for observable write
    // activity before killing so the signal lands inside the write window.
    fs::write(ready_path, marker("pre-write", nonce, bytes))?;

    crash_fixture::write_dirty_draft(
        Path::new(data_dir),
        Path::new(workspace_root),
        Path::new(note_path),
        &draft_text,
    )?;

    // If the write won the race, say so explicitly. A crash after this marker
    // can only observe the new, complete snapshot.
    fs::write(done_path, marker("write-complete", nonce, bytes))?;
    loop {
        thread::sleep(std::time::Duration::from_secs(3600));
    }
}

fn restore_command(args: Vec<std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let [data_dir, output_path, metadata_path] = args.as_slice() else {
        return Err(
            "usage: inkling-recovery-child restore <data-dir> <recovered-output> <metadata>"
                .into(),
        );
    };
    let Some(restored) = crash_fixture::read_dirty_draft(Path::new(data_dir))? else {
        return Err("no recovery snapshot was found".into());
    };
    fs::write(output_path, restored.text.as_bytes())?;
    fs::write(
        metadata_path,
        format!(
            "pid={}\nworkspace={}\nactive={}\nnote={}\nformat_bits={}\nbytes={}\n",
            process::id(),
            optional_path(&restored.workspace),
            restored
                .active
                .map(|index| index.to_string())
                .unwrap_or_else(|| "none".into()),
            optional_path(&restored.note_path),
            restored.format_bits,
            restored.text.len()
        ),
    )?;
    println!(
        "RESTORED bytes={} note={}",
        restored.text.len(),
        optional_path(&restored.note_path)
    );
    Ok(())
}

fn optional_path(path: &Option<PathBuf>) -> String {
    path.as_deref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "none".into())
}
