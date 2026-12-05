use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

/// A local OpenType/TrueType face parsed just deeply enough for PDF embedding.
pub(super) struct FontFace {
    pub(super) base_name: String,
    bytes: Vec<u8>,
    face_index: u32,
    cmap: Cmap,
    widths: Vec<u16>,
    pub(super) units_per_em: u16,
    pub(super) ascent: i16,
    pub(super) descent: i16,
    pub(super) bbox: [i16; 4],
    pub(super) cap_height: i16,
    pub(super) is_cff: bool,
}

impl FontFace {
    #[cfg(test)]
    pub(super) fn discover() -> io::Result<Self> {
        Self::discover_for(&BTreeSet::new())
    }

    pub(super) fn discover_for(used: &BTreeSet<char>) -> io::Result<Self> {
        let required: Vec<_> = used.iter().copied().filter(|&c| is_cjk_letter(c)).collect();
        if let Some(path) = std::env::var_os("INKLING_PDF_FONT").map(PathBuf::from) {
            let face = Self::from_path(&path, 0)?;
            return match first_missing_glyph(&face, &required) {
                Some(c) => Err(missing_glyph_error(c)),
                None => Ok(face),
            };
        }
        let mut candidates = Vec::new();
        #[cfg(target_os = "macos")]
        {
            candidates.extend(
                [
                    PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"),
                    PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"),
                    PathBuf::from("/System/Library/Fonts/STHeiti Medium.ttc"),
                ]
                .map(|path| (path, 0)),
            );
        }
        #[cfg(target_os = "windows")]
        {
            candidates.extend(
                [
                    PathBuf::from(r"C:\Windows\Fonts\msyh.ttc"),
                    PathBuf::from(r"C:\Windows\Fonts\msyh.ttf"),
                    PathBuf::from(r"C:\Windows\Fonts\arial.ttf"),
                ]
                .map(|path| (path, 0)),
            );
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            candidates.extend(fontconfig_candidates(
                std::process::Command::new("fc-match"),
                !required.is_empty(),
            ));
            candidates.extend(
                [
                    PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
                    PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf"),
                    PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
                    PathBuf::from(
                        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
                    ),
                ]
                .map(|path| (path, 0)),
            );
        }
        Self::choose(candidates, &required)
    }

