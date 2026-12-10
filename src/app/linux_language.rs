//! Linux launcher name synchronization.
//!
//! `install.sh` copies the bundle's `.desktop` entry into the per-user
//! applications directory. Desktop environments prefer `Name[locale]` over
//! `Name`, so the launcher would keep following the system locale even after
//! the user changes Inkling's in-app language. On startup we rewrite the
//! per-user `[Desktop Entry]` name to a single `Name=` in the active UI
//! language and drop its `Name[locale]` variants, so the launcher matches the
//! app's primary UI locale. Other groups, including desktop actions, are left
//! alone.
//!
//! Only the per-user file is touched. The copy inside the install prefix is
//! application data shared by every user; rewriting it would need root in many
//! installs, and it is not what the launcher reads anyway.
#![cfg(target_os = "linux")]

use std::{
    env,
    ffi::OsStr,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

use crate::durability::{self, AtomicWriteOptions, FileMode, StagedWrite};

use crate::i18n::Lang;

const DESKTOP_FILE: &str = "local.inkling.app.desktop";

/// The launcher name for a UI language.
fn display_name(lang: Lang) -> &'static str {
    match lang {
        Lang::ZhHans => "轻墨",
        Lang::En => "Inkling",
    }
}

/// Rewrite the `[Desktop Entry]` `Name=` and remove its locale variants.
///
/// Locale variants are removed only from a desktop-entry group that also has
/// a base `Name=` line. A `Name=` in another group does not authorize removal.
/// Everything else is copied byte for byte, including the original line
/// endings. Returns `None` when nothing changed, so callers can skip the write.
pub(super) fn updated_desktop_text(text: &str, display_name: &str) -> Option<String> {
    let name = format!("Name={display_name}");
    let mut output = String::with_capacity(text.len());
    let mut in_desktop_entry = false;
    let mut group = String::new();

    for line in text.split_inclusive('\n') {
        let (body, _) = split_line_ending(line);
        if body.starts_with('[') && body.ends_with(']') {
            rewrite_group(&mut output, &group, in_desktop_entry, &name);
            group.clear();
            in_desktop_entry = body == "[Desktop Entry]";
        }
        group.push_str(line);
    }
    rewrite_group(&mut output, &group, in_desktop_entry, &name);

    (output != text).then_some(output)
}

/// Rewrite one complete group, preserving groups without a base `Name=`.
fn rewrite_group(output: &mut String, group: &str, desktop_entry: bool, name: &str) {
    let has_plain_name = group
        .split_inclusive('\n')
        .any(|line| split_line_ending(line).0.starts_with("Name="));
    if !desktop_entry || !has_plain_name {
        output.push_str(group);
        return;
    }

    for line in group.split_inclusive('\n') {
        let (body, ending) = split_line_ending(line);
        if body.starts_with("Name[") {
            // Every localized variant would shadow the plain `Name=` line, so
            // remove them and let the app's primary UI locale win.
            continue;
        }
        if body.starts_with("Name=") {
            output.push_str(name);
        } else {
            output.push_str(body);
        }
        output.push_str(ending);
    }
}

/// Split one `split_inclusive` line into its content and original ending.
fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

/// Update the per-user launcher entry to match the in-app language.
///
/// Returns `Ok(true)` when the file was rewritten, `Ok(false)` when there is
/// nothing to do (no entry, a symlink, a non-regular file, or already
/// synchronized). IO failures are reported so the caller can decide whether to
/// log them; nothing here panics.
pub(super) fn sync_desktop_name(lang: Lang) -> io::Result<bool> {
    let Some(path) = desktop_file_path() else {
        return Ok(false);
    };
    sync_desktop_name_at(&path, lang)
}

/// Testable core of [`sync_desktop_name`].
fn sync_desktop_name_at(path: &Path, lang: Lang) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // Never follow a symlink: the desktop file may point somewhere the user
    // does not want overwritten by an app detail like the launcher name.
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(false);
    }

    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };

    let Some(updated) = updated_desktop_text(&text, display_name(lang)) else {
        return Ok(false);
    };

    let Some(directory) = path.parent() else {
        return Ok(false);
    };
    // `commit` renames the temporary file over the entry atomically, so a
    // crash or a concurrent launcher read never observes a partial file. This
    // path historically does not sync the parent directory.
    let mode = metadata.permissions().mode();
    let mut staged = StagedWrite::create(
        path,
        &AtomicWriteOptions {
            file_mode: FileMode::Unix(mode),
            parent_sync: crate::durability::ParentSync::Skip,
            ..AtomicWriteOptions::default()
        },
    )?;
    staged.write_all(updated.as_bytes())?;
    staged.sync()?;
    staged.commit()?;
    Ok(true)
}

