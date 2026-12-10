//! Directory-entry durability and atomic file replacement shared by every
//! writer that stages a temporary file and renames it into place.
//!
//! Callers configure [`AtomicWriteOptions`] to keep their existing durability
//! contract: whether the temporary file is synced, whether the containing
//! directory is synced after the rename, which permissions are applied, and
//! whether a post-commit directory-sync failure is reported as a plain error or
//! as a committed-but-uncertain outcome. Non-Unix targets have no portable
//! directory sync in this adapter, so [`sync_directory`] succeeds there.

use std::{
    fs::{self, Permissions},
    io::{self, Write as _},
    path::{Path, PathBuf},
};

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

/// How the containing directory is made durable after the rename commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParentSync {
    /// Do not sync the directory. Used by writers whose historical behavior
    /// never synced the parent (instance pointer, update artifact, launcher
    /// desktop file).
    Skip,
    /// Sync the directory and return any error as a plain `Err` after the
    /// rename has already committed. This preserves the legacy application
    /// state writers.
    Error,
    /// Sync the directory and report a failure as
    /// [`WriteOutcome::CommittedButUncertain`].
    CommittedButUncertain,
}

/// Whether the commit may replace an existing target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clobber {
    Replace,
    NoClobber,
}

/// Permissions applied to the staged temporary file before it is committed.
#[derive(Clone, Debug)]
pub(crate) enum FileMode {
    /// Leave the platform default for a new temporary file.
    Unchanged,
    /// Apply this mode on Unix; a no-op on other platforms.
    Unix(u32),
    /// Read the target's current permissions and copy them to the temporary.
    PreserveExisting,
    /// Apply permissions captured by the caller before staging.
    Permissions(Permissions),
}

/// Configuration for one atomic write.
///
/// The defaults describe a replacing write that fsyncs the temporary and the
/// parent directory and returns a plain error for a post-commit sync failure.
#[derive(Clone, Debug)]
pub(crate) struct AtomicWriteOptions {
    pub file_mode: FileMode,
    /// Create the parent directory first when set; the optional mode is
    /// applied on Unix only.
    pub create_parent: bool,
    pub parent_mode: Option<u32>,
    pub sync_file: bool,
    pub parent_sync: ParentSync,
    pub clobber: Clobber,
    /// Optional temporary-file prefix. `None` keeps the platform default.
    pub temp_prefix: Option<&'static str>,
}

impl Default for AtomicWriteOptions {
    fn default() -> Self {
        Self {
            file_mode: FileMode::Unchanged,
            create_parent: false,
            parent_mode: None,
            sync_file: true,
            parent_sync: ParentSync::Error,
            clobber: Clobber::Replace,
            temp_prefix: None,
        }
    }
}

/// Result of a write whose rename has already committed.
#[derive(Debug)]
pub(crate) enum WriteOutcome {
    /// The commit and every configured sync succeeded.
    Durable,
    /// The new contents are visible, but a post-commit directory sync failed.
    CommittedButUncertain(io::Error),
}

impl WriteOutcome {
    /// Collapse the outcome into the legacy `io::Result<()>` shape, where a
    /// committed-but-uncertain write is reported as an error.
    pub(crate) fn into_result(self) -> io::Result<()> {
        match self {
            Self::Durable => Ok(()),
            Self::CommittedButUncertain(error) => Err(error),
        }
    }
}

pub(crate) fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn ensure_directory(directory: &Path, mode: Option<u32>) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// A temporary file staged next to its target.
///
/// Callers that need a compare-and-swap check between staging and the rename
/// (note contents, downloaded artifacts) use this directly; simple writers use
/// [`write_atomic`] or [`write_atomic_with`].
pub(crate) struct StagedWrite {
    temporary: tempfile::NamedTempFile,
    target: PathBuf,
    sync_file: bool,
}

impl StagedWrite {
    /// Create and configure the temporary file. The target is not touched.
    pub(crate) fn create(target: &Path, options: &AtomicWriteOptions) -> io::Result<Self> {
        let parent = parent_dir(target);
        if options.create_parent {
            ensure_directory(parent, options.parent_mode)?;
        }
        let mut builder = tempfile::Builder::new();
        if let Some(prefix) = options.temp_prefix {
            builder.prefix(prefix);
        }
        let temporary = builder.tempfile_in(parent)?;
        let mut staged = Self {
            temporary,
            target: target.to_path_buf(),
            sync_file: options.sync_file,
        };
        staged.apply_mode(&options.file_mode)?;
        Ok(staged)
    }

