//! Durable writing preferences owned by the application shell.

use std::{
    fs,
    io::{self, Read as _},
    path::Path,
    sync::Mutex,
};

use crate::durability::{self, AtomicWriteOptions, FileMode};

const FILE_NAME: &str = "writing-prefs.v2";
const SCHEMA: u32 = 2;
const KIND: &str = "writing-preferences";
const MAX_STATE_BYTES: usize = 256 * 1024;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum FontPreference {
    #[default]
    System,
    Serif,
    Mono,
}

impl FontPreference {
    pub(super) fn family(self) -> &'static str {
        match self {
            Self::System => ".SystemUIFont",
            Self::Serif => {
                if cfg!(target_os = "macos") {
                    "New York"
                } else if cfg!(windows) {
                    "Georgia"
                } else {
                    "serif"
                }
            }
            Self::Mono => {
                if cfg!(target_os = "macos") {
                    "Menlo"
                } else if cfg!(windows) {
                    "Consolas"
                } else {
                    "monospace"
                }
            }
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            Self::System => Self::Serif,
            Self::Serif => Self::Mono,
            Self::Mono => Self::System,
        }
    }

    fn decode(value: &str) -> Self {
        match value.trim() {
            "serif" => Self::Serif,
            "mono" => Self::Mono,
            _ => Self::System,
        }
    }

    fn encode(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Serif => "serif",
            Self::Mono => "mono",
        }
    }
}

/// Application-level writing preferences. Window view modes belong to the
/// session; this shape intentionally contains only durable editor settings.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct WritingPreferences {
    pub font: FontPreference,
    pub font_size: f32,
    pub content_width: f32,
}

impl Default for WritingPreferences {
    fn default() -> Self {
        Self {
            font: FontPreference::System,
            font_size: 15.,
            content_width: 760.,
        }
    }
}

impl WritingPreferences {
    pub(super) fn sanitize(mut self) -> Self {
        if !self.font_size.is_finite() {
            self.font_size = Self::default().font_size;
        }
        self.font_size = self.font_size.clamp(12., 24.);
        if !self.content_width.is_finite() {
            self.content_width = Self::default().content_width;
        }
        self.content_width = self.content_width.clamp(520., 1_200.);
        self
    }

    pub(super) fn with_size_delta(self, delta: f32) -> Self {
        Self {
            font_size: self.font_size + delta,
            ..self
        }
        .sanitize()
    }

    pub(super) fn with_width_delta(self, delta: f32) -> Self {
        Self {
            content_width: self.content_width + delta,
            ..self
        }
        .sanitize()
    }

    fn encode(&self) -> String {
        format!(
            "version=2\nschema={SCHEMA}\nkind={KIND}\nfont={}\nsize={}\nwidth={}\n",
            self.font.encode(),
            self.font_size,
            self.content_width,
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut prefs = Self::default();
        let mut version = None;
        let mut schema = None;
        let mut kind = None;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "version" => version = value.trim().parse::<u32>().ok(),
                "schema" => schema = value.trim().parse::<u32>().ok(),
                "kind" => kind = Some(value.trim()),
                "font" => prefs.font = FontPreference::decode(value),
                "size" => {
                    prefs.font_size = value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|value| value.is_finite())?
                }
                "width" => {
                    prefs.content_width = value
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|value| value.is_finite())?
                }
                _ => {}
            }
        }
        if version? != SCHEMA || schema != Some(SCHEMA) || kind != Some(KIND) {
            return None;
        }
        Some(prefs.sanitize())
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
            tr!(
                "设置文件无法识别，无法保存",
                "The settings file is invalid and couldn't be saved"
            ),
        ));
    }
    if metadata.len() > MAX_STATE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "设置文件过大，无法保存",
                "The settings file is too large and couldn't be saved"
            ),
        ));
    }
    let file = fs::File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() > MAX_STATE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "设置文件无法识别或已过大，无法保存",
                "The settings file is invalid or too large and couldn't be saved"
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("设置文件过大", "The settings file is too large"),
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