    fn choose(
        candidates: impl IntoIterator<Item = (PathBuf, u32)>,
        required: &[char],
    ) -> io::Result<Self> {
        let mut last_error = None;
        let mut missing = None;
        let mut tried = BTreeSet::new();
        for (path, index) in candidates {
            if !path.is_file() || !tried.insert((path.clone(), index)) {
                continue;
            }
            match Self::from_path(&path, index) {
                Ok(face) => match first_missing_glyph(&face, required) {
                    Some(c) => {
                        missing.get_or_insert(c);
                    }
                    None => return Ok(face),
                },
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(c) = missing {
            return Err(missing_glyph_error(c));
        }
        Err(last_error.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                tr!("未找到可用的 PDF 字体；请将环境变量 INKLING_PDF_FONT 指向本地 TTF/TTC/OTF 字体文件", "No usable PDF font found; point INKLING_PDF_FONT at a local TTF/TTC/OTF file"),
            )
        }))
    }

    fn from_path(path: &Path, face_index: u32) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        let face_offset = collection_face(&bytes, face_index)?;
        let tables = table_directory(&bytes, face_offset)?;
        let cmap_data = table(&bytes, &tables, *b"cmap")?;
        let cmap = Cmap::parse(cmap_data)?;
        let head = table(&bytes, &tables, *b"head")?;
        let units_per_em = be_u16(head, 18)?;
        if !(16..=16_384).contains(&units_per_em) {
            return Err(invalid("invalid font units per em"));
        }
        let bbox = [
            be_i16(head, 36)?,
            be_i16(head, 38)?,
            be_i16(head, 40)?,
            be_i16(head, 42)?,
        ];
        let hhea = table(&bytes, &tables, *b"hhea")?;
        let ascent = be_i16(hhea, 4)?;
        let descent = be_i16(hhea, 6)?;
        let num_metrics = be_u16(hhea, 34)? as usize;
        if num_metrics == 0 {
            return Err(invalid("font has no horizontal metrics"));
        }
        let hmtx = table(&bytes, &tables, *b"hmtx")?;
        let maxp = table(&bytes, &tables, *b"maxp")?;
        let glyph_count = be_u16(maxp, 4)? as usize;
        let mut widths = vec![0; glyph_count.max(num_metrics)];
        for (index, width) in widths.iter_mut().take(num_metrics).enumerate() {
            *width = be_u16(hmtx, index * 4)?;
        }
        if glyph_count > num_metrics {
            let last = widths[num_metrics - 1];
            for width in widths.iter_mut().take(glyph_count).skip(num_metrics) {
                *width = last;
            }
        }
        let cap_height = tables
            .get(b"OS/2")
            .and_then(|(offset, len)| {
                if *len >= 90 {
                    be_i16(&bytes, offset + 88).ok()
                } else {
                    None
                }
            })
            .filter(|value| *value > 0)
            .unwrap_or(ascent);
        if tables.contains_key(b"CFF2") {
            return Err(invalid("CFF2 fonts are not supported for PDF export"));
        }
        let is_cff = tables.contains_key(b"CFF ");
        let stem = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("Inkling");
        let base_name: String = stem
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(48)
            .collect();
        Ok(Self {
            base_name,
            bytes,
            face_index,
            cmap,
            widths,
            units_per_em,
            ascent,
            descent,
            bbox,
            cap_height,
            is_cff,
        })
    }

    pub(super) fn gid(&self, c: char) -> Option<u16> {
        self.cmap.gid(c)
    }

    pub(super) fn monospaced() -> Option<Self> {
        let mut paths = Vec::new();
        #[cfg(target_os = "macos")]
        paths.extend(
            [
                ("/System/Library/Fonts/Menlo.ttc", 0),
                ("/System/Library/Fonts/Monaco.ttf", 0),
            ]
            .map(|(path, index)| (PathBuf::from(path), index)),
        );
        #[cfg(target_os = "windows")]
        if let Some(directory) = std::env::var_os("WINDIR") {
            paths.extend(
                ["consola.ttf", "cour.ttf"]
                    .map(|file| (PathBuf::from(&directory).join("Fonts").join(file), 0)),
            );
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        paths.extend(fontconfig_match(
            std::process::Command::new("fc-match"),
            "monospace:style=Regular",
        ));
        paths.into_iter().find_map(|(path, index)| {
            let face = Self::from_path(&path, index).ok()?;
            let width = face.widths.get(face.gid('M')? as usize)?;
            ((' '..='~').all(|c| {
                face.gid(c)
                    .and_then(|glyph| face.widths.get(glyph as usize))
                    == Some(width)
            }))
            .then_some(face)
        })
    }

    pub(super) fn fallback_faces(missing: &BTreeSet<char>) -> Vec<(Self, PreparedFont)> {
        if missing.is_empty() {
            return Vec::new();
        }
        let mut paths = Vec::new();
        #[cfg(target_os = "macos")]
        paths.extend(
            [
                "/System/Library/Fonts/Apple Symbols.ttf",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                "/System/Library/Fonts/Symbol.ttf",
            ]
            .map(|path| (PathBuf::from(path), 0)),
        );
        #[cfg(target_os = "windows")]
        if let Some(directory) = std::env::var_os("WINDIR") {
            paths.extend(
                ["seguisym.ttf", "seguiemj.ttf", "simsun.ttc"]
                    .map(|file| (PathBuf::from(&directory).join("Fonts").join(file), 0)),
            );
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        paths.extend(fontconfig_match(
            std::process::Command::new("fc-match"),
            "sans-serif:style=Regular",
        ));
        let mut remaining = missing.clone();
        let mut prepared = Vec::new();
        let mut seen = BTreeSet::new();
        for (path, index) in paths {
            if !seen.insert((path.clone(), index)) {
                continue;
            }
            let Ok(face) = Self::from_path(&path, index) else {
                continue;
            };
            let covered = remaining
                .iter()
                .copied()
                .filter(|&c| face.gid(c).is_some())
                .collect::<BTreeSet<_>>();
            if covered.is_empty() {
                continue;
            }
            if let Ok(subset) = face.prepare(&covered) {
                remaining.retain(|c| !covered.contains(c));
                prepared.push((face, subset));
                if remaining.is_empty() || prepared.len() >= 8 {
                    break;
                }
            }
        }
        prepared
    }

    pub(super) fn prepare(&self, used: &BTreeSet<char>) -> io::Result<PreparedFont> {
        let mut remapper = subsetter::GlyphRemapper::new();
        let mut char_to_gid = BTreeMap::new();
        for &c in used {
            if let Some(gid) = self.gid(c) {
                let new_gid = remapper.remap(gid);
                char_to_gid.insert(c, new_gid);
            }
        }
        let subset =
            subsetter::subset(&self.bytes, self.face_index, &remapper).map_err(|error| {
                eprintln!(
                    "font subsetting failed for {} face {}: {error:?}",
                    self.base_name, self.face_index
                );
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    tr!(
                        "字体子集化失败，无法生成 PDF。请换用其他字体或重新安装当前字体后重试。",
                        "Font subsetting failed, so the PDF could not be generated. Try a different font or reinstall the current font, then try again."
                    ),
                )
            })?;
        let mut widths = Vec::with_capacity(char_to_gid.len() + 1);
        widths.resize(char_to_gid.len() + 1, 0.0);
        for (&c, &cid) in &char_to_gid {
            if let Some(gid) = self.gid(c) {
                let raw = self
                    .widths
                    .get(gid as usize)
                    .copied()
                    .unwrap_or(self.units_per_em / 2);
                widths[cid as usize] = raw as f32 * 1000.0 / self.units_per_em as f32;
            }
        }
        Ok(PreparedFont {
            bytes: subset,
            char_to_gid,
            widths,
            is_cff: self.is_cff,
        })
    }
}

