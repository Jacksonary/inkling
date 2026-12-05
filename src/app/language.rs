//! Durable UI language preference.
//!
//! The preference is intentionally separate from the writing/workspace state:
//! it must be readable before the window, menus, or session are restored.

use std::{
    fs,
    io::{self, Read as _, Write as _},
    path::Path,
    sync::Mutex,
};

use crate::{
    durability::sync_directory,
    i18n::{self, Lang},
};

const FILE_NAME: &str = "language.v1";
const SCHEMA: u32 = 1;
const KIND: &str = "language";
const MAX_STATE_BYTES: usize = 4 * 1024;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Whether this window owns platform-visible language state.
///
/// Scratch diagnostics persist only their private `language.v1`. Ordinary
/// windows keep mirroring an explicit choice into OS-owned metadata.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LanguageScope {
    #[default]
    Ordinary,
    Diagnostic,
}

#[cfg(any(target_os = "macos", test))]
impl LanguageScope {
    pub(super) fn allows_platform_writes(self) -> bool {
        matches!(self, Self::Ordinary)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LanguagePreference {
    #[default]
    System,
    ZhHans,
    En,
}

impl LanguagePreference {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::System => crate::tr!("跟随系统", "System default"),
            Self::ZhHans => "简体中文",
            Self::En => "English",
        }
    }

    pub(super) fn resolve(self) -> Lang {
        match self {
            Self::System => i18n::system_lang(),
            Self::ZhHans => Lang::ZhHans,
            Self::En => Lang::En,
        }
    }

    fn encode(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::ZhHans => "zh-Hans",
            Self::En => "en",
        }
    }

    fn decode(value: &str) -> Self {
        match value.trim() {
            "zh-Hans" | "zh-CN" | "zh" => Self::ZhHans,
            "en" | "en-US" => Self::En,
            _ => Self::System,
        }
    }

    fn encode_file(self) -> String {
        format!(
            "version=1\nschema={SCHEMA}\nkind={KIND}\nlang={}\n",
            self.encode()
        )
    }

    fn decode_file(text: &str) -> Option<Self> {
        let mut language = Self::default();
        let mut version = None;
        let mut schema = None;
        let mut kind = None;
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key.trim() {
                "version" => version = value.trim().parse::<u32>().ok(),
                "schema" => schema = value.trim().parse::<u32>().ok(),
                "kind" => kind = Some(value.trim()),
                "lang" => language = Self::decode(value),
                _ => {}
            }
        }
        if version? != SCHEMA || schema != Some(SCHEMA) || kind != Some(KIND) {
            return None;
        }
        Some(language)
    }

    fn version(text: &str) -> Option<u32> {
        declared_number(text, "version")
    }
}

fn declared_number(text: &str, wanted: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == wanted)
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

