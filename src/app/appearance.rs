//! Durable appearance preference owned by the application shell.

use std::{
    fs,
    io::{self, Read as _},
    path::Path,
    sync::Mutex,
};

use super::WindowAppearance;

use crate::durability::{self, AtomicWriteOptions, FileMode};

const FILE_NAME: &str = "appearance.v1";
const SCHEMA: u32 = 1;
const KIND: &str = "appearance";
const MAX_STATE_BYTES: usize = 4 * 1024;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

/// Explicit high-contrast choice.
///
/// GPUI's `WindowAppearance` has no high-contrast variant, and the three
/// desktop platforms expose this preference through unrelated APIs. Inkling
/// therefore keeps this as its own setting and never reports that an OS
/// high-contrast mode was applied automatically.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ContrastPreference {
    #[default]
    Normal,
    High,
}

impl ContrastPreference {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Normal => tr!("标准", "Standard"),
            Self::High => tr!("高对比度", "High contrast"),
        }
    }

    pub(super) fn is_high(self) -> bool {
        self == Self::High
    }

    fn decode(value: &str) -> Self {
        match value.trim() {
            "high" => Self::High,
            _ => Self::Normal,
        }
    }

    fn encode(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MotionPreference {
    #[default]
    Full,
    Reduced,
}

impl MotionPreference {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Full => tr!("完整", "Full"),
            Self::Reduced => tr!("减少动态效果", "Reduce motion"),
        }
    }

    pub(super) fn reduces_motion(self) -> bool {
        self == Self::Reduced
    }

    fn decode(value: &str) -> Self {
        match value.trim() {
            "reduced" => Self::Reduced,
            _ => Self::Full,
        }
    }

    fn encode(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Reduced => "reduced",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AppearanceSettings {
    pub theme: ThemePreference,
    pub contrast: ContrastPreference,
    pub motion: MotionPreference,
}

impl ThemePreference {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::System => tr!("跟随系统", "System"),
            Self::Light => tr!("浅色", "Light"),
            Self::Dark => tr!("深色", "Dark"),
        }
    }

    pub(super) fn appearance(self) -> Option<WindowAppearance> {
        match self {
            Self::System => None,
            Self::Light => Some(WindowAppearance::Light),
            Self::Dark => Some(WindowAppearance::Dark),
        }
    }

    fn decode(value: &str) -> Self {
        match value.trim() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    fn encode(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn version(text: &str) -> Option<u32> {
        declared_number(text, "version")
    }

    fn decode_file(text: &str) -> Option<Self> {
        AppearanceSettings::decode_file(text).map(|settings| settings.theme)
    }
}

impl AppearanceSettings {
    fn encode_file(self) -> String {
        format!(
            "version=1\nschema={SCHEMA}\nkind={KIND}\ntheme={}\ncontrast={}\nmotion={}\n",
            self.theme.encode(),
            self.contrast.encode(),
            self.motion.encode(),
        )
    }

    fn decode_file(text: &str) -> Option<Self> {
        let mut settings = Self::default();
        let mut version = None;
        let mut schema = None;
        let mut kind = None;
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key.trim() {
                "version" => version = value.trim().parse::<u32>().ok(),
                "schema" => schema = value.trim().parse::<u32>().ok(),
                "kind" => kind = Some(value.trim()),
                "theme" => settings.theme = ThemePreference::decode(value),
                "contrast" => settings.contrast = ContrastPreference::decode(value),
                "motion" => settings.motion = MotionPreference::decode(value),
                _ => {}
            }
        }
        if version? != SCHEMA || schema != Some(SCHEMA) || kind != Some(KIND) {
            return None;
        }
        Some(settings)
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
            tr!(
                "外观设置文件异常，无法保存。请检查应用数据目录。",
                "The appearance settings file is invalid; it could not be saved. Check the application data folder."
            ),
        ));
    }
    if metadata.len() > MAX_STATE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "外观设置文件过大，无法保存。请检查应用数据目录。",
                "The appearance settings file is too large; it could not be saved. Check the application data folder."
            ),
        ));
    }
    let file = fs::File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() > MAX_STATE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "外观设置文件异常，无法保存。请检查应用数据目录。",
                "The appearance settings file is invalid; it could not be saved. Check the application data folder."
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "外观设置文件过大",
                "The appearance settings file is too large"
            ),
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_atomic(directory: &Path, text: &str) -> io::Result<()> {
    durability::write_atomic(
        &directory.join(FILE_NAME),
        text.as_bytes(),
        &AtomicWriteOptions {
            file_mode: FileMode::Unix(0o600),
            create_parent: true,
            parent_mode: Some(0o700),
            ..AtomicWriteOptions::default()
        },
    )?
    .into_result()
}

