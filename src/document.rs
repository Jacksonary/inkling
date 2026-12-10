//! UTF-8 Markdown/plain-text document state and crash-safe replacement writes.
//!
//! Document kind is inferred from the supported extension and controls whether
//! the editor may use Markdown surfaces. Bytes and line-ending style remain the
//! shared format contract for both kinds. All blocking file work belongs on a
//! background executor. A normal save is optimistic: it re-reads and compares
//! the file immediately before atomic replacement. An outside writer can still
//! race the final comparison and replacement.

use std::{
    borrow::Cow,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use crate::durability::{
    self, AtomicWriteOptions, FileMode, ParentSync, StagedWrite, WriteOutcome, sync_directory,
};

const BOM: &[u8] = b"\xef\xbb\xbf";
const MAX_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(test)]
const TRIAL_BYTES: usize = 2 * 1024 * 1024;
#[cfg(test)]
const TRIAL_LINES: usize = 100_000;

/// The source syntax Inkling uses for an opened document. Only the two common
/// plain-text extensions are intentionally included; other ordinary files stay
/// on the read-only unsupported page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DocumentKind {
    #[default]
    Markdown,
    PlainText,
}

impl DocumentKind {
    /// Classify a path by its case-insensitive extension. Unknown extensions
    /// return `None` so callers can preserve the existing file-selection policy.
    pub fn from_path(path: &Path) -> Option<Self> {
        path.extension()
            .and_then(|extension| extension.to_str())
            .and_then(Self::from_extension)
    }

    pub fn from_extension(extension: &str) -> Option<Self> {
        if ["md", "markdown", "mdown", "mkd", "mkdn"]
            .iter()
            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        {
            Some(Self::Markdown)
        } else if ["txt", "text"]
            .iter()
            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        {
            Some(Self::PlainText)
        } else {
            None
        }
    }

    pub fn is_markdown(self) -> bool {
        self == Self::Markdown
    }

    pub fn is_plain_text(self) -> bool {
        self == Self::PlainText
    }

    /// Default extension used only when a save or path prompt omits one.
    pub fn default_extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::PlainText => "txt",
        }
    }
}

/// Whether a path has one of the editable document extensions.
pub fn is_supported_document(path: &Path) -> bool {
    DocumentKind::from_path(path).is_some()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Format {
    bom: bool,
    crlf: bool,
}

impl Format {
    pub(crate) const fn recovery_bits(self) -> u8 {
        self.bom as u8 | ((self.crlf as u8) << 1)
    }

    pub(crate) const fn from_recovery_bits(bits: u8) -> Option<Self> {
        if bits & !0b11 != 0 {
            return None;
        }
        Some(Self {
            bom: bits & 1 != 0,
            crlf: bits & 2 != 0,
        })
    }

    fn decode(bytes: &[u8]) -> io::Result<(Self, String, bool)> {
        if bytes.starts_with(b"\0\0\xfe\xff") || bytes.starts_with(b"\xff\xfe\0\0") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "此文件使用 UTF-32 编码。请先转换为 UTF-8 再打开。",
                    "This file uses UTF-32. Convert it to UTF-8 before opening it."
                ),
            ));
        }
        if bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "此文件使用 UTF-16 编码。请先转换为 UTF-8 再打开。",
                    "This file uses UTF-16. Convert it to UTF-8 before opening it."
                ),
            ));
        }
        let data = bytes.strip_prefix(BOM).unwrap_or(bytes);
        let text = std::str::from_utf8(data).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "文件不是有效的 UTF-8 文本。请检查编码或将文件转换为 UTF-8。",
                    "This file is not valid UTF-8 text. Check its encoding or convert it to UTF-8."
                ),
            )
        })?;
        if text.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "文件包含无法识别的空字符，可能不是文本文件",
                    "The file contains unrecognized null characters and may not be a text file"
                ),
            ));
        }
        let mut format = Self {
            bom: data.len() != bytes.len(),
            crlf: false,
        };
        let mut lf = false;
        for (i, &byte) in data.iter().enumerate() {
            if byte == b'\n' {
                if i > 0 && data[i - 1] == b'\r' {
                    format.crlf = true;
                } else {
                    lf = true;
                }
            } else if byte == b'\r' && data.get(i + 1) != Some(&b'\n') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    tr!(
                        "文件包含未配对的 CR 换行符。请转换为 LF 或 CRLF 后再打开。",
                        "The file contains a standalone CR line ending. Convert it to LF or CRLF before opening it."
                    ),
                ));
            }
        }
        let mixed_line_endings = format.crlf && lf;
        let text = if format.crlf {
            text.replace("\r\n", "\n")
        } else {
            text.to_owned()
        };
        // A copy of a mixed file uses LF and preserves the original BOM.
        format.crlf &= !mixed_line_endings;
        Ok((format, text, mixed_line_endings))
    }

    fn encode(self, text: &str) -> Vec<u8> {
        let mut normalized = Cow::Borrowed(text);
        if text.as_bytes().contains(&b'\r') {
            let mut line_endings = String::with_capacity(text.len());
            let mut characters = text.chars().peekable();
            while let Some(character) = characters.next() {
                if character == '\r' {
                    if characters.peek() == Some(&'\n') {
                        characters.next();
                    }
                    line_endings.push('\n');
                } else {
                    line_endings.push(character);
                }
            }
            normalized = Cow::Owned(line_endings);
        }
        let text = normalized.as_ref();
        let mut bytes = Vec::with_capacity(text.len() + usize::from(self.bom) * 3);
        if self.bom {
            bytes.extend_from_slice(BOM);
        }
        if self.crlf {
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    bytes.extend_from_slice(b"\r\n");
                }
                bytes.extend_from_slice(line.as_bytes());
            }
        } else {
            bytes.extend_from_slice(text.as_bytes());
        }
        bytes
    }
}