fn read_text(path: &Path) -> io::Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::tr!(
                "语言设置文件不是普通文件",
                "The language setting file is not a regular file"
            ),
        ));
    }
    if metadata.len() > MAX_STATE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::tr!("语言设置文件过大", "The language setting file is too large"),
        ));
    }
    let file = fs::File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() > MAX_STATE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::tr!(
                "语言设置文件不是普通文件或文件过大",
                "The language setting file is not a regular file or is too large"
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::tr!("语言设置文件过大", "The language setting file is too large"),
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn ensure_directory(directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_atomic(
    directory: &Path,
    text: &str,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<SaveOutcome> {
    ensure_directory(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(text.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(directory.join(FILE_NAME))
        .map_err(|error| error.error)?;
    // The rename above is the commit point. From here on the new bytes are
    // visible even when syncing the parent directory fails; callers must keep
    // the selected preference and report uncertain durability instead of
    // rolling back to the old value.
    match sync_parent(directory) {
        Ok(()) => Ok(SaveOutcome::Durable),
        Err(error) => Ok(SaveOutcome::CommittedButUncertain(error)),
    }
}

pub(super) fn load(state_dir: Option<&Path>) -> LanguagePreference {
    load_with_presence(state_dir).0
}

/// Returns the preference and whether a valid preference file existed.
///
/// Startup only reconciles the macOS per-app language override when the file
/// exists. A first launch must not erase a language chosen through macOS
/// System Settings -> Language & Region -> Applications.
pub(super) fn load_with_presence(state_dir: Option<&Path>) -> (LanguagePreference, bool) {
    let Some(directory) = state_dir else {
        return (LanguagePreference::default(), false);
    };
    match read_text(&directory.join(FILE_NAME)) {
        Ok(Some(text)) => match LanguagePreference::decode_file(&text) {
            Some(preference) => (preference, true),
            None => (LanguagePreference::default(), false),
        },
        _ => (LanguagePreference::default(), false),
    }
}

/// Result of replacing `language.v1`.
///
/// The rename into `language.v1` is the commit point. A failure to sync the
/// parent directory after that rename means the new preference is already
/// visible to readers, but its durability across a sudden power loss could not
/// be confirmed.
#[derive(Debug)]
pub(super) enum SaveOutcome {
    Durable,
    CommittedButUncertain(io::Error),
}

impl SaveOutcome {
    #[cfg(test)]
    pub(super) fn durability_error(&self) -> Option<&io::Error> {
        match self {
            Self::Durable => None,
            Self::CommittedButUncertain(error) => Some(error),
        }
    }
}

pub(super) fn save(
    state_dir: Option<&Path>,
    preference: LanguagePreference,
) -> io::Result<SaveOutcome> {
    save_with_parent_sync(state_dir, preference, sync_directory)
}

fn save_with_parent_sync(
    state_dir: Option<&Path>,
    preference: LanguagePreference,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<SaveOutcome> {
    let directory = state_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            crate::tr!(
                "找不到应用数据目录",
                "Couldn't find the application data folder"
            ),
        )
    })?;
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let current = read_text(&directory.join(FILE_NAME))?;
    if let Some(text) = current.as_deref() {
        if LanguagePreference::version(text).is_some_and(|version| version > SCHEMA)
            || declared_number(text, "schema").is_some_and(|schema| schema > SCHEMA)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::tr!(
                    "语言设置由更高版本的轻墨保存",
                    "The language setting was saved by a newer version of Inkling"
                ),
            ));
        }
        if LanguagePreference::decode_file(text).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                crate::tr!(
                    "语言设置文件格式无效，未覆盖原文件",
                    "The language setting file is invalid; the original file was not overwritten"
                ),
            ));
        }
    }
    write_atomic(directory, &preference.encode_file(), sync_parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_uses_the_current_envelope() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(load(Some(directory.path())), LanguagePreference::System);
        save(Some(directory.path()), LanguagePreference::En).unwrap();
        assert_eq!(load(Some(directory.path())), LanguagePreference::En);
        assert_eq!(
            fs::read_to_string(directory.path().join(FILE_NAME)).unwrap(),
            "version=1\nschema=1\nkind=language\nlang=en\n"
        );
    }

    #[test]
    fn presence_distinguishes_first_launch_from_a_saved_choice() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            load_with_presence(Some(directory.path())),
            (LanguagePreference::System, false)
        );
        save(Some(directory.path()), LanguagePreference::En).unwrap();
        assert_eq!(
            load_with_presence(Some(directory.path())),
            (LanguagePreference::En, true)
        );
    }

    #[test]
    fn newer_versions_are_never_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let future = "version=2\nschema=1\nkind=language\nlang=en\n";
        fs::write(&path, future).unwrap();
        let error = save(Some(directory.path()), LanguagePreference::ZhHans).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read_to_string(path).unwrap(), future);
    }

    #[test]
    fn corrupt_files_are_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let corrupt = "version=1\nschema=1\nkind=language\nlang=en\nversion=nope\n";
        fs::write(&path, corrupt).unwrap();
        let error = save(Some(directory.path()), LanguagePreference::ZhHans).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(path).unwrap(), corrupt);
    }

    #[test]
    fn newer_schema_versions_are_never_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let future = "version=1\nschema=2\nkind=language\nlang=en\n";
        fs::write(&path, future).unwrap();
        let error = save(Some(directory.path()), LanguagePreference::ZhHans).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read_to_string(path).unwrap(), future);
    }

    #[test]
    fn unknown_language_values_fall_back_to_follow_system() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        fs::write(&path, "version=1\nschema=1\nkind=language\nlang=ja\n").unwrap();
        assert_eq!(load(Some(directory.path())), LanguagePreference::System);
    }

    #[test]
    fn locale_aliases_decode_to_the_supported_catalogs() {
        assert_eq!(
            LanguagePreference::decode("zh-Hans"),
            LanguagePreference::ZhHans
        );
        assert_eq!(
            LanguagePreference::decode("zh-CN"),
            LanguagePreference::ZhHans
        );
        assert_eq!(LanguagePreference::decode("zh"), LanguagePreference::ZhHans);
        assert_eq!(LanguagePreference::decode("en"), LanguagePreference::En);
        assert_eq!(LanguagePreference::decode("en-US"), LanguagePreference::En);
        assert_eq!(LanguagePreference::decode("fr"), LanguagePreference::System);
    }

    #[test]
    fn explicit_choices_ignore_the_system_locale() {
        assert_eq!(LanguagePreference::ZhHans.resolve(), Lang::ZhHans);
        assert_eq!(LanguagePreference::En.resolve(), Lang::En);
    }

    #[test]
    fn language_names_stay_as_endonyms_in_every_ui_language() {
        for ui in [Lang::ZhHans, Lang::En] {
            crate::i18n::with_lang(ui, || {
                assert_eq!(LanguagePreference::ZhHans.label(), "简体中文");
                assert_eq!(LanguagePreference::En.label(), "English");
            });
        }
    }

    #[test]
    fn the_system_label_follows_the_ui_language() {
        crate::i18n::with_lang(Lang::ZhHans, || {
            assert_eq!(LanguagePreference::System.label(), "跟随系统");
        });
        crate::i18n::with_lang(Lang::En, || {
            assert_eq!(LanguagePreference::System.label(), "System default");
        });
    }

    #[test]
    fn saving_without_a_state_directory_reports_not_found() {
        let error = save(None, LanguagePreference::En).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn loading_never_creates_the_state_directory() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not-created");
        assert_eq!(
            load_with_presence(Some(&missing)),
            (LanguagePreference::System, false)
        );
        assert!(!missing.exists());
    }

    #[test]
    fn parent_sync_failure_after_rename_keeps_the_new_committed_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        save(Some(directory.path()), LanguagePreference::En).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("lang=en"));

        let outcome =
            save_with_parent_sync(Some(directory.path()), LanguagePreference::ZhHans, |_| {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            })
            .unwrap();
        let error = outcome
            .durability_error()
            .expect("post-commit sync failure is reported");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(load(Some(directory.path())), LanguagePreference::ZhHans);
        assert!(fs::read_to_string(path).unwrap().contains("lang=zh-Hans"));
    }

    #[test]
    fn successful_parent_sync_reports_durable_commit() {
        let directory = tempfile::tempdir().unwrap();
        let outcome =
            save_with_parent_sync(Some(directory.path()), LanguagePreference::En, |_| Ok(()))
                .unwrap();
        assert!(outcome.durability_error().is_none());
        assert_eq!(load(Some(directory.path())), LanguagePreference::En);
    }
}