/// `$XDG_DATA_HOME/applications/local.inkling.app.desktop`, falling back to
/// `$HOME/.local/share/applications/local.inkling.app.desktop`.
fn desktop_file_path() -> Option<PathBuf> {
    let data_home = env::var_os("XDG_DATA_HOME");
    let home = env::var_os("HOME");
    desktop_file_path_from(data_home.as_deref(), home.as_deref())
}

fn desktop_file_path_from(data_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let relative = Path::new("applications").join(DESKTOP_FILE);
    if let Some(data_home) = data_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(data_home).join(relative));
    }
    let home = home.filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join(".local/share").join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP: &str = "\
[Desktop Entry]
Type=Application
Version=1.0
Name=Inkling
Name[zh_CN]=轻墨
Name[zh_TW]=輕墨
GenericName=Markdown Editor
GenericName[zh_CN]=Markdown 编辑器
Comment=Open and edit local Markdown notes
Comment[zh_CN]=打开并编辑本地 Markdown 笔记
Exec=inkling %F
TryExec=inkling
Icon=inkling
Terminal=false
Categories=Office;TextEditor;
Keywords=markdown;editor;notes;
MimeType=text/markdown;text/plain;
StartupNotify=true
StartupWMClass=local.inkling.app
";

    #[test]
    fn replaces_the_plain_name() {
        let updated = updated_desktop_text(DESKTOP, "轻墨").unwrap();
        assert!(updated.lines().any(|line| line == "Name=轻墨"));
        assert!(!updated.lines().any(|line| line == "Name=Inkling"));
    }

    #[test]
    fn removes_every_locale_specific_name() {
        let updated = updated_desktop_text(DESKTOP, "Inkling").unwrap();
        assert!(!updated.lines().any(|line| line.starts_with("Name[")));
        // Match whole lines: `GenericName[zh_CN]` must stay and would trip a
        // naive substring assertion.
        assert!(!updated.lines().any(|line| line.starts_with("Name[zh_CN]")));
        assert!(!updated.lines().any(|line| line.starts_with("Name[zh_TW]")));
    }

    #[test]
    fn keeps_non_name_fields_verbatim() {
        let updated = updated_desktop_text(DESKTOP, "轻墨").unwrap();
        for line in [
            "[Desktop Entry]",
            "Type=Application",
            "Version=1.0",
            "GenericName=Markdown Editor",
            // Only `Name[...]` variants go away; other localised keys stay.
            "GenericName[zh_CN]=Markdown 编辑器",
            "Comment=Open and edit local Markdown notes",
            "Comment[zh_CN]=打开并编辑本地 Markdown 笔记",
            "Exec=inkling %F",
            "TryExec=inkling",
            "Icon=inkling",
            "Terminal=false",
            "Categories=Office;TextEditor;",
            "Keywords=markdown;editor;notes;",
            "MimeType=text/markdown;text/plain;",
            "StartupNotify=true",
            "StartupWMClass=local.inkling.app",
        ] {
            assert!(
                updated.lines().any(|candidate| candidate == line),
                "missing {line:?}"
            );
        }
        assert!(updated.ends_with('\n'));
        assert!(!updated.ends_with("\n\n"));
    }

    #[test]
    fn an_already_synced_entry_is_unchanged() {
        let text = "[Desktop Entry]\nType=Application\nName=Inkling\nExec=inkling %F\n";
        assert_eq!(updated_desktop_text(text, "Inkling"), None);
    }

    #[test]
    fn a_missing_desktop_entry_group_is_unchanged() {
        assert_eq!(updated_desktop_text("Name=轻墨\n", "Inkling"), None);
    }

    #[test]
    fn locale_variants_alone_are_a_change() {
        let text = "[Desktop Entry]\nName=轻墨\nName[zh_CN]=轻墨\n";
        let updated = updated_desktop_text(text, "轻墨").unwrap();
        assert_eq!(updated, "[Desktop Entry]\nName=轻墨\n");
    }

    #[test]
    fn leaves_name_keys_in_desktop_actions_alone() {
        let text = "[Desktop Entry]\nName=Inkling\nName[zh_CN]=轻墨\n[Desktop Action new]\nName=New Window\nName[zh_CN]=新建窗口\nExec=inkling\n";
        let updated = updated_desktop_text(text, "轻墨").unwrap();
        assert_eq!(
            updated,
            "[Desktop Entry]\nName=轻墨\n[Desktop Action new]\nName=New Window\nName[zh_CN]=新建窗口\nExec=inkling\n"
        );
    }

    #[test]
    fn a_missing_name_key_is_not_invented() {
        let text = "[Desktop Entry]\nExec=inkling %F\n";
        assert_eq!(updated_desktop_text(text, "Inkling"), None);
    }

    #[test]
    fn locale_variants_without_a_plain_name_are_unchanged() {
        let text = "[Desktop Entry]\nName[zh_CN]=轻墨\nExec=inkling %F\n";
        assert_eq!(updated_desktop_text(text, "轻墨"), None);
    }

    #[test]
    fn a_name_in_another_group_does_not_authorize_removal() {
        let text = "[Desktop Entry]\nName[zh_CN]=轻墨\nExec=inkling %F\n[Desktop Action new]\nName=New Window\n";
        assert_eq!(updated_desktop_text(text, "轻墨"), None);
    }

    #[test]
    fn locale_variants_before_the_plain_name_are_removed() {
        let text = "[Desktop Entry]\nName[zh_CN]=轻墨\nName=Inkling\n";
        assert_eq!(
            updated_desktop_text(text, "轻墨").unwrap(),
            "[Desktop Entry]\nName=轻墨\n"
        );
    }

    #[test]
    fn preserves_crlf_line_endings() {
        let text = "[Desktop Entry]\r\nName=Inkling\r\nName[zh_CN]=轻墨\r\nExec=inkling %F\r\n";
        let updated = updated_desktop_text(text, "轻墨").unwrap();
        assert_eq!(
            updated,
            "[Desktop Entry]\r\nName=轻墨\r\nExec=inkling %F\r\n"
        );
    }

    #[test]
    fn display_names_match_the_ui_languages() {
        assert_eq!(display_name(Lang::ZhHans), "轻墨");
        assert_eq!(display_name(Lang::En), "Inkling");
    }

    #[test]
    fn xdg_data_home_takes_precedence() {
        let path =
            desktop_file_path_from(Some(OsStr::new("/data")), Some(OsStr::new("/home/user")))
                .unwrap();
        assert_eq!(
            path,
            PathBuf::from("/data/applications/local.inkling.app.desktop")
        );
    }

    #[test]
    fn empty_xdg_data_home_falls_back_to_home() {
        let path =
            desktop_file_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/user"))).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/home/user/.local/share/applications/local.inkling.app.desktop")
        );
    }

    #[test]
    fn no_data_home_and_no_home_means_no_path() {
        assert_eq!(desktop_file_path_from(None, None), None);
        assert_eq!(desktop_file_path_from(None, Some(OsStr::new(""))), None);
    }

    #[test]
    fn sync_rewrites_a_stale_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(DESKTOP_FILE);
        fs::write(
            &path,
            "[Desktop Entry]\nName=Inkling\nName[zh_CN]=轻墨\nExec=inkling %F\n",
        )
        .unwrap();

        assert!(sync_desktop_name_at(&path, Lang::ZhHans).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[Desktop Entry]\nName=轻墨\nExec=inkling %F\n"
        );
        // A second run has nothing left to do.
        assert!(!sync_desktop_name_at(&path, Lang::ZhHans).unwrap());
    }

    #[test]
    fn sync_preserves_file_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(DESKTOP_FILE);
        fs::write(&path, "[Desktop Entry]\nName=轻墨\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        assert!(sync_desktop_name_at(&path, Lang::En).unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[Desktop Entry]\nName=Inkling\n"
        );
    }

    #[test]
    fn sync_ignores_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.desktop");
        fs::write(&target, "Name=Inkling\n").unwrap();
        let link = directory.path().join(DESKTOP_FILE);
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(!sync_desktop_name_at(&link, Lang::ZhHans).unwrap());
        assert_eq!(fs::read_to_string(&target).unwrap(), "Name=Inkling\n");
    }

    #[test]
    fn sync_ignores_missing_and_non_regular_files() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join(DESKTOP_FILE);
        assert!(!sync_desktop_name_at(&missing, Lang::ZhHans).unwrap());

        fs::create_dir(&missing).unwrap();
        assert!(!sync_desktop_name_at(&missing, Lang::ZhHans).unwrap());
    }
}
