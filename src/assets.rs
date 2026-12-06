//! Local image import for Markdown documents.
//!
//! Imports are blocking filesystem operations, so callers should run them on a
//! background executor. Inputs are read-only. Identical images reuse an existing
//! file in the sibling `<document-stem>.assets` directory; new images are
//! published under unique names.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::durability::sync_directory;

const MAX_IMPORT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_UNIQUE_ATTEMPTS: usize = 256;
static NEXT_ASSET: AtomicU64 = AtomicU64::new(0);
static ASSET_IMPORT_LOCK: Mutex<()> = Mutex::new(());

/// Imports a local image beside `document_path` and returns a Markdown image
/// link relative to the document directory. The input file is never modified.
pub fn import_file(document_path: &Path, input_path: &Path) -> io::Result<String> {
    let document_dir = document_directory(document_path)?;
    let metadata = fs::symlink_metadata(input_path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(invalid(tr!(
            "只能导入图片文件（不支持文件夹或快捷方式）",
            "Only image files can be imported (folders and shortcuts are not supported)"
        )));
    }
    if metadata.len() > MAX_IMPORT_BYTES {
        return Err(invalid(tr!(
            "图片超过 128 MiB，请压缩或缩小后重试",
            "The image exceeds 128 MiB; compress or resize it and try again"
        )));
    }
    let extension = input_path
        .extension()
        .and_then(|extension| extension.to_str())
        .ok_or_else(|| {
            invalid(tr!(
                "无法识别图片格式，请使用 PNG、JPEG、WebP 或 GIF",
                "Unrecognized image format; use PNG, JPEG, WebP, or GIF"
            ))
        })?;
    let extension = normalize_image_extension(extension)?;
    let prefix = input_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(sanitize_component)
        .unwrap_or_else(|| "image".into());
    let file = fs::File::open(input_path)?;
    let opened = file.metadata()?;
    if !opened.is_file()
        || opened.len() != metadata.len()
        || opened.modified().ok() != metadata.modified().ok()
    {
        return Err(invalid(tr!(
            "图片在导入期间被替换，请重试",
            "The image was replaced during import; try again"
        )));
    }
    import_reader(
        &document_dir,
        document_path,
        file,
        opened.len(),
        &prefix,
        &extension,
    )
}