/// Exact external-change result. `Modified` includes replacement by a symlink
/// or another non-regular file, which a normal save will refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalChange {
    Unchanged,
    Modified,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl DiskStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let identity = crate::platform::fs::file_identity_from_metadata(metadata);

        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            device: identity.device,
            #[cfg(unix)]
            inode: identity.inode,
        }
    }
}

#[derive(Clone)]
pub struct Document {
    pub path: PathBuf,
    bytes_on_disk: Arc<Vec<u8>>,
    pub format: Format,
    pub can_replace: bool,
    pub mixed_line_endings: bool,
    /// Shared so a background poll can refresh the stamp after verifying that
    /// a same-content rewrite only changed metadata.
    stamp: Arc<Mutex<DiskStamp>>,
}

/// Result of a save whose replacement or no-clobber rename has either committed
/// or not. Once the rename commits, the new bytes are visible even if the parent
/// directory sync cannot confirm durability across a sudden power loss.
pub enum SaveOutcome {
    Durable(Document),
    CommittedButUncertain(Document, io::Error),
}

impl SaveOutcome {
    /// Splits the committed document snapshot from an optional durability
    /// error. The document is present in both variants because its bytes have
    /// already been installed at the destination.
    pub fn into_parts(self) -> (Document, Option<io::Error>) {
        match self {
            Self::Durable(document) => (document, None),
            Self::CommittedButUncertain(document, error) => (document, Some(error)),
        }
    }

    /// Whether the parent directory sync confirmed the committed name.
    pub fn is_durable(&self) -> bool {
        matches!(self, Self::Durable(_))
    }

    /// Path the committed bytes were installed at.
    pub fn path(&self) -> &Path {
        match self {
            Self::Durable(document) | Self::CommittedButUncertain(document, _) => &document.path,
        }
    }

    fn into_document(self) -> Document {
        self.into_parts().0
    }
}

impl Document {
    pub fn open(path: &Path) -> io::Result<(Self, String)> {
        let path = path.canonicalize()?;
        let (bytes, stamp) = read_snapshot(&path)?;
        let (format, text, mixed_line_endings) = Format::decode(&bytes)?;
        Ok((
            Self {
                path,
                bytes_on_disk: Arc::new(bytes),
                format,
                can_replace: true,
                mixed_line_endings,
                stamp: Arc::new(Mutex::new(stamp)),
            },
            text,
        ))
    }