pub(super) fn load(state_dir: Option<&Path>) -> AppearanceSettings {
    let Some(directory) = state_dir else {
        return AppearanceSettings::default();
    };
    match read_text(&directory.join(FILE_NAME)) {
        Ok(Some(text)) => match AppearanceSettings::decode_file(&text) {
            Some(settings) => settings,
            None => {
                crate::diagnostics::log_error(
                    "appearance settings file could not be decoded; using defaults",
                );
                AppearanceSettings::default()
            }
        },
        Ok(None) => AppearanceSettings::default(),
        Err(error) => {
            crate::diagnostics::log_error(&format!(
                "appearance settings read failed; using defaults: {error}"
            ));
            AppearanceSettings::default()
        }
    }
}

pub(super) fn save(state_dir: Option<&Path>, settings: AppearanceSettings) -> io::Result<()> {
    let directory = state_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            tr!("找不到应用的数据目录，无法保存外观设置。", "Could not find the application data folder; the appearance setting could not be saved."),
        )
    })?;
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let current = read_text(&directory.join(FILE_NAME))?;
    if let Some(text) = current.as_deref() {
        if ThemePreference::version(text).is_some_and(|version| version > SCHEMA)
            || declared_number(text, "schema").is_some_and(|schema| schema > SCHEMA)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                tr!(
                    "外观设置由更高版本的轻墨保存，本次未写入。",
                    "The appearance setting was saved by a newer version of Inkling and was not written."
                ),
            ));
        }
        if ThemePreference::decode_file(text).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "外观设置文件格式无效，未覆盖原文件",
                    "The appearance settings file is invalid; the original file was not overwritten"
                ),
            ));
        }
    }
    write_atomic(directory, &settings.encode_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_uses_the_current_envelope() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(load(Some(directory.path())), AppearanceSettings::default());
        let settings = AppearanceSettings {
            theme: ThemePreference::Dark,
            contrast: ContrastPreference::High,
            motion: MotionPreference::Reduced,
        };
        save(Some(directory.path()), settings).unwrap();
        assert_eq!(load(Some(directory.path())), settings);
        assert_eq!(
            fs::read_to_string(directory.path().join(FILE_NAME)).unwrap(),
            "version=1\nschema=1\nkind=appearance\ntheme=dark\ncontrast=high\nmotion=reduced\n"
        );
    }

    #[test]
    fn older_files_default_new_accessibility_preferences() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join(FILE_NAME),
            "version=1\nschema=1\nkind=appearance\ntheme=light\n",
        )
        .unwrap();
        assert_eq!(
            load(Some(directory.path())),
            AppearanceSettings {
                theme: ThemePreference::Light,
                ..Default::default()
            }
        );
    }

    #[test]
    fn newer_versions_are_never_overwritten() {
        for future in [
            "version=2\nschema=1\nkind=appearance\ntheme=dark\n",
            "version=1\nschema=2\nkind=appearance\ntheme=dark\n",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(FILE_NAME);
            fs::write(&path, future).unwrap();
            let error = save(
                Some(directory.path()),
                AppearanceSettings {
                    theme: ThemePreference::Light,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(fs::read_to_string(path).unwrap(), future);
        }
    }

    #[test]
    fn corrupt_files_are_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let corrupt = "version=1\nschema=1\nkind=appearance\ntheme=dark\nversion=not-a-number\n";
        fs::write(&path, corrupt).unwrap();
        let error = save(
            Some(directory.path()),
            AppearanceSettings {
                theme: ThemePreference::Light,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(path).unwrap(), corrupt);
    }

    #[test]
    fn unknown_theme_values_fall_back_to_system() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        fs::write(
            &path,
            "version=1\nschema=1\nkind=appearance\ntheme=solarized\nfuture=discard-me\n",
        )
        .unwrap();
        assert_eq!(load(Some(directory.path())).theme, ThemePreference::System);
        save(Some(directory.path()), AppearanceSettings::default()).unwrap();
        let saved = fs::read_to_string(path).unwrap();
        assert!(!saved.contains("future=discard-me"));
        assert!(saved.contains("theme=system"));
    }
}