/// Returns the existing sibling asset directory for a document without
/// creating it. Symlinked or misplaced asset directories are rejected.
#[cfg(test)]
pub fn existing_assets_directory(document_path: &Path) -> io::Result<Option<PathBuf>> {
    let document_dir = document_directory(document_path)?;
    let directory = asset_directory_path(&document_dir, document_path);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(invalid(tr!(
                    "图片目录位置被其他文件占用",
                    "The image folder location is used by another file"
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let canonical = directory.canonicalize()?;
    if !canonical.starts_with(&document_dir) {
        return Err(invalid(tr!(
            "图片目录超出文档文件夹",
            "The image folder is outside the document folder"
        )));
    }
    Ok(Some(canonical))
}

/// Stores pasted bytes beside `document_path` and returns a Markdown image link.
/// `extension` may be `png` or `.png`.
pub fn import_bytes(document_path: &Path, bytes: &[u8], extension: &str) -> io::Result<String> {
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err(invalid(tr!(
            "图片超过 128 MiB",
            "The image exceeds 128 MiB"
        )));
    }
    let document_dir = document_directory(document_path)?;
    let extension = normalize_image_extension(extension)?;
    import_reader(
        &document_dir,
        document_path,
        io::Cursor::new(bytes),
        bytes.len() as u64,
        "image",
        &extension,
    )
}

fn document_directory(document_path: &Path) -> io::Result<PathBuf> {
    if document_path.file_name().is_none() {
        return Err(invalid(tr!(
            "无法确定文档位置，请先保存文档后再插入图片",
            "Could not determine the document location; save the document before inserting an image"
        )));
    }
    let directory = document_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    if !fs::metadata(&directory)?.is_dir() {
        return Err(invalid(tr!(
            "无法确定文档所在文件夹，请检查文档保存位置",
            "Could not determine the document folder; check where the document is saved"
        )));
    }
    Ok(directory)
}

fn import_reader(
    document_dir: &Path,
    document_path: &Path,
    mut reader: impl Read + Seek,
    size: u64,
    prefix: &str,
    extension: &str,
) -> io::Result<String> {
    let asset_dir = asset_directory(document_dir, document_path)?;
    // Checking and publishing together prevents concurrent drops or pastes from
    // each creating a new copy of the same file.
    let _import = ASSET_IMPORT_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(asset) = find_identical_asset(&asset_dir, &mut reader, size)? {
        return markdown_link(document_dir, &asset);
    }
    reader.seek(SeekFrom::Start(0))?;
    let asset = write_unique_asset(&asset_dir, &mut reader, prefix, extension)?;
    markdown_link(document_dir, &asset)
}

fn find_identical_asset(
    asset_dir: &Path,
    reader: &mut (impl Read + Seek),
    size: u64,
) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(asset_dir)?.flatten() {
        let path = entry.path();
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if path.file_name().and_then(|name| name.to_str()).is_none()
            || !is_supported_canonical_image_extension(&canonical_image_extension(extension))
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.len() != size {
            continue;
        }
        let Ok(asset) = fs::File::open(&path) else {
            continue;
        };
        reader.seek(SeekFrom::Start(0))?;
        if contents_match(&mut *reader, asset, size).unwrap_or(false)
            && let Ok(canonical) = path.canonicalize()
            && canonical.parent() == Some(asset_dir)
        {
            return Ok(Some(canonical));
        }
    }
    Ok(None)
}

fn contents_match(mut input: impl Read, mut asset: impl Read, size: u64) -> io::Result<bool> {
    let mut input_bytes = [0; 8192];
    let mut asset_bytes = [0; 8192];
    let mut remaining = size;
    while remaining > 0 {
        let len = remaining.min(input_bytes.len() as u64) as usize;
        input.read_exact(&mut input_bytes[..len])?;
        asset.read_exact(&mut asset_bytes[..len])?;
        if input_bytes[..len] != asset_bytes[..len] {
            return Ok(false);
        }
        remaining -= len as u64;
    }
    // A file may have grown between reading its metadata and comparing it.
    Ok(input.read(&mut input_bytes[..1])? == 0 && asset.read(&mut asset_bytes[..1])? == 0)
}

fn asset_directory(document_dir: &Path, document_path: &Path) -> io::Result<PathBuf> {
    let directory = asset_directory_path(document_dir, document_path);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(invalid(tr!(
                    "无法创建图片文件夹：同名位置已被其他文件占用",
                    "Could not create the image folder: the location is already used by another file"
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let created = match fs::create_dir(&directory) {
                Ok(()) => true,
                Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(create_error) => return Err(create_error),
            };
            if created {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
                }
            }
        }
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid(tr!(
            "图片目录位置被其他文件占用",
            "The image folder location is used by another file"
        )));
    }
    let canonical = directory.canonicalize()?;
    if !canonical.starts_with(document_dir) {
        return Err(invalid(tr!(
            "图片文件夹必须位于文档所在文件夹内，已取消导入",
            "The image folder must be inside the document folder; the import was cancelled"
        )));
    }
    Ok(canonical)
}

fn asset_directory_path(document_dir: &Path, document_path: &Path) -> PathBuf {
    document_dir.join(asset_directory_name(document_path))
}

pub(crate) fn asset_directory_name(document_path: &Path) -> String {
    let stem = document_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(sanitize_component)
        .unwrap_or_else(|| "document".into());
    format!("{stem}.assets")
}

fn write_unique_asset(
    asset_dir: &Path,
    reader: &mut impl Read,
    prefix: &str,
    extension: &str,
) -> io::Result<PathBuf> {
    let id = unique_id();
    let temporary = asset_dir.join(format!(".inkling-asset-{id}.tmp"));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        let copied = io::copy(&mut reader.take(MAX_IMPORT_BYTES + 1), &mut file)?;
        if copied > MAX_IMPORT_BYTES {
            return Err(invalid(tr!(
                "图片超过 128 MiB",
                "The image exceeds 128 MiB"
            )));
        }
        file.sync_all()?;
        drop(file);
        publish_unique(asset_dir, &temporary, prefix, extension)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn publish_unique(
    asset_dir: &Path,
    temporary: &Path,
    prefix: &str,
    extension: &str,
) -> io::Result<PathBuf> {
    let base = unique_id();
    for attempt in 0..MAX_UNIQUE_ATTEMPTS {
        let candidate = asset_dir.join(format!("{prefix}-{base}-{attempt}.{extension}"));
        match fs::hard_link(temporary, &candidate) {
            Ok(()) => {
                let _ = fs::remove_file(temporary);
                sync_directory(asset_dir)?;
                return candidate.canonicalize();
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Filesystems without hard links still get a no-clobber target;
                // there is a small crash window where the reserved copy can be
                // partially written.
                let mut output = match fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(output) => output,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                };
                let mut input = fs::File::open(temporary)?;
                if let Err(error) = io::copy(&mut input, &mut output) {
                    let _ = fs::remove_file(&candidate);
                    return Err(error);
                }
                if let Err(error) = output.sync_all() {
                    let _ = fs::remove_file(&candidate);
                    return Err(error);
                }
                drop(output);
                let _ = fs::remove_file(temporary);
                sync_directory(asset_dir)?;
                return candidate.canonicalize();
            }
        }
    }
    Err(io::Error::other(tr!(
        "无法保存图片，请稍后重试",
        "Could not save the image; try again"
    )))
}

