//! Child-process fixture for the crash-recovery acceptance verifier.
//!
//! `crash_recovery_verify.py` copies this crate beside the production
//! `workspace.rs` and runs the `inkling-recovery-child` binary. The binary uses
//! these helpers so both snapshot write and startup read go through the
//! production `StateStore` rather than a second encoding implementation.

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::workspace;

/// The production startup view of the single dirty draft written by the child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredDraft {
    pub workspace: Option<PathBuf>,
    pub active: Option<usize>,
    pub note_path: Option<PathBuf>,
    pub text: String,
    pub format_bits: u8,
}

/// Writes one dirty note draft through the production atomic `StateStore` path.
///
/// The original note is only recorded as a path hint. It is never opened,
/// modified, or replaced by this fixture.
pub fn write_dirty_draft(
    data_dir: &Path,
    workspace_root: &Path,
    note_path: &Path,
    draft_text: &str,
) -> io::Result<()> {
    workspace::StateStore::at(data_dir).write_recovery(&workspace::Recovery {
        workspace: Some(workspace_root.to_path_buf()),
        active: Some(0),
        documents: vec![workspace::RecoveryDocument {
            path: Some(note_path.to_path_buf()),
            text: draft_text.to_owned(),
            format: Default::default(),
        }],
    })
}

/// Reads the recovery snapshot exactly as application startup would.
///
/// `Ok(None)` means no snapshot was present. A corrupt snapshot is surfaced as
/// an error instead of being treated as recovered content.
pub fn read_dirty_draft(data_dir: &Path) -> io::Result<Option<RestoredDraft>> {
    let mut recovery = match workspace::StateStore::at(data_dir).read_recovery_for_startup()? {
        workspace::StartupState::Loaded(None) => return Ok(None),
        workspace::StartupState::Loaded(Some(recovery)) => recovery,
        // A retired layout is backed up and deliberately not restored. Recovery
        // snapshots are never retired today, but the startup view is generic;
        // treat the variant like the app does and report no restored draft.
        workspace::StartupState::Retired { .. } => return Ok(None),
        workspace::StartupState::Preserved { path, error } => {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "startup preserved a malformed recovery file at {}: {error}",
                    path.display()
                ),
            ));
        }
    };
    if recovery.documents.len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "crash fixture expected one draft, found {}",
                recovery.documents.len()
            ),
        ));
    }
    let document = recovery.documents.remove(0);
    Ok(Some(RestoredDraft {
        workspace: recovery.workspace,
        active: recovery.active,
        note_path: document.path,
        text: document.text,
        format_bits: document.format.recovery_bits(),
    }))
}