fn is_cjk_letter(c: char) -> bool {
    matches!(
        c as u32,
        0x3041..=0x30ff | 0x3105..=0x312f | 0x31a0..=0x31bf
            | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xac00..=0xd7a3
            | 0xf900..=0xfaff | 0x20000..=0x2fa1f | 0x30000..=0x323af
    )
}

fn first_missing_glyph(face: &FontFace, required: &[char]) -> Option<char> {
    required.iter().copied().find(|&c| face.gid(c).is_none())
}

fn missing_glyph_error(c: char) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        trf!(
            "本机 PDF 字体无法显示「{character}」。请安装含该字符的字体（例如 Noto Sans CJK），或用 INKLING_PDF_FONT 指定字体文件。",
            "The available PDF fonts cannot display ‘{character}’. Install a font with this character (such as Noto Sans CJK), or set INKLING_PDF_FONT to a suitable font file.",
            character = c
        ),
    )
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
fn fontconfig_candidates(query: std::process::Command, cjk: bool) -> Vec<(PathBuf, u32)> {
    let family = if cjk {
        "sans-serif:lang=zh-cn:style=Regular"
    } else {
        "sans-serif:style=Regular"
    };
    fontconfig_match(query, family)
}

/// The color glyph requires an installed PNG glyph strike. Load only one
/// matching face and let the export's image budget govern decoded pixels.
pub(super) fn bitmap_font() -> Option<(Vec<u8>, u32)> {
    let mut paths = Vec::new();
    #[cfg(target_os = "macos")]
    paths.push((
        PathBuf::from("/System/Library/Fonts/Apple Color Emoji.ttc"),
        0,
    ));
    #[cfg(all(unix, not(target_os = "macos")))]
    paths.extend(fontconfig_match(
        std::process::Command::new("fc-match"),
        "emoji",
    ));
    paths.into_iter().find_map(|(path, index): (PathBuf, u32)| {
        if fs::metadata(&path).ok()?.len() > 256 * 1024 * 1024 {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        let face = ttf_parser::Face::parse(&bytes, index).ok()?;
        (face.tables().sbix.is_some() || face.tables().cbdt.is_some()).then_some((bytes, index))
    })
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
fn fontconfig_match(mut query: std::process::Command, family: &str) -> Vec<(PathBuf, u32)> {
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

pub(super) struct PreparedFont {
    pub(super) bytes: Vec<u8>,
    pub(super) char_to_gid: BTreeMap<char, u16>,
    pub(super) widths: Vec<f32>,
    pub(super) is_cff: bool,
}

impl PreparedFont {
    pub(super) fn encode(&self, text: &str) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(text.chars().count() * 2);
        for c in text.chars() {
            let cid = self.char_to_gid.get(&c).copied().unwrap_or(0);
            encoded.extend_from_slice(&cid.to_be_bytes());
        }
        encoded
    }
}

enum Cmap {
    Format4(Vec<u8>),
    Format12(Vec<u8>),
}

impl Cmap {
    fn parse(data: &[u8]) -> io::Result<Self> {
        let count = be_u16(data, 2)? as usize;
        let mut candidates = Vec::new();
        for index in 0..count {
            let record = 4 + index * 8;
            let platform = be_u16(data, record)?;
            let encoding = be_u16(data, record + 2)?;
            let offset = be_u32(data, record + 4)? as usize;
            let format = be_u16(data, offset)?;
            let score = match (platform, encoding, format) {
                (3, 10, 12) => 100,
                (0, _, 12) => 90,
                (3, 1, 4) => 50,
                (0, _, 4) => 40,
                _ => 0,
            };
            if score > 0 {
                candidates.push((score, offset));
            }
        }
        candidates.sort_by_key(|(score, _)| *score);
        let (_, offset) = candidates
            .pop()
            .ok_or_else(|| invalid("font has no Unicode cmap"))?;
        let format = be_u16(data, offset)?;
        match format {
            4 => {
                let length = be_u16(data, offset + 2)? as usize;
                let end = offset
                    .checked_add(length)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| invalid("truncated cmap format 4"))?;
                Ok(Self::Format4(data[offset..end].to_vec()))
            }
            12 => {
                let length = be_u32(data, offset + 4)? as usize;
                let end = offset
                    .checked_add(length)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| invalid("truncated cmap format 12"))?;
                Ok(Self::Format12(data[offset..end].to_vec()))
            }
            _ => Err(invalid("unsupported Unicode cmap format")),
        }
    }

    fn gid(&self, c: char) -> Option<u16> {
        let code = c as u32;
        match self {
            Self::Format4(data) => {
                if code > 0xFFFF {
                    return None;
                }
                let code = code as u16;
                let seg_count = be_u16(data, 6).ok()? as usize / 2;
                let ends = 14;
                let starts = ends + seg_count * 2 + 2;
                let deltas = starts + seg_count * 2;
                let ranges = deltas + seg_count * 2;
                for index in 0..seg_count {
                    let end = be_u16(data, ends + index * 2).ok()?;
                    if code > end {
                        continue;
                    }
                    let start = be_u16(data, starts + index * 2).ok()?;
                    if code < start {
                        return None;
                    }
                    let delta = be_u16(data, deltas + index * 2).ok()?;
                    let range_offset = be_u16(data, ranges + index * 2).ok()?;
                    let gid = if range_offset == 0 {
                        code.wrapping_add(delta)
                    } else {
                        let word = ranges + index * 2;
                        let address = word + range_offset as usize + ((code - start) as usize * 2);
                        let glyph = be_u16(data, address).ok()?;
                        if glyph == 0 {
                            0
                        } else {
                            glyph.wrapping_add(delta)
                        }
                    };
                    return (gid != 0).then_some(gid);
                }
                None
            }
            Self::Format12(data) => {
                let groups = be_u32(data, 12).ok()? as usize;
                let mut low = 0usize;
                let mut high = groups;
                while low < high {
                    let middle = (low + high) / 2;
                    let base = 16 + middle * 12;
                    let start = be_u32(data, base).ok()?;
                    let end = be_u32(data, base + 4).ok()?;
                    if code < start {
                        high = middle;
                    } else if code > end {
                        low = middle + 1;
                    } else {
                        let glyph = be_u32(data, base + 8).ok()? + code - start;
                        return u16::try_from(glyph).ok().filter(|gid| *gid != 0);
                    }
                }
                None
            }
        }
    }
}

