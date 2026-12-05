//! Platform recycle operations. If recycling is unavailable, return an error;
//! this module deliberately has no permanent-delete implementation.

use std::{io, path::Path};

#[cfg(target_os = "macos")]
pub(super) fn move_to_system_trash(paths: &[(&Path, bool)]) -> io::Result<()> {
    use objc2::rc::{Retained, autoreleasepool};
    use objc2_foundation::{NSFileManager, NSURL};
    use std::{ffi::CString, os::unix::ffi::OsStrExt, ptr::NonNull};

    let manager = NSFileManager::defaultManager();
    let mut trashed: Vec<(Retained<NSURL>, Retained<NSURL>)> = Vec::new();
    autoreleasepool(|_| {
        for (path, is_directory) in paths {
            let native = CString::new(path.as_os_str().as_bytes())?;
            // `native` is a live NUL-terminated filesystem representation.
            let url = unsafe {
                NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
                    NonNull::new(native.as_ptr().cast_mut()).expect("CString is non-null"),
                    *is_directory,
                    None,
                )
            };
            let mut resulting_url = None;
            if let Err(error) =
                manager.trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting_url))
            {
                let message = error.localizedDescription().to_string();
                let mut rollback_errors = Vec::new();
                for (original, trashed_url) in trashed.drain(..).rev() {
                    if let Err(rollback) =
                        manager.moveItemAtURL_toURL_error(&*trashed_url, &*original)
                    {
                        rollback_errors.push(rollback.localizedDescription().to_string());
                    }
                }
                return if rollback_errors.is_empty() {
                    Err(io::Error::other(message))
                } else {
                    Err(io::Error::other(trf!(
                        "无法移入废纸篓：{message}；恢复已移入废纸篓的项目时又出错：{rollback}",
                        "Could not move to the Trash: {message}; restoring the items already moved also failed: {rollback}",
                        message = message,
                        rollback = rollback_errors.join(
                            if crate::i18n::lang() == crate::i18n::Lang::ZhHans {
                                "；"
                            } else {
                                "; "
                            }
                        ),
                    )))
                };
            }
            let Some(resulting_url) = resulting_url else {
                return Err(io::Error::other(tr!(
                    "系统未确认项目已移入废纸篓",
                    "The system did not confirm that the item was moved to the Trash"
                )));
            };
            trashed.push((url, resulting_url));
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
pub(super) fn move_to_system_trash(paths: &[(&Path, bool)]) -> io::Result<()> {
    let output = std::process::Command::new("gio")
        .args(["trash", "--"])
        .args(paths.iter().map(|(path, _)| *path))
        .output()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                trf!(
                    "无法访问系统回收站：{error}",
                    "Could not access the system Recycle Bin: {error}",
                    error = error
                ),
            )
        })?;
    if output.status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    let error = error.trim();
    Err(io::Error::other(if error.is_empty() {
        tr!(
            "系统未能将此项目移入回收站。",
            "The system could not move this item to the Recycle Bin."
        )
        .to_string()
    } else {
        error.to_string()
    }))
}

#[cfg(target_os = "windows")]
pub(super) fn move_to_system_trash(paths: &[(&Path, bool)]) -> io::Result<()> {
    windows_recycle::recycle(paths).map_err(|error| {
        if error.code() == windows::Win32::Foundation::E_ABORT {
            io::Error::other(tr!(
                "系统无法移除此项目，已中止本次操作。",
                "The system could not remove this item; the operation was cancelled."
            ))
        } else {
            io::Error::other(error)
        }
    })
}

#[cfg(target_os = "windows")]
mod windows_recycle {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Component, Path, PathBuf, Prefix},
        sync::{
            Arc,
            atomic::{AtomicI32, Ordering},
        },
    };
    use windows::{
        Win32::{
            Foundation::{E_ABORT, S_OK},
            System::Com::{
                CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            UI::Shell::{
                FOF_NO_UI, FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation,
                IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
                SHCreateItemFromParsingName, SIGDN_FILESYSPATH, TSF_DELETE_RECYCLE_IF_POSSIBLE,
            },
        },
        core::{HRESULT, PCWSTR, Ref, Result, implement},
    };

    pub(super) fn recycle(paths: &[(&Path, bool)]) -> Result<()> {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // This guard is created only after a successful CoInitializeEx.
                unsafe { CoUninitialize() };
            }
        }

        let status = Arc::new(AtomicI32::new(E_ABORT.0));
        // COM interfaces stay on this thread and are dropped before the apartment.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let _apartment = Apartment;
            let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            operation.SetOperationFlags(FOF_NO_UI | FOFX_EARLYFAILURE | FOFX_RECYCLEONDELETE)?;
            for (path, _) in paths {
                let shell_path = shell_path(path);
                let item: IShellItem =
                    SHCreateItemFromParsingName(PCWSTR(shell_path.as_ptr()), None)?;
                let parsed_name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
                if parsed_name.is_null() {
                    return Err(E_ABORT.into());
                }
                let parsed_path = PathBuf::from(OsString::from_wide(parsed_name.as_wide()));
                CoTaskMemFree(Some(parsed_name.as_ptr().cast()));
                // The Shell may normalize extended paths (for example, a file
                // ending in a period). Never recycle a different resolved entry.
                let canonical = path.canonicalize().map_err(|_| E_ABORT)?;
                if parsed_path.canonicalize().ok().as_ref() != Some(&canonical) {
                    return Err(E_ABORT.into());
                }
                let sink: IFileOperationProgressSink = RecycleOnly(status.clone()).into();
                operation.DeleteItem(&item, &sink)?;
            }
            operation.PerformOperations()?;
            if operation.GetAnyOperationsAborted()?.as_bool() {
                return Err(E_ABORT.into());
            }
            HRESULT(status.load(Ordering::Acquire)).ok()
        }
    }

    fn shell_path(path: &Path) -> Vec<u16> {
        let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
        // std::fs::canonicalize returns an extended path. The Shell parser
        // expects the conventional DOS or UNC spelling.
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            match prefix.kind() {
                Prefix::VerbatimDisk(_) => {
                    wide.drain(..4);
                }
                Prefix::VerbatimUNC(_, _) => {
                    wide.splice(..8, [b'\\' as u16, b'\\' as u16]);
                }
                _ => {}
            }
        }
        wide.push(0);
        wide
    }

    #[implement(IFileOperationProgressSink)]
    struct RecycleOnly(Arc<AtomicI32>);

    impl IFileOperationProgressSink_Impl for RecycleOnly_Impl {
        fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> Result<()> {
            // The Shell can omit this flag when an item cannot be recycled.
            // Returning failure here vetoes deletion before the item is touched.
            if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
                return Err(E_ABORT.into());
            }
            Ok(())
        }

        fn PostDeleteItem(
            &self,
            flags: u32,
            _: Ref<IShellItem>,
            result: HRESULT,
            destination: Ref<IShellItem>,
        ) -> Result<()> {
            // A recycled item supplies the resulting Recycle Bin shell item.
            // Do not report success if the Shell only skipped the operation.
            let result = if result.is_err() {
                result
            } else if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 != 0
                && destination.as_ref().is_some()
            {
                S_OK
            } else {
                E_ABORT
            };
            self.0.store(result.0, Ordering::Release);
            Ok(())
        }

        fn StartOperations(&self) -> Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, _: HRESULT) -> Result<()> {
            Ok(())
        }
        fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn PostRenameItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            Ok(())
        }
        fn PostMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            Ok(())
        }
        fn PostCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> Result<()> {
            Ok(())
        }
    }
}