fn markdown_link(document_dir: &Path, asset_path: &Path) -> io::Result<String> {
    let relative = asset_path.strip_prefix(document_dir).map_err(|_| {
        invalid(tr!(
            "图片必须保存在文档所在的文件夹中",
            "The image must be saved in the document folder"
        ))
    })?;
    if relative.components().count() != 2 {
        return Err(invalid(tr!(
            "图片保存路径无效，请检查文档位置后重试",
            "The image save path is invalid; check the document location and try again"
        )));
    }
    let encoded = encode_url_path(relative)?;
    Ok(format!("![]({encoded})"))
}

fn encode_url_path(path: &Path) -> io::Result<String> {
    use std::fmt::Write as _;

    let mut encoded = String::new();
    for (index, component) in path.components().enumerate() {
        let std::path::Component::Normal(component) = component else {
            return Err(invalid(tr!(
                "图片保存路径无效，请检查文档位置后重试",
                "The image save path is invalid; check the document location and try again"
            )));
        };
        let text = component.to_str().ok_or_else(|| {
            invalid(tr!(
                "图片路径包含无法识别的字符，请重命名文件后重试",
                "The image path contains unrecognized characters; rename the file and try again"
            ))
        })?;
        if index > 0 {
            encoded.push('/');
        }
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                encoded.push(byte as char);
            } else {
                write!(&mut encoded, "%{byte:02X}").expect("writing to a String cannot fail");
            }
        }
    }
    Ok(encoded)
}

/// Returns whether `extension` names an image format accepted by the importer.
///
/// This is a format-only predicate for file pickers and drop targets. It
/// normalizes ASCII case, surrounding whitespace, and leading dots in the same
/// way as `import_file` and `import_bytes`; it does not inspect file contents
/// or metadata.
pub(crate) fn supported_image_extension(extension: &str) -> bool {
    is_supported_canonical_image_extension(&canonical_image_extension(extension))
}

fn normalize_image_extension(extension: &str) -> io::Result<String> {
    let extension = canonical_image_extension(extension);
    if extension.is_empty() || extension.len() > 8 {
        return Err(invalid(tr!(
            "无法识别图片格式，请使用常见的图片格式",
            "Unrecognized image format; use a common image format"
        )));
    }
    if extension == "avif" {
        return Err(invalid(tr!(
            "AVIF 图片暂不支持导入，请转换为 PNG、JPEG、WebP 或 GIF 后重试",
            "AVIF images cannot be imported yet; convert to PNG, JPEG, WebP, or GIF and try again"
        )));
    }
    if !is_supported_canonical_image_extension(&extension) {
        return Err(invalid(tr!(
            "不支持该图片格式，请使用 PNG、JPEG、WebP 或 GIF",
            "That image format is not supported; use PNG, JPEG, WebP, or GIF"
        )));
    }
    Ok(extension)
}