fn collection_face(bytes: &[u8], index: u32) -> io::Result<usize> {
    if bytes.len() < 12 {
        return Err(invalid("truncated font"));
    }
    if &bytes[..4] == b"ttcf" {
        let count = be_u32(bytes, 8)? as usize;
        if index as usize >= count || index as usize >= (bytes.len() - 12) / 4 {
            return Err(invalid("font index outside the collection"));
        }
        Ok(be_u32(bytes, 12 + index as usize * 4)? as usize)
    } else if index == 0 && matches!(&bytes[..4], b"\0\x01\0\0" | b"OTTO" | b"true") {
        Ok(0)
    } else {
        Err(invalid("unsupported font container"))
    }
}

fn table_directory(bytes: &[u8], face: usize) -> io::Result<BTreeMap<[u8; 4], (usize, usize)>> {
    let count = be_u16(bytes, face + 4)? as usize;
    if count == 0 || count > 128 {
        return Err(invalid("invalid font table count"));
    }
    let mut tables = BTreeMap::new();
    for index in 0..count {
        let record = face + 12 + index * 16;
        let tag: [u8; 4] = bytes
            .get(record..record + 4)
            .ok_or_else(|| invalid("truncated font table directory"))?
            .try_into()
            .unwrap();
        let offset = be_u32(bytes, record + 8)? as usize;
        let length = be_u32(bytes, record + 12)? as usize;
        if offset
            .checked_add(length)
            .is_none_or(|end| end > bytes.len())
        {
            return Err(invalid("font table outside file"));
        }
        tables.insert(tag, (offset, length));
    }
    Ok(tables)
}