pub(super) fn load(state_dir: Option<&Path>) -> WritingPreferences {
    let Some(directory) = state_dir else {
        return WritingPreferences::default();
    };
    match read_text(&directory.join(FILE_NAME)) {
        Ok(Some(text)) => match WritingPreferences::decode(&text) {
            Some(preferences) => preferences,
            None => {
                crate::diagnostics::log_error(
                    "writing preferences file could not be decoded; using defaults",
                );
                WritingPreferences::default()
            }
        },
        Ok(None) => WritingPreferences::default(),
        Err(error) => {
            crate::diagnostics::log_error(&format!(
                "writing preferences read failed; using defaults: {error}"
            ));
            WritingPreferences::default()
        }
    }
}

pub(super) fn save(state_dir: Option<&Path>, preferences: &WritingPreferences) -> io::Result<()> {
    let directory = state_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            tr!(
                "找不到应用数据文件夹",
                "Couldn't find the application data folder"
            ),
        )
    })?;
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let current = read_text(&directory.join(FILE_NAME))?;
    if let Some(text) = current.as_deref() {
        if WritingPreferences::version(text).is_some_and(|version| version > SCHEMA)
            || declared_number(text, "schema").is_some_and(|schema| schema > SCHEMA)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                tr!(
                    "设置文件来自较新版本的轻墨，请升级后再试",
                    "The settings file was saved by a newer version of Inkling; update the app and try again"
                ),
            ));
        }
        if WritingPreferences::decode(text).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "设置文件无法识别，未覆盖原文件",
                    "The settings file is invalid; the original file was not overwritten"
                ),
            ));
        }
    }
    let sanitized = preferences.clone().sanitize();
    write_atomic(directory, &sanitized.encode())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_and_clamp() {
        let prefs = WritingPreferences {
            font: FontPreference::Mono,
            font_size: 30.,
            content_width: 100.,
        }
        .sanitize();
        assert_eq!(prefs.font_size, 24.);
        assert_eq!(prefs.content_width, 520.);
        let decoded = WritingPreferences::decode(&prefs.encode()).unwrap();
        assert_eq!(decoded, prefs);
    }

    #[test]
    fn invalid_versions_and_values_fall_back() {
        assert!(WritingPreferences::decode("version=1\nfont=mono\nsize=nan\nwidth=700").is_none());
        assert!(WritingPreferences::decode("version=1\nfont=mono\nsize=18\nwidth=700").is_none());
        assert!(WritingPreferences::decode("version=3\nfont=mono").is_none());
    }

    #[test]
    fn file_round_trip_uses_the_private_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = WritingPreferences {
            font: FontPreference::Serif,
            font_size: 18.,
            content_width: 880.,
        };
        save(Some(dir.path()), &prefs).unwrap();
        assert_eq!(load(Some(dir.path())), prefs);
    }

    #[test]
    fn unknown_fields_are_not_written_back() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(FILE_NAME),
            "version=2\nschema=2\nkind=writing-preferences\nfont=serif\nsize=18\nwidth=880\nfuture=discard-me\n",
        )
        .unwrap();
        let prefs = load(Some(dir.path()));
        save(Some(dir.path()), &prefs).unwrap();
        let saved = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(!saved.contains("future=discard-me"));
    }

    #[test]
    fn newer_schema_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let future = "version=3\nfuture=true\n";
        fs::write(&path, future).unwrap();
        let error = save(Some(dir.path()), &WritingPreferences::default()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read_to_string(path).unwrap(), future);
    }

    #[test]
    fn newer_envelope_schema_is_also_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let future = "version=2\nschema=3\nkind=writing-preferences\nfuture=true\n";
        fs::write(&path, future).unwrap();
        let error = save(Some(dir.path()), &WritingPreferences::default()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read_to_string(path).unwrap(), future);
    }
}
