//! Deliberately small process used by the crash-recovery acceptance verifier.
//!
//! `write` performs the production `StateStore` snapshot write, records a
//! ready marker, then sleeps forever so the parent can SIGKILL this exact
//! process. `restore` performs the production startup read and copies the
//! recovered draft bytes to the requested output path.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process, thread,
};

use inkling_qa_workspace::crash_fixture;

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
        .ok_or("missing command: expected write or restore")?;
    match command.to_str() {
        Some("write") => write_command(args.collect()),
        Some("restore") => restore_command(args.collect()),
        _ => Err("unknown command: expected write or restore".into()),
    }
}

fn write_command(args: Vec<std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let [
        data_dir,
        workspace_root,
        note_path,
        draft_path,
        ready_path,
        nonce,
    ] = args.as_slice()
    else {
        return Err("usage: inkling-recovery-child write <data-dir> <workspace> <note> <draft> <ready> <nonce>".into());
    };
    let draft = fs::read(draft_path)?;
    let draft_text =
        String::from_utf8(draft.clone()).map_err(|error| format!("draft is not UTF-8: {error}"))?;
    crash_fixture::write_dirty_draft(
        Path::new(data_dir),
        Path::new(workspace_root),
        Path::new(note_path),
        &draft_text,
    )?;

    // The marker appears only after the production snapshot write returned, so
    // a parent that observes it knows the kill lands after the write and before
    // any cleanup or quit path.
    let marker = format!(
        "protocol=inkling-crash-recovery-v1\npid={}\nnonce={}\nbytes={}\n",
        process::id(),
        nonce.to_string_lossy(),
        draft.len()
    );
    fs::write(ready_path, marker)?;
    loop {
        thread::sleep(std::time::Duration::from_secs(3600));
    }
}

fn restore_command(args: Vec<std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let [data_dir, output_path, metadata_path] = args.as_slice() else {
        return Err(
            "usage: inkling-recovery-child restore <data-dir> <recovered-output> <metadata>".into(),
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