    #[cfg(test)]
    pub fn open_for_trial(path: &Path) -> io::Result<(Self, String)> {
        let (doc, text) = Self::open(path)?;
        if doc.bytes_on_disk.len() > TRIAL_BYTES
            || text
                .bytes()
                .filter(|&b| b == b'\n')
                .take(TRIAL_LINES)
                .count()
                == TRIAL_LINES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "此版本最多打开 2 MiB、10 万行以内的文档",
                    "This version opens documents up to 2 MiB and 100,000 lines"
                ),
            ));
        }
        Ok((doc, text))
    }

    /// Whether `text` encodes to exactly the bytes this document was opened
    /// from or last saved.
    pub fn matches_disk_text(&self, text: &str) -> bool {
        self.format.encode(text) == *self.bytes_on_disk
    }

    pub fn can_save_in_place(&self) -> bool {
        self.can_replace && !self.mixed_line_endings
    }

    /// Atomically saves a replacement only when the current disk bytes still
    /// match the bytes this document was opened from or last saved.
    ///
    /// A committed replacement whose parent directory could not be synced is
    /// still returned as the new document state. Use [`Self::save_with_durability`]
    /// when the caller needs to distinguish that visible commit from a confirmed
    /// durable write.
    pub fn save(&self, text: &str) -> io::Result<Self> {
        Ok(self
            .save_with_parent_sync(text, sync_directory)?
            .into_document())
    }

    /// Saves a replacement and reports whether the parent directory sync
    /// confirmed durability after the rename commit.
    pub fn save_with_durability(&self, text: &str) -> io::Result<SaveOutcome> {
        self.save_with_parent_sync(text, sync_directory)
    }

    fn save_with_parent_sync(
        &self,
        text: &str,
        sync_parent: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<SaveOutcome> {
        if self.mixed_line_endings {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "文件混用了 LF 和 CRLF 换行符。请另存为副本，原文件将予以保留。",
                    "The file mixes LF and CRLF line endings. Use Save As to create a copy and preserve the original."
                ),
            ));
        }
        if !self.can_replace {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "载入时调整了公式块格式，无法直接保存；请另存为…",
                    "The formula block format was adjusted while loading and cannot be saved in place; use Save As…"
                ),
            ));
        }
        let bytes = self.format.encode(text);
        let (permissions, stamp) = check_replace_target(&self.path, &self.bytes_on_disk)?;
        if bytes == *self.bytes_on_disk {
            return Ok(SaveOutcome::Durable(Self {
                stamp: Arc::new(Mutex::new(stamp)),
                ..self.clone()
            }));
        }
        if permissions.readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr!(
                    "原文件为只读，请另存为其他文件",
                    "The original file is read-only; save it under a different name"
                ),
            ));
        }
        let written = write_file(
            &self.path,
            &bytes,
            WriteMode::Replace {
                expected: self.bytes_on_disk.as_slice(),
                permissions,
            },
            sync_parent,
        )?;
        let stamp = written.stamp;
        Ok(written.into_outcome(Self {
            bytes_on_disk: Arc::new(bytes),
            stamp: Arc::new(Mutex::new(stamp)),
            ..self.clone()
        }))
    }

    /// Writes a new file and never replaces an existing path.
    ///
    /// The existing-file check happens before the no-clobber commit. As with
    /// [`Self::save`], a post-commit parent directory sync failure does not make
    /// the newly visible file look as though it was never created.
    #[cfg(test)]
    pub fn save_as(path: &Path, text: &str, format: Format) -> io::Result<Self> {
        Ok(Self::save_as_with_parent_sync(path, text, format, sync_directory)?.into_document())
    }

    /// Writes a new file without replacing an existing path and reports whether
    /// its parent directory sync confirmed durability.
    pub fn save_as_with_durability(
        path: &Path,
        text: &str,
        format: Format,
    ) -> io::Result<SaveOutcome> {
        Self::save_as_with_parent_sync(path, text, format, sync_directory)
    }

    fn save_as_with_parent_sync(
        path: &Path,
        text: &str,
        format: Format,
        sync_parent: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<SaveOutcome> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other(tr!("请选择一个文件名", "Choose a file name")))?;
        let path = parent_dir(path).canonicalize()?.join(name);
        let bytes = format.encode(text);
        let written = write_file(&path, &bytes, WriteMode::NoClobber, sync_parent)?;
        let stamp = written.stamp;
        Ok(written.into_outcome(Self {
            path,
            bytes_on_disk: Arc::new(bytes),
            format,
            can_replace: true,
            mixed_line_endings: false,
            stamp: Arc::new(Mutex::new(stamp)),
        }))
    }

    /// Exact content comparison. Use this before offering conflict resolution.
    pub fn external_change(&self) -> io::Result<ExternalChange> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ExternalChange::Missing);
            }
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Ok(ExternalChange::Modified);
        }
        match read_file(&self.path) {
            Ok(bytes) if bytes == *self.bytes_on_disk => Ok(ExternalChange::Unchanged),
            Ok(_) => Ok(ExternalChange::Modified),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ExternalChange::Missing),
            Err(error) => Err(error),
        }
    }

    /// Cheap polling check. Unchanged length and mtime return immediately;
    /// possible changes fall through to an exact content comparison.
    pub fn poll_external_change(&self) -> io::Result<ExternalChange> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ExternalChange::Missing);
            }
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Ok(ExternalChange::Modified);
        }
        let observed = DiskStamp::from_metadata(&metadata);
        let stamp = *self
            .stamp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if observed == stamp {
            return Ok(ExternalChange::Unchanged);
        }
        match self.external_change()? {
            ExternalChange::Unchanged => {
                // `touch` or a same-content rewrite changes metadata only.
                // Adopt the observed stamp so the next poll returns through
                // the cheap metadata path instead of re-reading and hashing
                // the whole file every cycle.
                *self
                    .stamp
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = observed;
                Ok(ExternalChange::Unchanged)
            }
            change => Ok(change),
        }
    }

    /// Reloads the current disk document. The caller decides whether to discard
    /// local text only after `external_change` reports a conflict.
    pub fn reload(&self) -> io::Result<(Self, String)> {
        let (bytes, stamp) = read_snapshot(&self.path)?;
        let (format, text, mixed_line_endings) = Format::decode(&bytes)?;
        Ok((
            Self {
                path: self.path.clone(),
                bytes_on_disk: Arc::new(bytes),
                format,
                can_replace: self.can_replace,
                mixed_line_endings,
                stamp: Arc::new(Mutex::new(stamp)),
            },
            text,
        ))
    }

    /// Saves local text to a caller-selected new path without touching the
    /// externally modified source.
    #[cfg(test)]
    pub fn save_conflict_copy(&self, text: &str, path: &Path) -> io::Result<Self> {
        Self::save_as(path, text, self.format)
    }

    /// Explicitly replaces a changed regular file after the user chooses that
    /// resolution. The source is still refused if it became a symlink or is
    /// read-only.
    #[cfg(test)]
    pub fn overwrite_external(&self, text: &str) -> io::Result<Self> {
        if !self.can_save_in_place() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "编辑器载入时调整了公式围栏，请另存副本",
                    "The editor adjusted a formula fence while loading; save a copy"
                ),
            ));
        }
        let metadata = fs::symlink_metadata(&self.path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(io::Error::other(tr!(
                "磁盘上的目标不是普通文件",
                "The destination on disk is not a regular file"
            )));
        }
        let permissions = fs::metadata(&self.path)?.permissions();
        if permissions.readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr!(
                    "原文件为只读，请另存副本",
                    "The original file is read-only; save a copy"
                ),
            ));
        }
        let bytes = self.format.encode(text);
        let written = write_file(
            &self.path,
            &bytes,
            WriteMode::OverwriteExisting { permissions },
            sync_directory,
        )?;
        Ok(Self {
            bytes_on_disk: Arc::new(bytes),
            stamp: Arc::new(Mutex::new(written.stamp)),
            ..self.clone()
        })
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_snapshot(path: &Path) -> io::Result<(Vec<u8>, DiskStamp)> {
    // Retry if the length or mtime changes during the read. This prevents
    // storing a mixed snapshot as if it were the stable disk version.
    for _ in 0..3 {
        let before_metadata = fs::symlink_metadata(path)?;
        if before_metadata.file_type().is_symlink() || !before_metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!(
                    "请选择一个文件（不支持链接文件或特殊文件）",
                    "Choose a file (links and special files are not supported)"
                ),
            ));
        }
        if before_metadata.len() > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!("单个文件最大支持 32 MiB", "Files are limited to 32 MiB"),
            ));
        }
        let before = DiskStamp::from_metadata(&before_metadata);
        let file = fs::File::open(path)?;
        // Recheck the opened descriptor against the path snapshot. On Unix this
        // includes the device and inode, closing the metadata/open symlink race.
        if DiskStamp::from_metadata(&file.metadata()?) != before {
            continue;
        }
        let mut bytes = Vec::with_capacity(before_metadata.len() as usize);
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "文件超过 32 MiB，无法打开",
                    "The file exceeds 32 MiB and cannot be opened"
                ),
            ));
        }
        let after_metadata = fs::symlink_metadata(path)?;
        if after_metadata.file_type().is_symlink() || !after_metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!(
                    "文件在读取期间被替换，请稍后重试",
                    "The file was replaced while being read; try again"
                ),
            ));
        }
        let after = DiskStamp::from_metadata(&after_metadata);
        if before == after && bytes.len() as u64 == after.len {
            return Ok((bytes, after));
        }
    }
    Err(io::Error::other(tr!(
        "文件正在被其他程序修改，请稍后重试",
        "The file is being modified by another application; try again"
    )))
}

fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    read_snapshot(path).map(|(bytes, _)| bytes)
}

fn check_replace_target(path: &Path, expected: &[u8]) -> io::Result<(fs::Permissions, DiskStamp)> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::other(tr!(
            "目标已在磁盘上发生变化，请另存为…",
            "The destination changed on disk; use Save As…"
        )));
    }
    let (current, stamp) = read_snapshot(path)?;
    if current != expected {
        return Err(io::Error::other(tr!(
            "文件已在磁盘上发生变化，请另存为…",
            "The file changed on disk; use Save As…"
        )));
    }
    // Read permissions after the content check so an external chmod is
    // reflected in the replacement rather than silently undone.
    Ok((fs::metadata(path)?.permissions(), stamp))
}

enum WriteMode<'a> {
    NoClobber,
    Replace {
        expected: &'a [u8],
        permissions: fs::Permissions,
    },
    #[cfg(test)]
    OverwriteExisting {
        permissions: fs::Permissions,
    },
}

struct WrittenFile {
    stamp: DiskStamp,
    durability_error: Option<io::Error>,
}

impl WrittenFile {
    fn into_outcome(self, document: Document) -> SaveOutcome {
        match self.durability_error {
            Some(error) => SaveOutcome::CommittedButUncertain(document, error),
            None => SaveOutcome::Durable(document),
        }
    }
}

