//! Application data directory resolution.

use std::{env, ffi::OsStr, io, path::PathBuf};

/// Environment override for the application data directory.
const DATA_DIR_ENV: &str = "INKLING_DATA_DIR";

/// Inputs for [`resolve_app_data_dir`].
///
/// `cfg` fields mirror the environment variables each platform consults, so
/// tests can inject values without mutating the process environment.
struct AppDataDirEnvironment<'a> {
    configured: Option<&'a OsStr>,
    #[cfg(all(unix, not(target_os = "macos")))]
    xdg_data_home: Option<&'a OsStr>,
    #[cfg(windows)]
    local_app_data: Option<&'a OsStr>,
    #[cfg(windows)]
    app_data: Option<&'a OsStr>,
    home: Option<&'a OsStr>,
}

/// Resolve the application data directory from the process environment.
///
/// An explicit `INKLING_DATA_DIR` wins on every platform. Otherwise the
/// platform's conventional per-user data root is used, followed by the home
/// directory fallback for that platform.
pub(crate) fn app_data_dir() -> io::Result<PathBuf> {
    let configured = env::var_os(DATA_DIR_ENV);
    #[cfg(all(unix, not(target_os = "macos")))]
    let xdg_data_home = env::var_os("XDG_DATA_HOME");
    #[cfg(windows)]
    let local_app_data = env::var_os("LOCALAPPDATA");
    #[cfg(windows)]
    let app_data = env::var_os("APPDATA");
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    resolve_app_data_dir(&AppDataDirEnvironment {
        configured: configured.as_deref(),
        #[cfg(all(unix, not(target_os = "macos")))]
        xdg_data_home: xdg_data_home.as_deref(),
        #[cfg(windows)]
        local_app_data: local_app_data.as_deref(),
        #[cfg(windows)]
        app_data: app_data.as_deref(),
        home: home.as_deref(),
    })
}

fn resolve_app_data_dir(directories: &AppDataDirEnvironment<'_>) -> io::Result<PathBuf> {
    if let Some(configured) = non_empty_path(directories.configured) {
        return Ok(configured);
    }

    #[cfg(target_os = "macos")]
    {
        Ok(required_home(directories.home)?.join("Library/Application Support/Inkling"))
    }
    #[cfg(windows)]
    {
        if let Some(base) = non_empty_path(directories.local_app_data)
            .or_else(|| non_empty_path(directories.app_data))
        {
            return Ok(base.join("Inkling"));
        }
        Ok(required_home(directories.home)?.join("AppData/Local/Inkling"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(base) = non_empty_path(directories.xdg_data_home) {
            return Ok(base.join("Inkling"));
        }
        Ok(required_home(directories.home)?.join(".local/share/Inkling"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(required_home(directories.home)?.join(".inkling"))
    }
}

fn non_empty_path(value: Option<&OsStr>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn required_home(home: Option<&OsStr>) -> io::Result<PathBuf> {
    non_empty_path(home).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            tr!("找不到用户目录", "Could not find the home folder"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn app_data_dir_resolution_uses_one_environment_contract() {
        let home = OsStr::new("test-home");
        let configured = OsStr::new("test-configured");
        let directories = AppDataDirEnvironment {
            configured: Some(configured),
            #[cfg(all(unix, not(target_os = "macos")))]
            xdg_data_home: Some(OsStr::new("test-xdg")),
            #[cfg(windows)]
            local_app_data: Some(OsStr::new("test-local")),
            #[cfg(windows)]
            app_data: Some(OsStr::new("test-roaming")),
            home: Some(home),
        };
        assert_eq!(
            resolve_app_data_dir(&directories).unwrap(),
            PathBuf::from(configured)
        );

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let xdg = AppDataDirEnvironment {
                configured: Some(OsStr::new("")),
                xdg_data_home: Some(OsStr::new("test-xdg")),
                home: Some(home),
            };
            assert_eq!(
                resolve_app_data_dir(&xdg).unwrap(),
                PathBuf::from("test-xdg").join("Inkling")
            );
        }
        #[cfg(windows)]
        {
            let local = AppDataDirEnvironment {
                configured: Some(OsStr::new("")),
                local_app_data: Some(OsStr::new("test-local")),
                app_data: Some(OsStr::new("test-roaming")),
                home: Some(home),
            };
            assert_eq!(
                resolve_app_data_dir(&local).unwrap(),
                PathBuf::from("test-local").join("Inkling")
            );
        }

        let fallback = AppDataDirEnvironment {
            configured: Some(OsStr::new("")),
            #[cfg(all(unix, not(target_os = "macos")))]
            xdg_data_home: Some(OsStr::new("")),
            #[cfg(windows)]
            local_app_data: Some(OsStr::new("")),
            #[cfg(windows)]
            app_data: None,
            home: Some(home),
        };
        #[cfg(target_os = "macos")]
        assert_eq!(
            resolve_app_data_dir(&fallback).unwrap(),
            PathBuf::from(home).join("Library/Application Support/Inkling")
        );
        #[cfg(windows)]
        assert_eq!(
            resolve_app_data_dir(&fallback).unwrap(),
            PathBuf::from(home).join("AppData/Local/Inkling")
        );
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(
            resolve_app_data_dir(&fallback).unwrap(),
            PathBuf::from(home).join(".local/share/Inkling")
        );

        let missing_home = AppDataDirEnvironment {
            configured: Some(OsStr::new("")),
            #[cfg(all(unix, not(target_os = "macos")))]
            xdg_data_home: None,
            #[cfg(windows)]
            local_app_data: None,
            #[cfg(windows)]
            app_data: None,
            home: None,
        };
        assert_eq!(
            resolve_app_data_dir(&missing_home).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
