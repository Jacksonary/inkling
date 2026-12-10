//! Platform font candidate discovery.
//!
//! The candidates are ordered by preference. Callers skip entries whose file
//! does not exist, so listing a face a platform may not ship is harmless.

#[cfg(target_os = "macos")]
use std::fs;
use std::path::PathBuf;

/// Platform font candidates shared by primary discovery and glyph fallback.
///
/// macOS and Windows always prioritize CJK-capable faces. Linux uses
/// `prefer_cjk` to choose between a Latin-first list for English documents and
/// a CJK-first list backed by fontconfig's Simplified Chinese match.
pub(crate) fn candidate_dirs(prefer_cjk: bool) -> Vec<(PathBuf, u32)> {
    #[cfg(target_os = "macos")]
    {
        let _ = prefer_cjk;
        macos_cjk_candidates()
    }
    #[cfg(windows)]
    {
        let _ = prefer_cjk;
        windows_cjk_candidates()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux_candidates(prefer_cjk)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = prefer_cjk;
        Vec::new()
    }
}

/// macOS CJK faces that exist on this machine, in preference order.
///
/// Apple moved PingFang into the on-demand `AssetsV2` font store, so a fixed
/// `/System/Library/Fonts/PingFang.ttc` candidate silently never loads. Resolve
/// it dynamically and drop any canonical path that is not installed, keeping
/// the candidate list honest for both discovery and tests.
#[cfg(target_os = "macos")]
pub(crate) fn macos_cjk_candidates() -> Vec<(PathBuf, u32)> {
    let mut candidates: Vec<(PathBuf, u32)> = [
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|path| path.is_file())
    .map(|path| (path, 0))
    .collect();
    if let Some(pingfang) = macos_asset_font("PingFang.ttc") {
        candidates.push((pingfang, 0));
    }
    candidates
}

/// Resolve a font shipped in the on-demand macOS `AssetsV2` font store.
#[cfg(target_os = "macos")]
pub(crate) fn macos_asset_font(file_name: &str) -> Option<PathBuf> {
    let mut matches = Vec::new();
    let entries = fs::read_dir("/System/Library/AssetsV2").ok()?;
    for entry in entries.flatten() {
        let directory = entry.path();
        let is_font_asset = directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("com_apple_MobileAsset_Font"));
        if !is_font_asset {
            continue;
        }
        let Ok(assets) = fs::read_dir(&directory) else {
            continue;
        };
        for asset in assets.flatten() {
            let path = asset.path().join("AssetData").join(file_name);
            if path.is_file() {
                matches.push(path);
            }
        }
    }
    matches.sort();
    matches.into_iter().next()
}

#[cfg(windows)]
fn windows_cjk_candidates() -> Vec<(PathBuf, u32)> {
    let Some(directory) = std::env::var_os("WINDIR") else {
        return Vec::new();
    };
    [
        // Simplified Chinese, then Japanese and Korean system faces.
        "msyh.ttc",
        "msyh.ttf",
        "simsun.ttc",
        "arial.ttf",
        "malgun.ttf",
        "YuGothM.ttc",
        "meiryo.ttc",
    ]
    .map(|file| (PathBuf::from(&directory).join("Fonts").join(file), 0))
    .into_iter()
    .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn linux_candidates(prefer_cjk: bool) -> Vec<(PathBuf, u32)> {
    let noto = [
        PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
        PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf"),
    ]
    .map(|path| (path, 0));
    let latin = [
        PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf"),
    ]
    .map(|path| (path, 0));
    let chinese = if prefer_cjk {
        fontconfig_candidates(std::process::Command::new("fc-match"), true)
    } else {
        Vec::new()
    };
    let generic = if prefer_cjk {
        Vec::new()
    } else {
        fontconfig_candidates(std::process::Command::new("fc-match"), false)
    };
    linux_font_candidates(prefer_cjk, chinese, generic, noto, latin)
}

/// Order Linux candidates for primary discovery.
///
/// `prefer_cjk` is decided from the document's own letters. When it is false,
/// fixed Latin faces come first so an English-only document does not embed a
/// CJK face just because the desktop's generic `sans-serif` resolves to
/// `Noto Sans CJK` (common on zh-CN/ja-JP desktops). The fontconfig result
/// stays as a safety net behind them. When true, fontconfig's Simplified
/// Chinese match and the fixed Noto CJK locations lead.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn linux_font_candidates(
    prefer_cjk: bool,
    chinese: Vec<(PathBuf, u32)>,
    generic: Vec<(PathBuf, u32)>,
    noto: [(PathBuf, u32); 2],
    latin: [(PathBuf, u32); 2],
) -> Vec<(PathBuf, u32)> {
    let mut candidates = Vec::new();
    if prefer_cjk {
        candidates.extend(chinese);
        candidates.extend(noto);
        candidates.extend(latin);
    } else {
        candidates.extend(latin);
        candidates.extend(generic);
        candidates.extend(noto);
    }
    candidates
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
pub(crate) fn fontconfig_candidates(
    query: std::process::Command,
    cjk: bool,
) -> Vec<(PathBuf, u32)> {
    let family = if cjk {
        "sans-serif:lang=zh-cn:style=Regular"
    } else {
        "sans-serif:style=Regular"
    };
    fontconfig_match(query, family)
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
pub(crate) fn fontconfig_match(
    mut query: std::process::Command,
    family: &str,
) -> Vec<(PathBuf, u32)> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(output) = query
        .args(["--sort", "--format=%{index}\t%{file}\n", family])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|&b| b == b'\n')
        .take(24)
        .filter_map(|line| {
            let separator = line.iter().position(|&b| b == b'\t')?;
            let (index, path) = (&line[..separator], &line[separator + 1..]);
            let index = std::str::from_utf8(index).ok()?.parse::<u32>().ok()?;
            Some((PathBuf::from(std::ffi::OsStr::from_bytes(path)), index))
        })
        .collect()
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn cjk_candidates_keep_every_fontconfig_match_in_order() {
        let chinese: Vec<_> = (0..6u32)
            .map(|index| (PathBuf::from(format!("/fonts/cjk-{index}.ttf")), index))
            .collect();
        let noto = [
            (PathBuf::from("/fonts/noto-a.ttc"), 0),
            (PathBuf::from("/fonts/noto-b.otf"), 0),
        ];
        let latin = [
            (PathBuf::from("/fonts/latin-a.ttf"), 0),
            (PathBuf::from("/fonts/latin-b.ttf"), 0),
        ];

        let fixed_count = noto.len() + latin.len();
        let candidates = linux_font_candidates(true, chinese.clone(), Vec::new(), noto, latin);

        assert_eq!(&candidates[..chinese.len()], chinese.as_slice());
        assert_eq!(candidates.len(), chinese.len() + fixed_count);
    }
}