fn canonical_image_extension(extension: &str) -> String {
    extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

fn is_supported_canonical_image_extension(extension: &str) -> bool {
    matches!(
        extension,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "ico"
    )
}

fn sanitize_component(value: &str) -> String {
    let mut output = String::new();
    let mut pending_dash = false;
    for character in value.chars().take(48) {
        if character.is_alphanumeric() || matches!(character, '-' | '_') {
            if pending_dash && !output.is_empty() {
                output.push('-');
            }
            pending_dash = false;
            output.push(character);
        } else {
            pending_dash = true;
        }
    }
    let output = output.trim_matches(['-', '_']).to_owned();
    if output.is_empty() {
        "image".into()
    } else {
        output
    }
}

fn unique_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_ASSET.fetch_add(1, Ordering::Relaxed);
    format!("{now:020x}-{:08x}-{sequence:08x}", std::process::id())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "inkling-assets-test-{}-{}",
                std::process::id(),
                unique_id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn bytes_are_unique_relative_and_never_modified() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "# note").unwrap();
        let first = import_bytes(&document, b"first-png", "png").unwrap();
        let second = import_bytes(&document, b"first-jpg", ".png").unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with("![](note.assets/"));
        assert!(first.ends_with(".png)"));
        let first_name = first
            .strip_prefix("![](")
            .unwrap()
            .strip_suffix(')')
            .unwrap();
        let first_path = dir.path().join(first_name);
        assert_eq!(fs::read(first_path).unwrap(), b"first-png");
        let second_name = second.strip_prefix("![](").unwrap().trim_end_matches(')');
        assert_eq!(
            fs::read(dir.path().join(second_name)).unwrap(),
            b"first-jpg"
        );
        assert_eq!(fs::read(&document).unwrap(), b"# note");
    }

    #[test]
    fn file_and_clipboard_imports_reuse_identical_existing_assets() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        let source = dir.path().join("renamed.png");
        let asset_dir = dir.path().join("note.assets");
        fs::create_dir(&asset_dir).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nsame image payload";
        fs::write(asset_dir.join("previous-import-0.png"), bytes).unwrap();
        fs::write(&source, bytes).unwrap();

        let expected = "![](note.assets/previous-import-0.png)";
        assert_eq!(import_file(&document, &source).unwrap(), expected);
        assert_eq!(import_file(&document, &source).unwrap(), expected);
        assert_eq!(import_bytes(&document, bytes, "PNG").unwrap(), expected);
        assert_eq!(fs::read_dir(&asset_dir).unwrap().count(), 1);

        let other_document = dir.path().join("other.md");
        let other = import_file(&other_document, &source).unwrap();
        assert!(other.starts_with("![](other.assets/"));
    }

    #[test]
    fn simultaneous_imports_publish_one_shared_asset() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        let barrier = std::sync::Barrier::new(2);
        let import = || {
            barrier.wait();
            import_bytes(&document, b"identical-png", "png").unwrap()
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(&import);
            let second = scope.spawn(&import);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(first, second);
        assert_eq!(
            fs::read_dir(dir.path().join("note.assets"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn file_import_copies_exact_bytes_and_leaves_input_untouched() {
        let dir = TempDir::new();
        let document = dir.path().join("nested/中文 note.md");
        fs::create_dir_all(document.parent().unwrap()).unwrap();
        fs::write(&document, "# note").unwrap();
        let source = dir.path().join("截图 (1).PNG");
        let bytes = b"\x89PNG\r\n\x1a\npayload";
        fs::write(&source, bytes).unwrap();

        let link = import_file(&document, &source).unwrap();
        assert!(link.starts_with("![]("));
        assert!(!link.contains(' '));
        let relative = link
            .strip_prefix("![](")
            .unwrap()
            .strip_suffix(')')
            .unwrap();
        let imported = document.parent().unwrap().join(percent_decode(relative));
        assert_eq!(fs::read(&imported).unwrap(), bytes);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert!(relative.contains("%E4%B8%AD%E6%96%87-note.assets/"));
    }

    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut output = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let high = (bytes[index + 1] as char).to_digit(16).unwrap();
                let low = (bytes[index + 2] as char).to_digit(16).unwrap();
                output.push((high * 16 + low) as u8);
                index += 3;
            } else {
                output.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn rejects_non_images_symlink_inputs_and_occupied_asset_directory() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "").unwrap();
        let source = dir.path().join("payload.exe");
        fs::write(&source, b"not an image").unwrap();
        assert!(import_file(&document, &source).is_err());
        assert!(import_bytes(&document, b"x", "html").is_err());
        assert!(import_bytes(&document, b"x", "").is_err());
        assert!(!dir.path().join("note.assets").exists());

        #[cfg(unix)]
        {
            let link = dir.path().join("linked.png");
            std::os::unix::fs::symlink(&source, &link).unwrap();
            assert!(import_file(&document, &link).is_err());
        }
    }

    #[test]
    fn avif_is_rejected_explicitly_without_creating_assets() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "").unwrap();

        for extension in [
            "png", "JPG", ".jpeg", "gif", "webp", "svg", "bmp", "tif", "TIFF", "ico",
        ] {
            assert!(supported_image_extension(extension), "{extension}");
        }
        for extension in ["avif", "AVIF", ".avif", "html", ""] {
            assert!(!supported_image_extension(extension), "{extension}");
        }

        let error = import_bytes(&document, b"avif payload", "AVIF").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("AVIF"));
        assert!(!dir.path().join("note.assets").exists());
    }

    #[test]
    fn url_encoding_makes_spaces_and_reserved_characters_safe() {
        assert_eq!(
            encode_url_path(Path::new("a b/(图)#.png")).unwrap(),
            "a%20b/%28%E5%9B%BE%29%23.png"
        );
    }

    #[test]
    fn existing_asset_directory_is_queryable_without_creating_or_following_links() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "").unwrap();
        assert_eq!(existing_assets_directory(&document).unwrap(), None);
        assert!(!dir.path().join("note.assets").exists());

        let assets = dir.path().join("note.assets");
        fs::create_dir(&assets).unwrap();
        assert_eq!(
            existing_assets_directory(&document).unwrap(),
            Some(assets.canonicalize().unwrap())
        );

        #[cfg(unix)]
        {
            let other = dir.path().join("other.md");
            fs::write(&other, "").unwrap();
            let outside = dir.path().join("outside-assets");
            fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, dir.path().join("other.assets")).unwrap();
            assert!(existing_assets_directory(&other).is_err());
            assert!(import_bytes(&other, b"png", "png").is_err());
        }
    }
}