fn table<'a>(
    bytes: &'a [u8],
    tables: &BTreeMap<[u8; 4], (usize, usize)>,
    tag: [u8; 4],
) -> io::Result<&'a [u8]> {
    let (offset, length) = *tables
        .get(&tag)
        .ok_or_else(|| invalid("font table missing"))?;
    Ok(&bytes[offset..offset + length])
}

fn be_u16(bytes: &[u8], offset: usize) -> io::Result<u16> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| invalid("truncated font data"))?;
    Ok(u16::from_be_bytes([value[0], value[1]]))
}

fn be_i16(bytes: &[u8], offset: usize) -> io::Result<i16> {
    Ok(be_u16(bytes, offset)? as i16)
}

fn be_u32(bytes: &[u8], offset: usize) -> io::Result<u32> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| invalid("truncated font data"))?;
    Ok(u32::from_be_bytes([value[0], value[1], value[2], value[3]]))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_and_measures_local_font() {
        let used = "Hello 世界".chars().collect();
        let face = match FontFace::discover_for(&used) {
            Ok(face) => face,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => panic!("font discovery failed: {error}"),
        };
        assert!(face.gid('A').is_some());
        let prepared = face.prepare(&used).expect("subset font");
        assert!(!prepared.bytes.is_empty());
        assert!(prepared.char_to_gid.contains_key(&'世'));
    }

    #[test]
    fn latin_face_does_not_silently_substitute_han_glyphs() {
        #[cfg(target_os = "macos")]
        let font = "/System/Library/Fonts/Supplemental/Verdana.ttf";
        #[cfg(windows)]
        let font = r"C:\Windows\Fonts\arial.ttf";
        #[cfg(all(unix, not(target_os = "macos")))]
        let font = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
        let path = PathBuf::from(font);
        if !path.is_file() {
            return;
        }
        assert!(
            FontFace::choose([(path.clone(), 0)], &[])
                .unwrap()
                .gid('A')
                .is_some()
        );
        let error = FontFace::choose([(path, 0)], &['界'])
            .err()
            .expect("merely having a Latin face must not allow export");
        assert!(error.to_string().contains('界'));
        assert!(error.to_string().contains("INKLING_PDF_FONT"));
    }

    #[cfg(unix)]
    #[test]
    fn fontconfig_finds_a_font_in_a_configured_nonstandard_directory() {
        use std::process::Command;

        if !Command::new("fc-match")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        #[cfg(target_os = "macos")]
        let installed = Path::new("/System/Library/Fonts/Supplemental/Arial Unicode.ttf");
        #[cfg(not(target_os = "macos"))]
        let installed = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc");
        if !installed.is_file() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let fonts = directory.path().join("custom directory");
        let cache = directory.path().join("cache");
        fs::create_dir(&fonts).unwrap();
        let font = fonts.join(installed.file_name().unwrap());
        std::os::unix::fs::symlink(installed, &font).unwrap();
        let config = directory.path().join("fonts.conf");
        fs::write(
            &config,
            format!(
                "<?xml version=\"1.0\"?><fontconfig><dir>{}</dir><cachedir>{}</cachedir></fontconfig>",
                fonts.display(),
                cache.display()
            ),
        )
        .unwrap();
        let mut query = Command::new("fc-match");
        query.env("FONTCONFIG_FILE", config);
        let candidates = fontconfig_candidates(query, true);
        assert!(candidates.iter().any(|(path, _)| path == &font));
        let face = FontFace::choose(candidates, &['界']).unwrap();
        assert!(face.gid('界').is_some());
    }
}
