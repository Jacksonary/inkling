//! Platform-specific filesystem primitives.

use std::{fs, io, path::Path};

/// Mode for private application-state files on Unix.
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;

/// Mode for private application-state directories on Unix.
pub(crate) const PRIVATE_DIR_MODE: u32 = 0o700;

/// Create the directory tree and restrict it to the current user on Unix.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    set_private_dir_mode(path)
}

/// Apply the private-directory mode on Unix; a no-op elsewhere.
pub(crate) fn set_private_dir_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Apply the private-file mode on Unix; a no-op elsewhere.
///
/// State files are normally written through `durability`, which applies this
/// mode before the rename. This helper exists for callers that create a file
/// outside that path.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn set_private_file_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Create a temporary directory that only the current user can access.
pub(crate) fn private_tempdir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(PRIVATE_DIR_MODE));
    }
    builder.tempdir_in(parent)
}

/// Device/inode pair identifying a file on Unix.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

/// Extract the identity already carried by `metadata`.
#[cfg(unix)]
pub(crate) fn file_identity_from_metadata(metadata: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt as _;
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

/// Identity of an existing path, or `None` when it cannot be read.
///
/// Unix compares `(device, inode)`, so hard links, symlinks and case aliases
/// agree even when their spelling differs. `app.rs` uses this when deciding
/// whether two paths name the same file.
#[cfg(unix)]
pub(crate) fn file_identity(path: &Path) -> Option<FileIdentity> {
    fs::metadata(path)
        .ok()
        .map(|metadata| file_identity_from_metadata(&metadata))
}

/// Rename `source` to `destination`, failing instead of replacing an existing
/// destination.
///
/// Copying or linking and then unlinking would allow another writer to replace
/// the source between those two steps, so the move must be a single rename.
pub(crate) fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(Into::into)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW},
            core::PCWSTR,
        };

        fn nul_terminated(path: &Path) -> io::Result<Vec<u16>> {
            let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(invalid(tr!(
                    "路径包含空字符",
                    "The path contains a null character"
                )));
            }
            wide.push(0);
            Ok(wide)
        }

        let source = nul_terminated(source)?;
        let destination = nul_terminated(destination)?;
        // No replacement or cross-volume copy flags. The call does not retain
        // the two null-terminated buffers past its return.
        unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
        }
        .map_err(|error| {
            let code = error.code().0 as u32;
            if code & 0xffff_0000 == 0x8007_0000 {
                io::Error::from_raw_os_error((code & 0xffff) as i32)
            } else {
                io::Error::other(error)
            }
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            tr!(
                "此平台不支持安全移动文件",
                "This platform does not support safely moving files"
            ),
        ))
    }
}

#[cfg(windows)]
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_directory_and_file_modes_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("state");
        ensure_private_dir(&directory).unwrap();
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );

        let file = directory.join("state.config");
        fs::write(&file, b"value").unwrap();
        set_private_file_mode(&file).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn file_identity_agrees_for_hard_links_and_differs_across_files() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first.md");
        let second = root.path().join("second.md");
        let link = root.path().join("link.md");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();
        fs::hard_link(&first, &link).unwrap();

        assert_eq!(file_identity(&first), file_identity(&link));
        assert_ne!(file_identity(&first), file_identity(&second));
        assert!(file_identity(&root.path().join("missing.md")).is_none());
    }

    #[test]
    fn rename_exclusive_refuses_an_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.md");
        let destination = root.path().join("destination.md");
        fs::write(&source, b"source").unwrap();
        fs::write(&destination, b"destination").unwrap();

        let error = rename_exclusive(&source, &destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&source).unwrap(), b"source");
        assert_eq!(fs::read(&destination).unwrap(), b"destination");

        let target = root.path().join("moved.md");
        rename_exclusive(&source, &target).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), b"source");
    }
}
