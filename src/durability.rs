//! Directory-entry durability shared by file and application-state writers.
//!
//! Each writer syncs its temporary file before committing the rename or link.
//! On Unix, the containing directory also needs a sync so the new entry
//! survives a sudden power loss. Non-Unix targets have no portable directory
//! sync in this adapter, so the helper succeeds there. Callers keep their own
//! post-commit error mapping and fault-injection seams.

use std::{fs, io, path::Path};

/// Flush a directory entry change where the platform supports it.
///
/// Unix propagates both open and sync failures. Other platforms return `Ok`
/// without opening the path.
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}
