use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Maximum number of contributing fallback faces returned.
///
/// Faces that cover none of the missing glyphs do not count against this
/// budget, so the primary face (or an unrelated Latin face) cannot crowd out a
/// symbol font that would actually help.
const MAX_FALLBACK_FACES: usize = 8;

/// A local OpenType/TrueType face parsed just deeply enough for PDF embedding.
pub(super) struct FontFace {
    pub(super) base_name: String,
    /// Full source font data, present only until [`FontFace::prepare`] succeeds.
    ///
    /// Subsetting is the only operation that needs the original bytes; after it
    /// the subset in [`PreparedFont`] is authoritative. Dropping the original
    /// here avoids keeping several large fallback faces resident while an
    /// export embeds their subsets. `Mutex` keeps `FontFace` shareable while
    /// allowing the take-once semantics from `&self` call sites.
    bytes: Mutex<Option<Vec<u8>>>,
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
            // An explicitly requested face stays primary even when it cannot
            // draw every CJK glyph; pdf.rs fills the gaps with fallback faces.
            // Only a face that cannot be loaded at all is an error here.
            return Self::from_path(&path, 0);
        }
        Self::choose_best(base_font_candidates(!required.is_empty()), &required)
    }

    /// Pick the candidate that covers the most of `required`.
    ///
    /// A face covering every required glyph wins outright. Otherwise the face
    /// missing the fewest is returned so that `fallback_faces` can supply the
    /// remainder; ties keep the candidate that appeared first.
    fn choose_best(
        candidates: impl IntoIterator<Item = (PathBuf, u32)>,
        required: &[char],
    ) -> io::Result<Self> {
        let mut last_error = None;
        let mut best: Option<(usize, Self)> = None;
        let mut tried = BTreeSet::new();
        for (path, index) in candidates {
            if !path.is_file() || !tried.insert((path.clone(), index)) {
                continue;
            }
            match Self::from_path(&path, index) {
                Ok(face) => {
                    let missing = required.iter().filter(|&&c| face.gid(c).is_none()).count();
                    if missing == 0 {
                        return Ok(face);
                    }
                    if best
                        .as_ref()
                        .is_none_or(|(best_missing, _)| missing < *best_missing)
                    {
                        best = Some((missing, face));
                    }
                }
                Err(error) => last_error = Some(error),
            }
        }
        if let Some((_, face)) = best {
            return Ok(face);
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
            bytes: Mutex::new(Some(bytes)),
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
        // Render-level tests inject a controlled candidate list; the system
        // monospace face would reintroduce glyphs the test means to exclude.
        if test_font_candidates_override().is_some() {
            return None;
        }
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
        paths.extend(crate::platform::font::fontconfig_match(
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

    /// Find the smallest set of extra faces that covers `missing`.
    ///
    /// The scan is CJK-first even when `missing` holds only non-CJK glyphs
    /// (symbols, emoji fallbacks, rare Latin). Correctness requires it: a CJK
    /// face such as Arial Unicode or Microsoft YaHei also covers many symbol
    /// and Cyrillic/Greek ranges that a Latin primary may lack, so skipping the
    /// CJK candidates would drop valid coverage. The cost is that a document
    /// missing only a non-CJK glyph may parse each installed CJK face before a
    /// symbol face contributes. Only faces that cover part of `missing` are
    /// prepared and embedded, and the scan stops once `MAX_FALLBACK_FACES`
    /// contributors are found, so the extra work is bounded by the candidate
    /// list rather than the document size.
    pub(super) fn fallback_faces(missing: &BTreeSet<char>) -> Vec<(Self, PreparedFont)> {
        if missing.is_empty() {
            return Vec::new();
        }
        // An explicit INKLING_PDF_FONT keeps the primary face the user asked
        // for; gaps are filled from system faces. The renderer has no
        // user-facing warning channel, so record one diagnostic instead of
        // silently switching fonts. Report only after a fallback face actually
        // contributes, so the message never claims a switch that did not happen.
        let explicit_font_gap = std::env::var_os("INKLING_PDF_FONT")
            .is_some()
            .then_some(missing.len());
        // Fallback always prioritizes a CJK face: the primary was chosen for
        // the document's own script, so any missing glyph is usually CJK.
        let mut paths = base_font_candidates(true);
        // Tests inject an exact candidate list; do not append system symbol or
        // fontconfig faces that would defeat the controlled fixture.
        if test_font_candidates_override().is_none() {
            #[cfg(target_os = "macos")]
            paths.extend(
                [
                    "/System/Library/Fonts/Apple Symbols.ttf",
                    "/System/Library/Fonts/Symbol.ttf",
                ]
                .map(|path| (PathBuf::from(path), 0)),
            );
            #[cfg(target_os = "windows")]
            if let Some(directory) = std::env::var_os("WINDIR") {
                paths.extend(
                    ["seguisym.ttf", "seguiemj.ttf"]
                        .map(|file| (PathBuf::from(&directory).join("Fonts").join(file), 0)),
                );
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            paths.extend(crate::platform::font::fontconfig_match(
                std::process::Command::new("fc-match"),
                "sans-serif:style=Regular",
            ));
        }
        // Only faces that actually cover part of `missing` consume one of the
        // eight slots. The primary face is normally first in the candidate
        // list; it covers none of `missing` (those glyphs failed its prepare),
        // so it is skipped instead of being embedded a second time. Faces that
        // contribute nothing also do not push symbol-only candidates past the
        // budget.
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
            }
            if remaining.is_empty() || prepared.len() >= MAX_FALLBACK_FACES {
                break;
            }
        }
        if !prepared.is_empty()
            && let Some(missing_count) = explicit_font_gap
            && let Some(notice) = explicit_font_fallback_notice(missing_count)
        {
            crate::diagnostics::log_info(&notice);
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
        // `prepare` consumes the original bytes on success: after this point the
        // subset below and the retained metrics are all that embedding needs.
        // Taking them first (instead of cloning) keeps the peak at one copy.
        let original = self
            .original_bytes_mut()
            .take()
            .ok_or_else(|| invalid("font data was already released after preparation"))?;
        let subset = match subsetter::subset(&original, self.face_index, &remapper) {
            Ok(subset) => subset,
            Err(error) => {
                // Keep the face usable if the caller retries or reports the error.
                *self.original_bytes_mut() = Some(original);
                eprintln!(
                    "font subsetting failed for {} face {}: {error:?}",
                    self.base_name, self.face_index
                );
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    tr!(
                        "字体子集化失败，无法生成 PDF。请换用其他字体或重新安装当前字体后重试。",
                        "Font subsetting failed, so the PDF could not be generated. Try a different font or reinstall the current font, then try again."
                    ),
                ));
            }
        };
        drop(original);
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

    fn original_bytes_mut(&self) -> std::sync::MutexGuard<'_, Option<Vec<u8>>> {
        self.bytes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn retains_original_bytes(&self) -> bool {
        self.original_bytes_mut().is_some()
    }
}

/// Build the one-time diagnostic for an explicit `INKLING_PDF_FONT` face that
/// leaves glyphs to system fallback.
///
/// The renderer returns only bytes or an error and the UI only surfaces the
/// final export result, so the diagnostics log is the existing channel that
/// can carry this notice without changing the fallback behaviour.
fn explicit_font_fallback_notice(missing_count: usize) -> Option<String> {
    if missing_count == 0 {
        return None;
    }
    Some(trf!(
        "显式字体（INKLING_PDF_FONT）缺少 {count} 个字符，已回退系统字体",
        "The explicit PDF font (INKLING_PDF_FONT) is missing {count} character(s); system fallback fonts are used",
        count = missing_count
    ))
}

pub(super) fn is_cjk_letter(c: char) -> bool {
    matches!(
        c as u32,
        0x3041..=0x30ff | 0x3105..=0x312f | 0x31a0..=0x31bf
            | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xac00..=0xd7a3
            | 0xf900..=0xfaff | 0x20000..=0x2fa1f | 0x30000..=0x323af
    )
}

/// CJK letters plus the punctuation whose absence from every font must fail a
/// document export.
///
/// Font discovery and fallback still key off [`is_cjk_letter`] so punctuation
/// alone cannot drive family selection; this broader predicate decides whether
/// a missing glyph is document-critical CJK text, including `。`, `，`, `！`,
/// `（`, and `：`. It deliberately excludes U+3000 and fullwidth Latin/digits
/// (`Ａ`, `１`): fonts routinely omit those, and they are not essential CJK
/// content, so a document must still export. Halfwidth katakana letters
/// (`ｱ`..`ﾟ`) are required: they are real Japanese prose, and a missing glyph
/// would otherwise be silently painted as `?`.
///
/// Beyond everyday ideographs and kana, the predicate covers the blocks that
/// appear in real Chinese/Japanese/Korean text and are commonly absent from
/// Latin-only fallbacks: CJK compatibility ideographs and compatibility forms,
/// enclosed CJK letters/months/ideographs, Hangul jamo and its extended
/// blocks, vertical forms, and small form variants. Leaving these out would
/// make a missing glyph degrade to `?` instead of producing the actionable
/// font error.
pub(super) fn is_cjk_required(c: char) -> bool {
    is_cjk_letter(c)
        || matches!(
            c as u32,
            0x1100..=0x11ff      // Hangul Jamo
                | 0x2e80..=0x2fff // CJK radicals, Kangxi radicals, ideographic description
                | 0x3001..=0x303f // CJK symbols and punctuation
                | 0x3130..=0x318f // Hangul compatibility Jamo
                | 0x3190..=0x31ff // Kanbun, Bopomofo extended, CJK strokes, katakana extensions
                | 0x3200..=0x32ff // Enclosed CJK letters and months
                | 0x3300..=0x33ff // CJK compatibility
                | 0xa960..=0xa97f // Hangul Jamo extended-A
                | 0xd7b0..=0xd7ff // Hangul Jamo extended-B
                | 0xfe10..=0xfe1f // Vertical forms
                | 0xfe30..=0xfe4f // CJK compatibility forms
                | 0xfe50..=0xfe6f // Small form variants
                | 0x1f200..=0x1f2ff // Enclosed ideographic supplement
                | 0xff01..=0xff0f
                | 0xff1a..=0xff20
                | 0xff3b..=0xff40
                | 0xff5b..=0xff65
                | 0xff66..=0xff9f
        )
}

/// Platform font candidates shared by primary discovery and glyph fallback.
///
/// `discover_for` chooses the primary face from this list and `fallback_faces`
/// starts from the same list before appending symbol-only faces. Keeping one
/// source prevents the two paths from drifting apart. `prefer_cjk` reorders the
/// Linux list: a document with no CJK letters keeps generic Latin sans ahead of
/// CJK faces, while CJK documents and fallback put fontconfig's Simplified
/// Chinese match and Noto CJK first. Missing files are skipped by `from_path`,
/// so listing a path that a platform may not ship is harmless.
fn base_font_candidates(prefer_cjk: bool) -> Vec<(PathBuf, u32)> {
    if let Some(candidates) = test_font_candidates_override() {
        return candidates;
    }
    crate::platform::font::candidate_dirs(prefer_cjk)
}

#[cfg(test)]
thread_local! {
    /// Exact candidate list for discovery and fallback in tests that must not
    /// depend on (or mutate) the machine's font configuration.
    static FONT_CANDIDATES_OVERRIDE: std::cell::RefCell<Option<Vec<(PathBuf, u32)>>> =
        const { std::cell::RefCell::new(None) };
}

fn test_font_candidates_override() -> Option<Vec<(PathBuf, u32)>> {
    #[cfg(test)]
    {
        FONT_CANDIDATES_OVERRIDE.with(|slot| slot.borrow().clone())
    }
    #[cfg(not(test))]
    {
        None
    }
}

#[cfg(test)]
struct FontCandidatesReset;

#[cfg(test)]
impl Drop for FontCandidatesReset {
    fn drop(&mut self) {
        FONT_CANDIDATES_OVERRIDE.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Run `f` with discovery and fallback restricted to `candidates`.
///
/// The override is thread-local, so parallel tests are unaffected and no
/// process-wide environment variable is changed.
#[cfg(test)]
pub(super) fn with_font_candidates<R>(candidates: Vec<(PathBuf, u32)>, f: impl FnOnce() -> R) -> R {
    FONT_CANDIDATES_OVERRIDE.with(|slot| *slot.borrow_mut() = Some(candidates));
    let _reset = FontCandidatesReset;
    f()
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
    paths.extend(crate::platform::font::fontconfig_match(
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
        if std::env::var_os("INKLING_PDF_FONT").is_some() {
            eprintln!(
                "skipping discovers_and_measures_local_font: INKLING_PDF_FONT overrides discovery"
            );
            return;
        }
        let used: BTreeSet<char> = "Hello 世界".chars().collect();
        let required: Vec<char> = used.iter().copied().filter(|&c| is_cjk_letter(c)).collect();
        let full_coverage = base_font_candidates(!required.is_empty())
            .into_iter()
            .filter(|(path, _)| path.is_file())
            .filter_map(|(path, index)| FontFace::from_path(&path, index).ok())
            .any(|face| required.iter().all(|&c| face.gid(c).is_some()));
        if !full_coverage {
            // Explicit skip only when this machine genuinely has no face that
            // covers the required letters; otherwise a Latin-only primary is a
            // regression and must fail below.
            eprintln!(
                "skipping discovers_and_measures_local_font: no installed font candidate covers {required:?}"
            );
            return;
        }
        let face = FontFace::discover_for(&used).expect("a candidate covers every required glyph");
        assert!(face.gid('A').is_some());
        for &c in &required {
            assert!(
                face.gid(c).is_some(),
                "discovery picked {} which does not cover required CJK letter {c:?}",
                face.base_name
            );
        }
        let prepared = face.prepare(&used).expect("subset font");
        assert!(!prepared.bytes.is_empty());
        assert!(prepared.char_to_gid.contains_key(&'世'));
        assert!(
            !face.retains_original_bytes(),
            "prepare must release the full font bytes once the subset exists"
        );
    }

    #[test]
    fn prepare_releases_the_original_font_bytes_after_subsetting() {
        let Some((latin, _)) = platform_font_pair() else {
            eprintln!(
                "skipping prepare_releases_the_original_font_bytes_after_subsetting: platform fonts are not installed"
            );
            return;
        };
        let face = FontFace::from_path(&latin, 0).expect("parse platform font");
        assert!(face.retains_original_bytes());
        let used = BTreeSet::from(['A', 'B']);
        let prepared = face.prepare(&used).expect("subset font");
        assert!(
            !face.retains_original_bytes(),
            "the original Vec<u8> must not stay resident after prepare"
        );
        assert!(!prepared.bytes.is_empty(), "the subset must be retained");
        assert_eq!(prepared.widths.len(), prepared.char_to_gid.len() + 1);
        for c in used {
            assert!(
                prepared.char_to_gid.contains_key(&c),
                "subset must keep {c:?}"
            );
        }
        assert!(
            prepared.widths.iter().any(|width| *width > 0.0),
            "widths must be measured from the retained metrics"
        );
        // Metrics and cmap survive the byte release; write_font only needs these.
        assert!(face.units_per_em > 0);
        assert!(face.gid('A').is_some());
    }

    #[test]
    fn cjk_required_predicate_includes_punctuation_but_not_ascii_or_fullwidth() {
        for c in ['，', '。', '！', '（', '：', '界', 'あ', '한', 'ｱ', 'ﾟ'] {
            assert!(is_cjk_required(c), "{c:?} should count as required CJK");
        }
        for c in [',', '.', '!', '(', ':'] {
            assert!(!is_cjk_required(c), "{c:?} is ASCII punctuation");
        }
        // Spacing and fullwidth Latin/digits are not document-critical: a font
        // may omit them without blocking export.
        for c in ['\u{3000}', 'Ａ', '１'] {
            assert!(!is_cjk_required(c), "{c:?} must not be required CJK");
        }
    }

    #[test]
    fn cjk_required_covers_compatibility_enclosed_and_jamo_blocks() {
        // Blocks that appear in real CJK text but are absent from many
        // Latin-only fallbacks. Omitting them would silently paint `?` instead
        // of reporting an actionable missing-glyph error.
        for (c, block) in [
            ('\u{1100}', "Hangul Jamo start"),
            ('\u{11ff}', "Hangul Jamo end"),
            ('\u{2e80}', "CJK radicals supplement start"),
            ('\u{2fff}', "ideographic description end"),
            ('\u{3130}', "Hangul compatibility Jamo start"),
            ('\u{318f}', "Hangul compatibility Jamo end"),
            ('\u{3190}', "Kanbun start"),
            ('\u{31ff}', "katakana phonetic extensions end"),
            ('\u{3200}', "enclosed CJK start"),
            ('\u{32ff}', "enclosed CJK end"),
            ('\u{3300}', "CJK compatibility start"),
            ('\u{33ff}', "CJK compatibility end"),
            ('\u{a960}', "Hangul Jamo extended-A start"),
            ('\u{a97f}', "Hangul Jamo extended-A end"),
            ('\u{d7b0}', "Hangul Jamo extended-B start"),
            ('\u{d7ff}', "Hangul Jamo extended-B end"),
            ('\u{fe10}', "vertical forms start"),
            ('\u{fe1f}', "vertical forms end"),
            ('\u{fe50}', "small form variants start"),
            ('\u{fe6f}', "small form variants end"),
            ('\u{1f200}', "enclosed ideographic supplement start"),
            ('\u{1f2ff}', "enclosed ideographic supplement end"),
        ] {
            assert!(is_cjk_required(c), "{c:?} ({block}) must be required CJK");
        }
    }

    #[test]
    fn explicit_font_fallback_notice_only_fires_for_explicit_fonts_with_gaps() {
        assert!(explicit_font_fallback_notice(0).is_none());
        let notice = explicit_font_fallback_notice(3).expect("explicit font gap notice");
        assert!(
            notice.contains('3'),
            "notice must include the gap count: {notice}"
        );
    }

    #[test]
    fn halfwidth_katakana_is_required_without_steering_the_primary_face() {
        // The whole halfwidth katakana letter block U+FF66..=U+FF9F is real
        // Japanese text, so a missing glyph must fail export rather than turn
        // into `?`. It stays out of `is_cjk_letter` on purpose: the primary
        // family should still follow the document's main script.
        for c in ['\u{ff66}', 'ｱ', 'ｶ', 'ﾞ', 'ﾟ'] {
            assert!(is_cjk_required(c), "{c:?} should be required CJK");
            assert!(
                !is_cjk_letter(c),
                "{c:?} must not influence primary font selection"
            );
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn base_candidates_list_platform_cjk_faces() {
        let paths: Vec<PathBuf> = base_font_candidates(true)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        #[cfg(target_os = "macos")]
        {
            if paths.is_empty() {
                eprintln!(
                    "skipping base_candidates_list_platform_cjk_faces: no macOS CJK font is installed"
                );
                return;
            }
            for path in &paths {
                assert!(
                    path.is_file(),
                    "macOS candidate is not a real file: {}",
                    path.display()
                );
            }
        }
        #[cfg(target_os = "windows")]
        {
            let names: Vec<String> = paths
                .iter()
                .filter_map(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect();
            for expected in ["malgun.ttf", "YuGothM.ttc", "meiryo.ttc"] {
                assert!(
                    names.iter().any(|name| name.as_str() == expected),
                    "missing Windows candidate {expected}"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_candidates_are_real_files_or_explicitly_skipped() {
        let candidates = crate::platform::font::macos_cjk_candidates();
        if candidates.is_empty() {
            // A macOS install without any system CJK face is unusual; say so
            // instead of passing a test that never examined a real file.
            eprintln!(
                "skipping macos_candidates_are_real_files_or_explicitly_skipped: no macOS CJK font is installed"
            );
            return;
        }
        for (path, _) in &candidates {
            assert!(
                path.is_file(),
                "macOS PDF font candidate does not exist: {}",
                path.display()
            );
        }
        if let Some(pingfang) = crate::platform::font::macos_asset_font("PingFang.ttc") {
            assert!(pingfang.is_file(), "resolved PingFang must exist");
            assert!(
                candidates.iter().any(|(path, _)| path == &pingfang),
                "resolved PingFang must be in the candidate list"
            );
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn base_candidates_keep_platform_order_without_cjk_preference() {
        // Product decision: only Linux has a Latin-first alternative order.
        // The macOS and Windows lists start with faces that cover Latin and
        // CJK alike (Arial Unicode / Microsoft YaHei), so an English-only
        // document follows the same CJK-first order and `prefer_cjk` changes
        // nothing here. This test pins that order so a future edit has to
        // decide explicitly rather than silently reorder English documents.
        let english = base_font_candidates(false);
        let cjk = base_font_candidates(true);
        assert_eq!(
            english, cjk,
            "platform candidate lists must not depend on prefer_cjk"
        );
        let names: Vec<String> = english
            .iter()
            .filter_map(|(path, _)| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        #[cfg(target_os = "macos")]
        {
            let expected: Vec<String> = crate::platform::font::macos_cjk_candidates()
                .into_iter()
                .filter_map(|(path, _)| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect();
            assert_eq!(
                names, expected,
                "macOS CJK-first candidate order is intentional"
            );
            if let Some(pingfang) = crate::platform::font::macos_asset_font("PingFang.ttc") {
                assert_eq!(
                    names.last().map(String::as_str),
                    pingfang.file_name().and_then(|name| name.to_str()),
                    "dynamically resolved PingFang stays last"
                );
            }
        }
        #[cfg(target_os = "windows")]
        if std::env::var_os("WINDIR").is_some() {
            assert_eq!(
                names,
                [
                    "msyh.ttc",
                    "msyh.ttf",
                    "simsun.ttc",
                    "arial.ttf",
                    "malgun.ttf",
                    "YuGothM.ttc",
                    "meiryo.ttc",
                ],
                "Windows CJK-first candidate order is intentional"
            );
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn base_candidates_put_latin_first_for_english_and_cjk_first_otherwise() {
        fn matches(path: &PathBuf, name: &str) -> bool {
            path.file_name()
                .is_some_and(|file_name| file_name == std::ffi::OsStr::new(name))
        }

        fn first(candidates: &[(PathBuf, u32)], name: &str) -> usize {
            candidates
                .iter()
                .position(|(path, _)| matches(path, name))
                .unwrap_or_else(|| panic!("missing fixed candidate {name}"))
        }

        fn last(candidates: &[(PathBuf, u32)], name: &str) -> usize {
            candidates
                .iter()
                .rposition(|(path, _)| matches(path, name))
                .unwrap_or_else(|| panic!("missing fixed candidate {name}"))
        }

        // fc-match results precede the fixed entries and may repeat the same
        // file names, so compare a first match against the last fixed match:
        // either way the fixed order decides the assertion.
        let english = base_font_candidates(false);
        let english_dejavu = first(&english, "DejaVuSans.ttf");
        let english_liberation = first(&english, "LiberationSans-Regular.ttf");
        let english_noto = last(&english, "NotoSansCJK-Regular.ttc");
        assert!(
            english_dejavu < english_noto && english_liberation < english_noto,
            "English documents should prefer DejaVu/Liberation over Noto CJK"
        );

        let cjk = base_font_candidates(true);
        let cjk_noto = first(&cjk, "NotoSansCJK-Regular.ttc");
        let cjk_dejavu = last(&cjk, "DejaVuSans.ttf");
        assert!(
            cjk_noto < cjk_dejavu,
            "CJK documents should prefer Noto CJK over DejaVu"
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_candidate_order_puts_fixed_latin_ahead_without_cjk_preference() {
        let path = |value: &str| (PathBuf::from(value), 0);
        let chinese = vec![path("/fc/NotoSansCJK-Regular.ttc")];
        let generic = vec![
            path("/fc/NotoSansCJK-Regular.ttc"),
            path("/fc/DejaVuSans.ttf"),
        ];
        let noto = [
            path("/noto/NotoSansCJK-Regular.ttc"),
            path("/noto/NotoSansCJKsc-Regular.otf"),
        ];
        let latin = [
            path("/latin/DejaVuSans.ttf"),
            path("/latin/LiberationSans-Regular.ttf"),
        ];

        let english = crate::platform::font::linux_font_candidates(
            false,
            chinese.clone(),
            generic.clone(),
            noto.clone(),
            latin.clone(),
        );
        assert_eq!(&english[..2], &latin);
        let last_latin = english
            .iter()
            .rposition(|candidate| latin.contains(candidate))
            .unwrap();
        let first_generic = english
            .iter()
            .position(|candidate| generic.contains(candidate))
            .unwrap();
        let first_noto = english
            .iter()
            .position(|candidate| noto.contains(candidate))
            .unwrap();
        assert!(
            last_latin < first_generic,
            "fixed Latin faces must precede fontconfig's generic sans so an English document does not embed a CJK face"
        );
        assert!(
            first_generic < first_noto,
            "the fixed Noto safety net stays behind generic sans"
        );

        let cjk = crate::platform::font::linux_font_candidates(
            true,
            chinese.clone(),
            generic,
            noto.clone(),
            latin,
        );
        assert_eq!(cjk[0], chinese[0]);
        let last_chinese = cjk
            .iter()
            .rposition(|candidate| chinese.contains(candidate))
            .unwrap();
        let first_noto = cjk
            .iter()
            .position(|candidate| noto.contains(candidate))
            .unwrap();
        assert!(last_chinese < first_noto);
    }

    /// A pair of everyday fonts where the first lacks most CJK glyphs and the
    /// second covers them. `None` when the platform does not ship both.
    fn platform_font_pair() -> Option<(PathBuf, PathBuf)> {
        #[cfg(target_os = "macos")]
        let (latin, cjk) = (
            "/System/Library/Fonts/Supplemental/Verdana.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        );
        #[cfg(target_os = "windows")]
        let (latin, cjk) = (r"C:\Windows\Fonts\arial.ttf", r"C:\Windows\Fonts\msyh.ttc");
        #[cfg(all(unix, not(target_os = "macos")))]
        let (latin, cjk) = (
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        );
        let (latin, cjk) = (PathBuf::from(latin), PathBuf::from(cjk));
        (latin.is_file() && cjk.is_file()).then_some((latin, cjk))
    }

    #[test]
    fn latin_face_is_returned_for_fallback_without_han_glyphs() {
        #[cfg(target_os = "macos")]
        let font = "/System/Library/Fonts/Supplemental/Verdana.ttf";
        #[cfg(target_os = "windows")]
        let font = r"C:\Windows\Fonts\arial.ttf";
        #[cfg(all(unix, not(target_os = "macos")))]
        let font = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
        let path = PathBuf::from(font);
        if !path.is_file() {
            eprintln!(
                "skipping latin_face_is_returned_for_fallback_without_han_glyphs: {} is not installed",
                path.display()
            );
            return;
        }
        assert!(
            FontFace::choose_best([(path.clone(), 0)], &[])
                .unwrap()
                .gid('A')
                .is_some()
        );
        // A lone face that cannot draw 界 is still returned as primary so that
        // `fallback_faces` can supply the glyph; the chooser itself never
        // pretends the character is present.
        let face = FontFace::choose_best([(path, 0)], &['界']).unwrap();
        assert!(face.gid('界').is_none());
    }

    #[test]
    fn choose_best_prefers_a_face_that_covers_every_required_glyph() {
        let Some((latin, cjk)) = platform_font_pair() else {
            eprintln!(
                "skipping choose_best_prefers_a_face_that_covers_every_required_glyph: platform fonts are not installed"
            );
            return;
        };
        let face = FontFace::choose_best([(latin, 0), (cjk, 0)], &['界']).unwrap();
        assert!(face.gid('界').is_some());
    }

    #[test]
    fn choose_best_keeps_the_face_missing_the_fewest_glyphs() {
        let Some((latin, cjk)) = platform_font_pair() else {
            eprintln!(
                "skipping choose_best_keeps_the_face_missing_the_fewest_glyphs: platform fonts are not installed"
            );
            return;
        };
        // U+10FFFF lies outside every Unicode plane and is absent from all
        // practical fonts, so no candidate covers everything; the CJK face
        // still misses strictly fewer glyphs and must win over the earlier
        // Latin candidate.
        let required = ['界', '\u{10FFFF}'];
        let face = FontFace::choose_best([(latin, 0), (cjk, 0)], &required).unwrap();
        assert!(face.gid('界').is_some());
        assert!(face.gid('\u{10FFFF}').is_none());
    }

    #[test]
    fn fallback_faces_cover_everyday_cjk_when_a_font_is_installed() {
        let missing = BTreeSet::from(['界']);
        let prepared = FontFace::fallback_faces(&missing);
        assert!(prepared.len() <= 8);
        if prepared.is_empty() {
            // When fontconfig is available it should find some face for 界, so
            // an empty result means fallback discovery regressed rather than
            // the machine lacking fonts.
            #[cfg(all(unix, not(target_os = "macos")))]
            if std::process::Command::new("fc-match")
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
            {
                panic!(
                    "fallback_faces found no face for 界 although fc-match is available and working"
                );
            }
            // No suitable font on this machine; returning no faces is safe and
            // lets the caller report the missing glyph.
            eprintln!(
                "skipping fallback_faces_cover_everyday_cjk_when_a_font_is_installed: no fallback font is installed"
            );
            return;
        }
        assert!(
            prepared
                .iter()
                .any(|(_, font)| font.char_to_gid.contains_key(&'界')),
            "a fallback face should provide the CJK glyph for 界"
        );
        assert!(
            prepared
                .iter()
                .all(|(face, _)| !face.retains_original_bytes()),
            "fallback faces must also release the full font after preparation"
        );
    }

    #[test]
    fn fallback_skips_the_primary_and_faces_that_contribute_nothing() {
        if std::env::var_os("INKLING_PDF_FONT").is_some() {
            eprintln!(
                "skipping fallback_skips_the_primary_and_faces_that_contribute_nothing: INKLING_PDF_FONT overrides discovery"
            );
            return;
        }
        let Some((latin, cjk)) = platform_font_pair() else {
            eprintln!(
                "skipping fallback_skips_the_primary_and_faces_that_contribute_nothing: platform fonts are not installed"
            );
            return;
        };
        with_font_candidates(vec![(latin, 0), (cjk, 0)], || {
            // With no CJK letter required, the first loadable candidate is the
            // primary; its prepared subset cannot contain 界.
            let primary = FontFace::discover_for(&BTreeSet::from(['A'])).unwrap();
            assert!(primary.gid('界').is_none());
            let missing = BTreeSet::from(['界']);
            let fallback = FontFace::fallback_faces(&missing);
            // The Latin primary appears first again but covers none of the
            // missing glyphs, so it must not consume a slot or be embedded a
            // second time. Only the CJK face contributes.
            assert_eq!(fallback.len(), 1, "only the contributing face is kept");
            assert!(fallback[0].1.char_to_gid.contains_key(&'界'));
        });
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
            eprintln!(
                "skipping fontconfig_finds_a_font_in_a_configured_nonstandard_directory: fc-match is unavailable"
            );
            return;
        }
        #[cfg(target_os = "macos")]
        let installed = Path::new("/System/Library/Fonts/Supplemental/Arial Unicode.ttf");
        #[cfg(not(target_os = "macos"))]
        let installed = Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc");
        if !installed.is_file() {
            eprintln!(
                "skipping fontconfig_finds_a_font_in_a_configured_nonstandard_directory: {} is not installed",
                installed.display()
            );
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
        let candidates = crate::platform::font::fontconfig_candidates(query, true);
        assert!(candidates.iter().any(|(path, _)| path == &font));
        let face = FontFace::choose_best(candidates, &['界']).unwrap();
        assert!(face.gid('界').is_some());
    }
}