fn write_file(
    path: &Path,
    bytes: &[u8],
    mode: WriteMode<'_>,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<WrittenFile> {
    let file_mode = match &mode {
        WriteMode::NoClobber => FileMode::Unix(0o644),
        WriteMode::Replace { permissions, .. } => FileMode::Permissions(permissions.clone()),
        #[cfg(test)]
        WriteMode::OverwriteExisting { permissions } => FileMode::Permissions(permissions.clone()),
    };
    let mut staged = StagedWrite::create(
        path,
        &AtomicWriteOptions {
            file_mode,
            ..AtomicWriteOptions::default()
        },
    )?;
    staged.write_all(bytes)?;
    staged.sync()?;
    if let WriteMode::Replace { expected, .. } = &mode {
        // A second exact comparison immediately before `persist` closes the
        // read/build formatting gap. Portable std has no conditional rename,
        // so an external writer can still race this final commit.
        let (permissions, _) = check_replace_target(path, expected)?;
        if permissions.readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr!(
                    "原文件为只读，请另存副本",
                    "The original file is read-only; save a copy"
                ),
            ));
        }
        staged.set_permissions(permissions)?;
    }
    // Capture the stamp while the temporary still owns the file. The rename
    // below installs this same inode at `path`; reading `path` afterwards would
    // accept an external replacement's metadata as proof of our bytes.
    let stamp = DiskStamp::from_metadata(&staged.metadata()?);
    match mode {
        WriteMode::NoClobber => {
            staged.commit_noclobber().map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        tr!(
                            "该文件名已存在，请换一个名称",
                            "That file name already exists; choose another name"
                        ),
                    )
                } else {
                    error
                }
            })?;
        }
        WriteMode::Replace { .. } => {
            staged.commit()?;
        }
        #[cfg(test)]
        WriteMode::OverwriteExisting { .. } => {
            staged.commit()?;
        }
    }
    // The rename is the commit point. A parent directory sync failure means the
    // new bytes are visible but may not survive a sudden power loss.
    let durability_error =
        match durability::finish_parent_sync(path, ParentSync::CommittedButUncertain, sync_parent)?
        {
            WriteOutcome::Durable => None,
            WriteOutcome::CommittedButUncertain(error) => Some(error),
        };
    Ok(WrittenFile {
        stamp,
        durability_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_only_supported_markdown_and_common_plain_text_extensions() {
        for path in ["note.md", "NOTE.MARKDOWN", "a.mdown", "b.mkd", "c.mkdn"] {
            assert_eq!(
                DocumentKind::from_path(Path::new(path)),
                Some(DocumentKind::Markdown),
                "{path}"
            );
            assert!(is_supported_document(Path::new(path)));
        }
        for path in ["note.txt", "说明.TEXT", "dir/record.Txt"] {
            assert_eq!(
                DocumentKind::from_path(Path::new(path)),
                Some(DocumentKind::PlainText),
                "{path}"
            );
            assert!(is_supported_document(Path::new(path)));
        }
        for path in ["README", "note.docx", "photo.png", ".txt"] {
            assert_eq!(DocumentKind::from_path(Path::new(path)), None, "{path}");
            assert!(!is_supported_document(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn plain_text_keeps_bom_crlf_and_literal_markdown_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.TEXT");
        let original = "\u{feff}# literal heading\r\n**not bold** [not a link](x)\r\n";
        fs::write(&path, original).unwrap();

        let (document, text) = Document::open(&path).unwrap();
        assert_eq!(
            DocumentKind::from_path(&document.path),
            Some(DocumentKind::PlainText)
        );
        assert_eq!(text, "# literal heading\n**not bold** [not a link](x)\n");
        document.save(&text).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let changed = text.replace("literal", "plain");
        document.save(&changed).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original.replace("literal", "plain")
        );
    }

    #[test]
    fn preserves_utf8_bom_crlf_and_untouched_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("中文.md");
        let original = "\u{feff}# 标题\r\n\r\n[参考]: /path  \r\n\r\n  未改\r\n";
        fs::write(&path, original).unwrap();
        let (doc, text) = Document::open(&path).unwrap();
        doc.save(&text).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        doc.save(&text.replace("标题", "修改")).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original.replace("标题", "修改")
        );
    }

    #[test]
    fn polling_refreshes_the_stamp_after_a_same_content_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("touched.md");
        fs::write(&path, "same\n").unwrap();
        let (document, _) = Document::open(&path).unwrap();
        let original = *document
            .stamp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // `touch`-style rewrite: bytes are identical, metadata moves.
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        let observed = DiskStamp::from_metadata(&fs::symlink_metadata(&path).unwrap());
        assert_ne!(observed, original, "the fixture must move the stamp");

        assert_eq!(
            document.poll_external_change().unwrap(),
            ExternalChange::Unchanged
        );
        assert_eq!(
            *document
                .stamp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            observed,
            "an unchanged poll must adopt the observed stamp"
        );
        assert_eq!(
            document.poll_external_change().unwrap(),
            ExternalChange::Unchanged,
            "the second poll should stay on the cheap metadata path"
        );

        fs::write(&path, "changed\n").unwrap();
        assert_eq!(
            document.poll_external_change().unwrap(),
            ExternalChange::Modified,
            "a real external modification must still be detected"
        );
    }

    #[test]
    fn external_change_and_save_as_do_not_overwrite_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.md");
        let copy = dir.path().join("copy.md");
        fs::write(&path, "原文").unwrap();
        let (doc, _) = Document::open(&path).unwrap();
        assert_eq!(doc.external_change().unwrap(), ExternalChange::Unchanged);
        fs::write(&path, "外部更改").unwrap();
        assert_eq!(doc.external_change().unwrap(), ExternalChange::Modified);
        assert_eq!(
            doc.poll_external_change().unwrap(),
            ExternalChange::Modified
        );
        assert!(doc.save("本地更改").is_err());
        assert!(doc.save("原文").is_err());
        Document::save_as(&copy, "本地更改", doc.format).unwrap();
        assert!(Document::save_as(&copy, "不能覆盖", doc.format).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "外部更改");
        assert_eq!(fs::read_to_string(&copy).unwrap(), "本地更改");
    }

    #[test]
    fn conflict_resolution_can_reload_copy_or_explicitly_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.md");
        let conflict = dir.path().join("original.local.md");
        fs::write(&path, "base").unwrap();
        let (doc, _) = Document::open(&path).unwrap();
        fs::write(&path, "external").unwrap();

        let copy = doc.save_conflict_copy("local", &conflict).unwrap();
        assert_eq!(copy.path, conflict.canonicalize().unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        assert_eq!(fs::read_to_string(&conflict).unwrap(), "local");

        let (reloaded, text) = doc.reload().unwrap();
        assert_eq!(text, "external");
        assert_eq!(
            reloaded.external_change().unwrap(),
            ExternalChange::Unchanged
        );

        let overwritten = doc.overwrite_external("chosen overwrite").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "chosen overwrite");
        assert_eq!(
            overwritten.external_change().unwrap(),
            ExternalChange::Unchanged
        );
    }

    #[test]
    fn missing_external_file_is_reported_and_not_recreated_by_normal_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.md");
        fs::write(&path, "base").unwrap();
        let (doc, _) = Document::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(doc.poll_external_change().unwrap(), ExternalChange::Missing);
        assert!(doc.save("new").is_err());
        assert!(!path.exists());
    }

    #[test]
    fn blocks_known_lossy_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("math.md");
        fs::write(&path, "$$ x $$").unwrap();
        let (mut doc, _) = Document::open(&path).unwrap();
        doc.can_replace = false;
        assert!(doc.save("$$\nx\n$$").is_err());
        assert!(doc.overwrite_external("$$\nx\n$$").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "$$ x $$");
    }

    #[test]
    fn mixed_line_endings_open_without_permitting_in_place_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.md");
        let bytes = b"\xef\xbb\xbfa\r\nb\n";
        fs::write(&path, bytes).unwrap();
        let (doc, text) = Document::open(&path).unwrap();
        assert_eq!(text, "a\nb\n");
        assert!(!doc.can_save_in_place());
        assert!(doc.save("changed").is_err());
        let copy = dir.path().join("copy.md");
        Document::save_as(&copy, "c\nd\n", doc.format).unwrap();
        assert_eq!(fs::read(copy).unwrap(), b"\xef\xbb\xbfc\nd\n");
        assert_eq!(fs::read(&path).unwrap(), bytes);

        fs::write(&path, "changed externally\n").unwrap();
        assert!(doc.reload().unwrap().0.can_save_in_place());
    }

    #[test]
    fn unsupported_unicode_encoding_identifies_its_bom() {
        for (bytes, name) in [
            (&b"\xff\xfeA\0"[..], "UTF-16"),
            (&b"\xfe\xff\0A"[..], "UTF-16"),
            (&b"\xff\xfe\0\0A\0\0\0"[..], "UTF-32"),
        ] {
            let error = Format::decode(bytes).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let detail = error.to_string();
            assert!(detail.contains(name) && detail.contains("UTF-8"));
        }
    }

    #[test]
    fn trial_refuses_dense_document_before_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dense.md");
        fs::write(&path, "a\n".repeat(TRIAL_LINES)).unwrap();
        assert!(Document::open_for_trial(&path).is_err());
        assert!(Document::open(&path).is_ok());
    }

    #[test]
    fn opens_normal_documents_above_ten_mib() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.md");
        let size = 10 * 1024 * 1024 + 1;
        fs::write(&path, vec![b'a'; size]).unwrap();
        let (doc, text) = Document::open(&path).unwrap();
        assert_eq!(text.len(), size);
        assert_eq!(doc.path, path.canonicalize().unwrap());
    }

    #[test]
    fn pasted_mixed_newlines_are_normalized_without_doubling_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.md");
        fs::write(&path, "one\r\ntwo\r\n").unwrap();
        let (doc, _text) = Document::open(&path).unwrap();
        assert!(doc.format.crlf);
        doc.save("one\r\npasted\rtwo\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one\r\npasted\r\ntwo\r\n");

        let path = dir.path().join("lf.md");
        fs::write(&path, "one\ntwo\n").unwrap();
        let (doc, _) = Document::open(&path).unwrap();
        doc.save("one\r\ntwo\rthree\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one\ntwo\nthree\n");
    }

    #[test]
    fn replacement_parent_sync_failure_keeps_committed_bytes_and_honest_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "base\n").unwrap();
        let (document, _) = Document::open(&path).unwrap();
        let canonical_dir = dir.path().canonicalize().unwrap();

        let outcome = document
            .save_with_parent_sync("saved\n", |parent| {
                assert_eq!(parent, canonical_dir);
                assert_eq!(fs::read(&path).unwrap(), b"saved\n");
                Err(io::Error::other("injected directory sync failure"))
            })
            .unwrap();
        let (saved, durability_error) = match outcome {
            SaveOutcome::Durable(_) => panic!("injected sync failure must be reported"),
            SaveOutcome::CommittedButUncertain(document, error) => (document, error),
        };

        assert_eq!(durability_error.kind(), io::ErrorKind::Other);
        assert_eq!(fs::read(&path).unwrap(), b"saved\n");
        assert!(saved.matches_disk_text("saved\n"));
        assert_eq!(saved.external_change().unwrap(), ExternalChange::Unchanged);
        assert_eq!(
            saved.poll_external_change().unwrap(),
            ExternalChange::Unchanged
        );
        let (reopened, text) = Document::open(&path).unwrap();
        assert_eq!(text, "saved\n");
        assert_eq!(
            reopened.external_change().unwrap(),
            ExternalChange::Unchanged
        );
    }

    #[test]
    fn new_file_parent_sync_failure_keeps_created_path_and_no_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("created.md");
        let canonical_dir = dir.path().canonicalize().unwrap();
        let format = Format::default();
        let outcome = Document::save_as_with_parent_sync(&path, "created\n", format, |parent| {
            assert_eq!(parent, canonical_dir);
            assert_eq!(fs::read(&path).unwrap(), b"created\n");
            Err(io::Error::other("injected directory sync failure"))
        })
        .unwrap();
        let (saved, durability_error) = match outcome {
            SaveOutcome::Durable(_) => panic!("injected sync failure must be reported"),
            SaveOutcome::CommittedButUncertain(document, error) => (document, error),
        };

        assert_eq!(durability_error.kind(), io::ErrorKind::Other);
        assert_eq!(saved.path, path.canonicalize().unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"created\n");
        assert!(saved.matches_disk_text("created\n"));
        assert_eq!(saved.external_change().unwrap(), ExternalChange::Unchanged);
        assert_eq!(
            Document::open(&path).unwrap().1,
            "created\n",
            "Save As must not report a post-commit file as never created"
        );

        let no_clobber =
            Document::save_as_with_parent_sync(&path, "must not replace\n", format, |_| {
                panic!("the existing-file check must stop before the commit")
            });
        let error = match no_clobber {
            Err(error) => error,
            Ok(_) => panic!("no-clobber must refuse an existing file"),
        };
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"created\n");
    }

    #[test]
    fn post_commit_external_replacement_is_not_accepted_as_our_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raced.md");
        fs::write(&path, "base\n").unwrap();
        let (document, _) = Document::open(&path).unwrap();

        let outcome = document
            .save_with_parent_sync("our expected bytes\n", |_| {
                fs::write(&path, "external replacement\n").unwrap();
                Err(io::Error::other("injected directory sync failure"))
            })
            .unwrap();
        let (saved, durability_error) = match outcome {
            SaveOutcome::Durable(_) => panic!("injected sync failure must be reported"),
            SaveOutcome::CommittedButUncertain(document, error) => (document, error),
        };

        assert_eq!(durability_error.kind(), io::ErrorKind::Other);
        assert!(
            saved.matches_disk_text("our expected bytes\n"),
            "the returned snapshot must stay the bytes this write installed"
        );
        assert_eq!(
            saved.external_change().unwrap(),
            ExternalChange::Modified,
            "an external replacement must not inherit our write's proof"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "external replacement\n");
    }

    #[cfg(unix)]
    #[test]
    fn preserves_unix_mode_and_does_not_follow_a_replaced_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mode.md");
        let outside = dir.path().join("outside.md");
        fs::write(&path, "base").unwrap();
        fs::write(&outside, "outside").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let (doc, _) = Document::open(&path).unwrap();
        doc.save("saved").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );

        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert_eq!(doc.external_change().unwrap(), ExternalChange::Modified);
        assert!(doc.save("must not follow").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }
}