    fn apply_mode(&mut self, mode: &FileMode) -> io::Result<()> {
        match mode {
            FileMode::Unchanged => Ok(()),
            FileMode::Unix(mode) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    self.temporary
                        .as_file()
                        .set_permissions(fs::Permissions::from_mode(*mode))
                }
                #[cfg(not(unix))]
                {
                    let _ = mode;
                    Ok(())
                }
            }
            FileMode::PreserveExisting => {
                let permissions = fs::metadata(&self.target)?.permissions();
                self.temporary.as_file().set_permissions(permissions)
            }
            FileMode::Permissions(permissions) => self
                .temporary
                .as_file()
                .set_permissions(permissions.clone()),
        }
    }

    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.temporary.write_all(bytes)
    }

    pub(crate) fn file_mut(&mut self) -> &mut fs::File {
        self.temporary.as_file_mut()
    }

    pub(crate) fn set_permissions(&mut self, permissions: Permissions) -> io::Result<()> {
        self.temporary.as_file().set_permissions(permissions)
    }

    pub(crate) fn metadata(&self) -> io::Result<fs::Metadata> {
        self.temporary.as_file().metadata()
    }

    /// Sync the staged bytes when the caller's contract included a file sync.
    pub(crate) fn sync(&mut self) -> io::Result<()> {
        if self.sync_file {
            self.temporary.as_file().sync_all()?;
        }
        Ok(())
    }

    /// Rename over the target.
    pub(crate) fn commit(self) -> io::Result<()> {
        self.temporary
            .persist(&self.target)
            .map(|_| ())
            .map_err(|error| error.error)
    }

    /// Rename to the target only when it does not exist.
    pub(crate) fn commit_noclobber(self) -> io::Result<()> {
        self.temporary
            .persist_noclobber(&self.target)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}

/// Atomically replace `path` with `bytes` using the platform directory sync.
pub(crate) fn write_atomic(
    path: &Path,
    bytes: &[u8],
    options: &AtomicWriteOptions,
) -> io::Result<WriteOutcome> {
    write_atomic_with(path, bytes, options, sync_directory)
}

/// Atomically replace `path` with `bytes`, using `sync_parent` for the
/// post-commit directory sync so tests and platform adapters can inject a
/// failure or substitute a different sync mechanism.
pub(crate) fn write_atomic_with(
    path: &Path,
    bytes: &[u8],
    options: &AtomicWriteOptions,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<WriteOutcome> {
    let mut staged = StagedWrite::create(path, options)?;
    staged.write_all(bytes)?;
    staged.sync()?;
    match options.clobber {
        Clobber::Replace => staged.commit()?,
        Clobber::NoClobber => staged.commit_noclobber()?,
    }
    finish_parent_sync(path, options.parent_sync, sync_parent)
}

/// Apply the configured post-commit parent sync. The rename has already
/// committed when this is called.
pub(crate) fn finish_parent_sync(
    path: &Path,
    parent_sync: ParentSync,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<WriteOutcome> {
    match parent_sync {
        ParentSync::Skip => Ok(WriteOutcome::Durable),
        ParentSync::Error => {
            sync_parent(parent_dir(path))?;
            Ok(WriteOutcome::Durable)
        }
        ParentSync::CommittedButUncertain => match sync_parent(parent_dir(path)) {
            Ok(()) => Ok(WriteOutcome::Durable),
            Err(error) => Ok(WriteOutcome::CommittedButUncertain(error)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    fn options(mode: FileMode, parent_sync: ParentSync) -> AtomicWriteOptions {
        AtomicWriteOptions {
            file_mode: mode,
            parent_sync,
            ..AtomicWriteOptions::default()
        }
    }

    #[test]
    fn unix_mode_is_applied_and_uncertain_parent_sync_keeps_committed_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state");
        let outcome = write_atomic_with(
            &path,
            b"new state",
            &options(FileMode::Unix(0o600), ParentSync::CommittedButUncertain),
            |_| Err(io::Error::from(ErrorKind::PermissionDenied)),
        )
        .unwrap();
        assert!(matches!(outcome, WriteOutcome::CommittedButUncertain(_)));
        assert_eq!(fs::read(&path).unwrap(), b"new state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn plain_error_mode_reports_a_failure_after_the_rename_committed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state");
        let error = write_atomic_with(
            &path,
            b"committed bytes",
            &options(FileMode::Unchanged, ParentSync::Error),
            |_| Err(io::Error::from(ErrorKind::PermissionDenied)),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"committed bytes");
    }

    #[test]
    fn preserved_permissions_survive_and_skipped_parent_sync_is_not_called() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("note.md");
        fs::write(&path, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let outcome = write_atomic_with(
            &path,
            b"new",
            &options(FileMode::PreserveExisting, ParentSync::Skip),
            |_| panic!("parent sync must not run when it is skipped"),
        )
        .unwrap();
        assert!(matches!(outcome, WriteOutcome::Durable));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
    }

    #[test]
    fn no_clobber_refuses_an_existing_target_and_creates_private_parent() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("private");
        let path = parent.join("state");
        let mut options = options(FileMode::Unix(0o600), ParentSync::Skip);
        options.create_parent = true;
        options.parent_mode = Some(0o700);
        options.clobber = Clobber::NoClobber;
        write_atomic(&path, b"first", &options).unwrap();
        let error = write_atomic(&path, b"second", &options).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }
}
