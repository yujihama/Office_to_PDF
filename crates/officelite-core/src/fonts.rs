//! System font discovery, Office-font substitution and glyph metrics.
//!
//! No fontconfig / FreeType / Cairo involved: font files are memory-mapped and read with
//! the pure-Rust `ttf-parser`. A [`FontSystem`] is built once per process and shared by
//! every conversion; all lookups after initialisation are lock-free.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap;

use crate::ir::{FamilyId, FontRole, FontSpec};
use crate::ooxml::classify_font_role;
use crate::script::{self, Bucket, CjkLang};

/// One face found on disk (not yet loaded).
struct FaceEntry {
    path: PathBuf,
    index: u32,
    weight: u16,
    italic: bool,
    /// Bit `b` set = the face has a glyph for the probe character of script bucket `b`.
    coverage: u64,
    /// Font supplied in memory (`FontSystem::from_memory`) instead of a file.
    data: Option<&'static [u8]>,
}

const UNKNOWN: u32 = u32::MAX;

/// A loaded font face with O(1) character -> (glyph, advance) lookup.
pub struct LoadedFace {
    pub id: u16,
    pub data: &'static [u8],
    pub index: u32,
    face: ttf_parser::Face<'static>,
    pub upem: f32,
    /// Ascent / descent (positive) / natural line height, as fractions of the em size.
    pub ascent: f32,
    pub descent: f32,
    pub line_height: f32,
    pub cap_height: f32,
    pub is_cff: bool,
    pub is_cjk: bool,
    pub weight: u16,
    pub italic: bool,
    pub monospaced: bool,
    pub italic_angle: f32,
    pub bbox: [i16; 4],
    pub ps_name: String,
    pub underline_pos: f32,
    pub underline_thick: f32,
    /// Character -> (glyph, advance) cache: 256 pages of 256 entries, filled on first use of each
    /// character (`UNKNOWN` = not looked up yet). Shared by all threads; races are harmless because
    /// every thread computes the same value.
    pages: Box<[OnceLock<Box<[AtomicU32]>>]>,
    /// Shaping engine view of the face, created on first use (complex scripts only).
    shaper: OnceLock<Option<rustybuzz::Face<'static>>>,
}

impl LoadedFace {
    /// Glyph id and advance (font units) for a character; glyph id 0 means "not in this font".
    #[inline]
    pub fn glyph(&self, ch: char) -> (u16, u16) {
        let cp = ch as u32;
        if cp < 0x10000 {
            let page = self.pages[(cp >> 8) as usize].get_or_init(|| (0..256).map(|_| AtomicU32::new(UNKNOWN)).collect());
            let slot = &page[(cp & 0xFF) as usize];
            let v = slot.load(Ordering::Relaxed);
            if v != UNKNOWN {
                return ((v >> 16) as u16, v as u16);
            }
            let (g, a) = self.lookup_slow(ch);
            slot.store(((g as u32) << 16) | a as u32, Ordering::Relaxed);
            (g, a)
        } else {
            self.lookup_slow(ch)
        }
    }

    fn lookup_slow(&self, ch: char) -> (u16, u16) {
        match self.face.glyph_index(ch) {
            Some(g) => (g.0, self.face.glyph_hor_advance(g).unwrap_or(0)),
            None => (0, 0),
        }
    }

    /// Advance of a glyph id in font units.
    pub fn advance(&self, gid: u16) -> u16 {
        self.face.glyph_hor_advance(ttf_parser::GlyphId(gid)).unwrap_or(0)
    }

    pub fn glyph_count(&self) -> u16 {
        self.face.number_of_glyphs()
    }

    /// Feed the outline of a glyph (font units, y up) to `builder`. Returns false for empty glyphs.
    pub fn outline(&self, gid: u16, builder: &mut dyn ttf_parser::OutlineBuilder) -> bool {
        self.face.outline_glyph(ttf_parser::GlyphId(gid), builder).is_some()
    }

    /// The face prepared for OpenType shaping (GSUB/GPOS), built once.
    pub fn shaper(&self) -> Option<&rustybuzz::Face<'static>> {
        self.shaper.get_or_init(|| rustybuzz::Face::from_slice(self.data, self.index)).as_ref()
    }
}

/// The font chain used for one combination of (latin family, east-asian family, bold, italic).
pub struct ResolvedFont {
    pub faces: Vec<Arc<LoadedFace>>,
    pub synth_bold: Vec<bool>,
    pub synth_italic: Vec<bool>,
}

impl ResolvedFont {
    /// Find the first face in the chain that has a glyph for `ch`.
    /// Returns `(slot, glyph id, advance in font units)`; slot 0 with glyph 0 if nothing matches.
    #[inline]
    pub fn lookup(&self, ch: char) -> (u8, u16, u16) {
        for (i, f) in self.faces.iter().enumerate() {
            let (g, a) = f.glyph(ch);
            if g != 0 {
                return (i as u8, g, a);
            }
        }
        (0, 0, self.faces.first().map(|f| f.advance(0)).unwrap_or(0))
    }
}

/// All fonts available to the converter.
pub struct FontSystem {
    faces: Vec<FaceEntry>,
    by_family: FxHashMap<String, Vec<u16>>,
    loaded: Vec<OnceLock<Option<Arc<LoadedFace>>>>,
    /// Ranked fallback candidates per (script bucket, style, role, CJK language); computed on demand.
    fallback: Vec<OnceLock<Vec<u16>>>,
}

/// Number of distinct fallback cache keys (64 buckets x bold x italic x 3 roles x 4 CJK languages).
const FALLBACK_KEYS: usize = 64 * 2 * 2 * 3 * 4;

static GLOBAL: OnceLock<Arc<FontSystem>> = OnceLock::new();

const FONT_EXTS: [&str; 4] = ["ttf", "otf", "ttc", "otc"];

/// Normalise a family name for matching: lower-case, full-width ASCII folded to ASCII.
pub fn normalize_family(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.trim().chars() {
        let c = match ch as u32 {
            0xFF01..=0xFF5E => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            0x3000 => ' ',
            _ => ch,
        };
        for l in c.to_lowercase() {
            out.push(l);
        }
    }
    out
}

fn default_font_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(v) = std::env::var_os("OFFICELITE_FONT_DIRS") {
        dirs.extend(std::env::split_paths(&v));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        dirs.push("/System/Library/Fonts".into());
        dirs.push("/Library/Fonts".into());
        if let Some(h) = &home {
            dirs.push(h.join("Library/Fonts"));
        }
    } else if cfg!(target_os = "windows") {
        let windir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
        dirs.push(windir.join("Fonts"));
        if let Some(l) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(l).join("Microsoft\\Windows\\Fonts"));
        }
    } else {
        if let Some(h) = &home {
            dirs.push(h.join(".fonts"));
            dirs.push(h.join(".local/share/fonts"));
        }
        dirs.push("/usr/local/share/fonts".into());
        dirs.push("/usr/share/fonts".into());
    }
    dirs
}

fn collect_font_files(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_font_files(&p, out, depth + 1);
        } else if p.extension().and_then(|e| e.to_str()).map(|e| FONT_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x))).unwrap_or(false) {
            out.push(p);
        }
    }
}

struct Scanned {
    entry: FaceEntry,
    families: Vec<String>,
}

fn scan_file(path: &Path) -> Vec<Scanned> {
    let Ok(file) = std::fs::File::open(path) else { return Vec::new() };
    // SAFETY: the mapping is read-only and dropped before this function returns.
    let Ok(map) = (unsafe { memmap2::Mmap::map(&file) }) else { return Vec::new() };
    scan_data(&map, path, None)
}

/// Check OpenType `OS/2.fsType` permissions so restricted fonts (`0x0002` Restricted License
/// Embedding, `0x0100` No subsetting, `0x0200` Bitmap-only) are never silently embedded into PDFs.
pub fn is_embeddable_os2_fstype_bits(fs_type: u16) -> bool {
    // Bit 8 (0x0100): No subsetting (our PDF writer always subsets);
    // Bit 9 (0x0200): Bitmap embedding only.
    if (fs_type & 0x0300) != 0 {
        return false;
    }
    let perm = fs_type & 0x000F;
    // Bit 1 (0x0002): Restricted License Embedding; permitted under OpenType v3+ only if
    // a less-restrictive Preview & Print (0x0004) or Editable (0x0008) bit is also set.
    if (perm & 0x0002) != 0 && (perm & 0x000C) == 0 {
        return false;
    }
    true
}

fn is_embeddable_os2_fstype(face: &ttf_parser::Face<'_>) -> bool {
    let Some(os2) = face.raw_face().table(ttf_parser::Tag::from_bytes(b"OS/2")) else {
        return true;
    };
    if os2.len() < 10 {
        return true;
    }
    is_embeddable_os2_fstype_bits(u16::from_be_bytes([os2[8], os2[9]]))
}

fn scan_data(map: &[u8], path: &Path, data: Option<&'static [u8]>) -> Vec<Scanned> {
    let mut out = Vec::new();
    let n = ttf_parser::fonts_in_collection(map).unwrap_or(1);
    for index in 0..n {
        let Ok(face) = ttf_parser::Face::parse(map, index) else { continue };
        let t = face.tables();
        // Only outline fonts the PDF subsetter can embed (no bitmap-only / CFF2 fonts),
        // and never embed fonts whose OpenType OS/2.fsType prohibits subsetting/embedding.
        if (t.glyf.is_none() && t.cff.is_none()) || !is_embeddable_os2_fstype(&face) {
            continue;
        }
        let mut families: Vec<String> = Vec::new();
        for name in face.names() {
            if name.name_id != ttf_parser::name_id::FAMILY && name.name_id != ttf_parser::name_id::TYPOGRAPHIC_FAMILY {
                continue;
            }
            let s = name.to_string().or_else(|| {
                // Macintosh Roman names: accept when plain ASCII.
                if name.platform_id == ttf_parser::PlatformId::Macintosh && name.name.is_ascii() {
                    Some(String::from_utf8_lossy(name.name).into_owned())
                } else {
                    None
                }
            });
            if let Some(s) = s {
                let k = normalize_family(&s);
                if !k.is_empty() && !families.contains(&k) {
                    families.push(k);
                }
            }
        }
        if families.is_empty() {
            continue;
        }
        let mut coverage = 0u64;
        for (b, ch) in script::PROBES {
            if face.glyph_index(ch).is_some() {
                coverage |= 1 << (b as u8);
            }
        }
        out.push(Scanned {
            entry: FaceEntry { path: path.to_path_buf(), index, weight: face.weight().to_number(), italic: face.is_italic() || face.is_oblique(), coverage, data },
            families,
        });
    }
    out
}

/// Identity of a font file for cache validation.
#[derive(PartialEq, Eq)]
struct FileStamp {
    path: String,
    size: u64,
    mtime_ns: u128,
}

impl FileStamp {
    fn of(path: &Path) -> FileStamp {
        let (size, mtime_ns) = match std::fs::metadata(path) {
            Ok(m) => (m.len(), m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0)),
            Err(_) => (0, 0),
        };
        FileStamp { path: path.to_string_lossy().into_owned(), size, mtime_ns }
    }
}

fn scan_files(files: &[PathBuf]) -> Vec<Scanned> {
    // Scan in parallel when there are many files; each scan only touches a few header pages.
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
    if files.len() >= 64 && threads > 1 {
        let chunk = files.len().div_ceil(threads);
        std::thread::scope(|s| {
            let handles: Vec<_> = files.chunks(chunk).map(|c| s.spawn(move || c.iter().flat_map(|p| scan_file(p)).collect::<Vec<_>>())).collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        })
    } else {
        files.iter().flat_map(|p| scan_file(p)).collect()
    }
}

const FONT_CACHE_MAGIC: &str = "officelite-fontcache-v3";

/// Location of the font index cache, or `None` when caching is disabled / impossible.
/// `OFFICELITE_FONT_CACHE=off` disables it; any other value is used as the cache file path.
fn font_cache_path(dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("OFFICELITE_FONT_CACHE") {
        let s = v.to_string_lossy();
        if s.is_empty() || s == "0" || s.eq_ignore_ascii_case("off") {
            return None;
        }
        return Some(PathBuf::from(v));
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    // One cache file per distinct directory list.
    let mut h: u64 = 0xcbf29ce484222325;
    for d in dirs {
        for b in d.to_string_lossy().bytes().chain([0u8]) {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
    }
    Some(base.join("officelite-pdf").join(format!("fonts-{:016x}.idx", h)))
}

fn read_font_cache(path: &Path, stamps: &[FileStamp]) -> Option<Vec<Scanned>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    if lines.next()? != FONT_CACHE_MAGIC {
        return None;
    }
    let mut out = Vec::new();
    let mut file_idx = 0usize;
    let mut cur_path: Option<&str> = None;
    for line in lines {
        let mut f = line.split('\t');
        match f.next()? {
            "F" => {
                let st = stamps.get(file_idx)?;
                let (p, size, mtime) = (f.next()?, f.next()?.parse::<u64>().ok()?, f.next()?.parse::<u128>().ok()?);
                if p != st.path || size != st.size || mtime != st.mtime_ns {
                    return None;
                }
                cur_path = Some(p);
                file_idx += 1;
            }
            "C" => {
                let path = cur_path?;
                let index = f.next()?.parse::<u32>().ok()?;
                let weight = f.next()?.parse::<u16>().ok()?;
                let italic = f.next()? == "1";
                let coverage = u64::from_str_radix(f.next()?, 16).ok()?;
                let families: Vec<String> = f.next()?.split('\u{1f}').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect();
                if families.is_empty() {
                    return None;
                }
                out.push(Scanned { entry: FaceEntry { path: PathBuf::from(path), index, weight, italic, coverage, data: None }, families });
            }
            _ => return None,
        }
    }
    // Every current file must be covered (a new font file invalidates the cache).
    if file_idx != stamps.len() {
        return None;
    }
    Some(out)
}

fn write_font_cache(path: &Path, stamps: &[FileStamp], scanned: &[Scanned]) {
    // Paths with control characters cannot be represented in the line-based format.
    if stamps.iter().any(|s| s.path.contains(['\t', '\n', '\r'])) {
        return;
    }
    let mut text = String::with_capacity(stamps.len() * 96);
    text.push_str(FONT_CACHE_MAGIC);
    text.push('\n');
    let mut k = 0usize;
    for st in stamps {
        text.push_str(&format!("F\t{}\t{}\t{}\n", st.path, st.size, st.mtime_ns));
        while k < scanned.len() && scanned[k].entry.path.to_string_lossy() == st.path {
            let s = &scanned[k];
            let fams: Vec<String> = s.families.iter().map(|f| f.replace(['\t', '\n', '\r', '\u{1f}'], " ")).collect();
            text.push_str(&format!("C\t{}\t{}\t{}\t{:x}\t{}\n", s.entry.index, s.entry.weight, s.entry.italic as u8, s.entry.coverage, fams.join("\u{1f}")));
            k += 1;
        }
    }
    if k != scanned.len() {
        return; // unexpected ordering; do not write a cache that would lose faces
    }
    // Best effort: failure to write (read-only file system, ...) is not an error.
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

impl FontSystem {
    /// Process-wide font system using the default system font directories
    /// (plus `OFFICELITE_FONT_DIRS`). Built on first use.
    pub fn global() -> Arc<FontSystem> {
        GLOBAL.get_or_init(|| Arc::new(FontSystem::with_dirs(&default_font_dirs()))).clone()
    }

    /// Font system made of `extra` directories / font files followed by the default system directories.
    pub fn with_extra_dirs(extra: &[PathBuf]) -> FontSystem {
        let mut dirs: Vec<PathBuf> = extra.to_vec();
        dirs.extend(default_font_dirs());
        FontSystem::with_dirs(&dirs)
    }

    /// Build a font system from explicit directories (searched in order; earlier wins on name clashes).
    pub fn with_dirs(dirs: &[PathBuf]) -> FontSystem {
        let mut files = Vec::new();
        for d in dirs {
            if d.is_file() {
                files.push(d.clone());
            } else {
                collect_font_files(d, &mut files, 0);
            }
        }
        // Parsing ~100 font files costs several milliseconds, more than converting a small document.
        // The result is therefore cached on disk, keyed by every file's path, size and mtime.
        let stamps: Vec<FileStamp> = files.iter().map(|p| FileStamp::of(p)).collect();
        let cache_path = font_cache_path(dirs);
        let scanned: Vec<Scanned> = match cache_path.as_deref().and_then(|p| read_font_cache(p, &stamps)) {
            Some(s) => s,
            None => {
                let s = scan_files(&files);
                if let Some(p) = &cache_path {
                    write_font_cache(p, &stamps, &s);
                }
                s
            }
        };
        FontSystem::from_scanned(scanned)
    }

    /// Font system made of fonts held in memory (e.g. in a browser, where there are no system fonts).
    /// The data is kept for the lifetime of the process.
    pub fn from_memory(fonts: Vec<Vec<u8>>) -> FontSystem {
        let mut scanned = Vec::new();
        for (i, f) in fonts.into_iter().enumerate() {
            let data: &'static [u8] = Box::leak(f.into_boxed_slice());
            scanned.extend(scan_data(data, Path::new(&format!("memory-font-{}", i)), Some(data)));
        }
        FontSystem::from_scanned(scanned)
    }

    fn from_scanned(scanned: Vec<Scanned>) -> FontSystem {
        let mut faces = Vec::with_capacity(scanned.len());
        let mut by_family: FxHashMap<String, Vec<u16>> = FxHashMap::default();
        for s in scanned {
            if faces.len() >= u16::MAX as usize {
                break;
            }
            let id = faces.len() as u16;
            for f in s.families {
                by_family.entry(f).or_default().push(id);
            }
            faces.push(s.entry);
        }
        let loaded = (0..faces.len()).map(|_| OnceLock::new()).collect();
        let fallback = (0..FALLBACK_KEYS).map(|_| OnceLock::new()).collect();
        FontSystem { faces, by_family, loaded, fallback }
    }

    pub fn face_count(&self) -> usize {
        self.faces.len()
    }

    /// Sorted list of the family names that were found (normalised form).
    pub fn families(&self) -> Vec<String> {
        let mut v: Vec<String> = self.by_family.keys().cloned().collect();
        v.sort();
        v
    }

    fn load(&self, id: u16) -> Option<Arc<LoadedFace>> {
        self.loaded[id as usize]
            .get_or_init(|| {
                let e = &self.faces[id as usize];
                let data: &'static [u8] = match e.data {
                    Some(d) => d,
                    None => {
                        let file = std::fs::File::open(&e.path).ok()?;
                        // SAFETY: read-only mapping of a font file. It is intentionally leaked so that the parsed
                        // face can borrow it for the lifetime of the process (fonts are loaded at most once each).
                        let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
                        Box::leak(Box::new(map))
                    }
                };
                let face = ttf_parser::Face::parse(data, e.index).ok()?;
                let upem = face.units_per_em() as f32;
                if upem <= 0.0 {
                    return None;
                }
                let is_cjk = face.glyph_index('あ').is_some() || face.glyph_index('一').is_some() || face.glyph_index('한').is_some();
                // East Asian fonts differ wildly in their "hhea" line metrics (Noto CJK: 1.45 em,
                // MS Mincho / IPA: 1.0 em) although they are designed on the same 1 em body. Use the
                // typographic metrics (the em box) for them so every CJK font gets the same line
                // height as Office's own fonts; other scripts keep the usual line metrics.
                let typo = if is_cjk {
                    match (face.typographic_ascender(), face.typographic_descender()) {
                        (Some(a), Some(d)) if a > 0 && (a as i32 - d as i32) as f32 > upem * 0.8 => {
                            Some((a as f32 / upem, -(d as f32) / upem, face.typographic_line_gap().unwrap_or(0).max(0) as f32 / upem))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let (mut ascent, mut descent, gap) = typo.unwrap_or((face.ascender() as f32 / upem, -(face.descender() as f32) / upem, (face.line_gap() as f32 / upem).max(0.0)));
                if ascent <= 0.0 || ascent + descent < 0.5 {
                    ascent = 0.88;
                    descent = 0.12;
                }
                let mut line_height = ascent + descent + gap;
                // Office applies extra leading to East Asian fonts whose metrics have no line gap.
                if is_cjk && line_height < 1.3 {
                    line_height = 1.3;
                }
                let bb = face.global_bounding_box();
                let ps_name = face
                    .names()
                    .into_iter()
                    .filter(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
                    .find_map(|n| n.to_string())
                    .map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Font{}", id));
                let um = face.underline_metrics();
                Some(Arc::new(LoadedFace {
                    id,
                    data,
                    index: e.index,
                    upem,
                    ascent,
                    descent,
                    line_height,
                    cap_height: face.capital_height().map(|c| c as f32 / upem).unwrap_or(0.7),
                    is_cff: face.tables().cff.is_some() && face.tables().glyf.is_none(),
                    is_cjk,
                    weight: e.weight,
                    italic: e.italic,
                    monospaced: face.is_monospaced(),
                    italic_angle: face.italic_angle(),
                    bbox: [bb.x_min, bb.y_min, bb.x_max, bb.y_max],
                    ps_name,
                    underline_pos: um.map(|m| -(m.position as f32) / upem).unwrap_or(0.1),
                    underline_thick: um.map(|m| m.thickness as f32 / upem).filter(|t| *t > 0.0).unwrap_or(0.05),
                    pages: (0..256).map(|_| OnceLock::new()).collect(),
                    shaper: OnceLock::new(),
                    face,
                }))
            })
            .clone()
    }

    /// Faces of an installed family (exact, normalised name).
    fn family_faces(&self, norm: &str) -> Option<&[u16]> {
        self.by_family.get(norm).map(|v| v.as_slice())
    }

    fn first_available(&self, names: &[&str]) -> Option<&[u16]> {
        names.iter().find_map(|n| self.family_faces(n))
    }

    /// Pick the face of a family closest to the requested style. Returns (face, synth_bold, synth_italic).
    fn pick_style(&self, faces: &[u16], bold: bool, italic: bool) -> Option<(Arc<LoadedFace>, bool, bool)> {
        let target = if bold { 700i32 } else { 400 };
        let mut order: Vec<u16> = faces.to_vec();
        order.sort_by_key(|&id| {
            let e = &self.faces[id as usize];
            (if e.italic != italic { 1000 } else { 0 }) + (e.weight as i32 - target).abs()
        });
        for id in order {
            if let Some(f) = self.load(id) {
                let sb = bold && f.weight < 600;
                let si = italic && !f.italic;
                return Some((f, sb, si));
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve(&self, latin: &str, ea: &str, cs: &str, role: FontRole, bold: bool, italic: bool, lang: CjkLang) -> ResolvedFont {
        let mut out = ResolvedFont { faces: Vec::with_capacity(5), synth_bold: Vec::with_capacity(5), synth_italic: Vec::with_capacity(5) };
        let push = |out: &mut ResolvedFont, faces: Option<&[u16]>| {
            if let Some((f, sb, si)) = faces.and_then(|fs| self.pick_style(fs, bold, italic)) {
                if !out.faces.iter().any(|x| x.id == f.id) {
                    out.faces.push(f);
                    out.synth_bold.push(sb);
                    out.synth_italic.push(si);
                }
            }
        };
        let role = if !latin.is_empty() {
            classify_font_role(latin)
        } else if !ea.is_empty() {
            classify_font_role(ea)
        } else {
            role
        };
        if !latin.is_empty() {
            push(&mut out, self.find_family_lang(latin, lang));
        }
        if !ea.is_empty() {
            push(&mut out, self.find_family_lang(ea, lang));
        }
        if !cs.is_empty() {
            push(&mut out, self.find_family_lang(cs, lang));
        }
        if latin.is_empty() || out.faces.is_empty() {
            push(
                &mut out,
                self.first_available(match role {
                    FontRole::Sans => LATIN_SANS,
                    FontRole::Serif => LATIN_SERIF,
                    FontRole::Mono => LATIN_MONO,
                }),
            );
        }
        // Default East Asian font for the document language (Han characters look different in
        // Japanese, Simplified / Traditional Chinese and Korean fonts).
        if role == FontRole::Serif {
            push(&mut out, self.first_available(cjk_serif(lang)));
        }
        push(&mut out, self.first_available(cjk_sans(lang)));
        if out.faces.is_empty() {
            // Nothing matched any known name: take whatever font exists.
            for id in 0..self.faces.len() as u16 {
                if let Some(f) = self.load(id) {
                    out.faces.push(f);
                    out.synth_bold.push(bold);
                    out.synth_italic.push(italic);
                    break;
                }
            }
        }
        out
    }

    /// Like `find_family`, but substitutes for generic East Asian names follow the document language.
    fn find_family_lang(&self, name: &str, lang: CjkLang) -> Option<&[u16]> {
        let norm = normalize_family(name);
        if norm.is_empty() {
            return None;
        }
        if let Some(f) = self.family_faces(&norm) {
            return Some(f);
        }
        let subs = substitutes(&norm);
        // Names like "Noto Sans CJK" variants or unknown CJK families map to the Japanese lists;
        // re-target them when the document is Chinese / Korean.
        if lang != CjkLang::Ja {
            match subs.first() {
                Some(&"noto sans cjk jp") => return self.first_available(cjk_sans(lang)),
                Some(&"noto serif cjk jp") => return self.first_available(cjk_serif(lang)),
                _ => {}
            }
        }
        subs.iter().find_map(|s| self.family_faces(s))
    }

    /// Ranked fallback faces for a script bucket (best first), cached per process.
    fn fallback_candidates(&self, bucket: Bucket, bold: bool, italic: bool, role: FontRole, lang: CjkLang) -> &[u16] {
        let key = (((bucket as usize * 2 + bold as usize) * 2 + italic as usize) * 3 + role as usize) * 4 + lang as usize;
        self.fallback[key].get_or_init(|| {
            let bit = 1u64 << (bucket as u8);
            let preferred = preferred_families(bucket, role, lang);
            let target = if bold { 700i32 } else { 400 };
            let mut scored: Vec<(i64, u16)> = Vec::new();
            for (id, e) in self.faces.iter().enumerate() {
                if e.coverage & bit == 0 {
                    continue;
                }
                let names: Vec<&str> = self.by_family.iter().filter(|(_, ids)| ids.contains(&(id as u16))).map(|(n, _)| n.as_str()).collect();
                let rank = names.iter().filter_map(|n| preferred.iter().position(|p| p == n)).min();
                let generic = names.iter().any(|n| {
                    let serif = n.contains("serif") || n.contains("mincho") || n.contains("明朝") || n.contains("naskh");
                    let mono = n.contains("mono");
                    match role {
                        FontRole::Serif => serif,
                        FontRole::Mono => mono,
                        FontRole::Sans => !serif && !mono,
                    }
                });
                let noto = names.iter().any(|n| n.starts_with("noto"));
                let odd = names.iter().any(|n| n.contains("display") || n.contains("ui") || n.contains("looped") || n.contains("slanted") || n.contains("unifont") || n.contains("emoji"));
                let score = rank.map(|r| r as i64).unwrap_or(1000)
                    + if generic { 0 } else { 300 }
                    + if noto { 0 } else { 100 }
                    + if odd { 2000 } else { 0 }
                    + if e.italic != italic { 500 } else { 0 }
                    + (e.weight as i32 - target).abs() as i64 / 10;
                scored.push((score, id as u16));
            }
            scored.sort();
            scored.truncate(8);
            scored.into_iter().map(|(_, id)| id).collect()
        })
    }

    /// A face that can display `ch` when the requested fonts cannot. Returns (face, synth_bold, synth_italic).
    pub fn fallback_for(&self, ch: char, bold: bool, italic: bool, role: FontRole, lang: CjkLang) -> Option<(Arc<LoadedFace>, bool, bool)> {
        let style = |f: Arc<LoadedFace>| {
            let sb = bold && f.weight < 600;
            let si = italic && !f.italic;
            (f, sb, si)
        };
        if let Some(b) = script::bucket(ch) {
            for &id in self.fallback_candidates(b, bold, italic, role, lang) {
                if let Some(f) = self.load(id) {
                    if f.glyph(ch).0 != 0 {
                        return Some(style(f));
                    }
                }
            }
        }
        // Rare characters: try the broad-coverage fonts.
        for name in LAST_RESORT {
            if let Some(fs) = self.family_faces(name) {
                if let Some((f, sb, si)) = self.pick_style(fs, bold, italic) {
                    if f.glyph(ch).0 != 0 {
                        return Some((f, sb, si));
                    }
                }
            }
        }
        None
    }
}

/// Preferred fallback families per script, best first (normalised names).
fn preferred_families(bucket: Bucket, role: FontRole, lang: CjkLang) -> &'static [&'static str] {
    use Bucket::*;
    let serif = role == FontRole::Serif;
    match bucket {
        Latin | LatinExt | Vietnamese | Greek | Cyrillic => match role {
            FontRole::Serif => LATIN_SERIF,
            FontRole::Mono => LATIN_MONO,
            FontRole::Sans => LATIN_SANS,
        },
        Arabic if serif => &["noto naskh arabic", "noto serif arabic", "amiri", "traditional arabic", "times new roman", "dejavu sans"],
        Arabic => &["noto sans arabic", "noto naskh arabic", "noto kufi arabic", "arial", "tahoma", "segoe ui", "dejavu sans", "freeserif"],
        Hebrew if serif => &["noto serif hebrew", "david", "times new roman", "noto sans hebrew", "freeserif"],
        Hebrew => &["noto sans hebrew", "arial", "tahoma", "dejavu sans", "noto serif hebrew", "freesans"],
        Thai if serif => &["noto serif thai", "tlwg typo", "norasi", "noto sans thai"],
        Thai => &["noto sans thai", "noto sans thai ui", "loma", "garuda", "tahoma", "noto serif thai"],
        Devanagari => if serif { &["noto serif devanagari", "noto sans devanagari", "mangal"] } else { &["noto sans devanagari", "mangal", "noto serif devanagari"] },
        Bengali => if serif { &["noto serif bengali", "noto sans bengali"] } else { &["noto sans bengali", "vrinda", "noto serif bengali"] },
        Tamil => if serif { &["noto serif tamil", "noto sans tamil"] } else { &["noto sans tamil", "latha", "noto serif tamil"] },
        Telugu => &["noto sans telugu", "gautami", "noto serif telugu"],
        Kannada => &["noto sans kannada", "tunga", "noto serif kannada"],
        Malayalam => &["noto sans malayalam", "kartika", "noto serif malayalam"],
        Gujarati => &["noto sans gujarati", "shruti", "noto serif gujarati"],
        Gurmukhi => &["noto sans gurmukhi", "raavi", "noto serif gurmukhi"],
        Oriya => &["noto sans oriya", "kalinga", "noto serif oriya"],
        Sinhala => &["noto sans sinhala", "iskoola pota", "noto serif sinhala"],
        Khmer => &["noto sans khmer", "khmer ui", "noto serif khmer"],
        Lao => &["noto sans lao", "lao ui", "noto serif lao"],
        Myanmar => &["noto sans myanmar", "myanmar text", "noto serif myanmar"],
        Tibetan => &["noto serif tibetan", "microsoft himalaya"],
        Georgian => &["noto sans georgian", "sylfaen", "noto serif georgian", "dejavu sans"],
        Armenian => &["noto sans armenian", "sylfaen", "noto serif armenian", "dejavu sans"],
        Ethiopic => &["noto sans ethiopic", "nyala", "noto serif ethiopic"],
        Syriac => &["noto sans syriac", "estrangelo edessa"],
        Thaana => &["noto sans thaana", "mv boli"],
        Mongolian => &["noto sans mongolian", "mongolian baiti"],
        Hangul => if serif { cjk_serif(CjkLang::Ko) } else { cjk_sans(CjkLang::Ko) },
        Han | Kana | Bopomofo | CjkSymbols | Fullwidth | Enclosed => if serif { cjk_serif(lang) } else { cjk_sans(lang) },
        Math => &["noto sans math", "cambria math", "stix two math", "dejavu sans", "freeserif"],
        Arrows | Dingbats | MiscSymbols | Geometric | BoxDrawing => &["dejavu sans", "noto sans symbols2", "noto sans symbols", "segoe ui symbol", "freeserif"],
        Emoji => &["noto sans symbols2", "noto sans symbols", "segoe ui emoji", "dejavu sans"],
        Currency | Letterlike | Punctuation => &["dejavu sans", "noto sans", "freesans"],
    }
}

/// Sans-serif East Asian fonts in order of preference for a language.
fn cjk_sans(lang: CjkLang) -> &'static [&'static str] {
    match lang {
        CjkLang::Ja => CJK_SANS,
        CjkLang::ZhHans => &[
            "noto sans cjk sc", "noto sans sc", "source han sans sc", "source han sans cn", "microsoft yahei", "微软雅黑", "pingfang sc", "dengxian", "等线", "wenquanyi micro hei",
            "wenquanyi zen hei", "droid sans fallback", "noto sans cjk jp", "unifont",
        ],
        CjkLang::ZhHant => &[
            "noto sans cjk tc", "noto sans tc", "noto sans cjk hk", "source han sans tc", "source han sans tw", "microsoft jhenghei", "微軟正黑體", "pingfang tc",
            "noto sans cjk sc", "wenquanyi zen hei", "droid sans fallback", "noto sans cjk jp", "unifont",
        ],
        CjkLang::Ko => &[
            "noto sans cjk kr", "noto sans kr", "source han sans kr", "source han sans k", "malgun gothic", "맑은 고딕", "nanumgothic", "나눔고딕", "apple sd gothic neo", "gulim",
            "wenquanyi zen hei", "noto sans cjk jp", "unifont",
        ],
    }
}

/// Serif (Mincho / Song / Myeongjo) East Asian fonts in order of preference for a language.
fn cjk_serif(lang: CjkLang) -> &'static [&'static str] {
    match lang {
        CjkLang::Ja => CJK_SERIF,
        CjkLang::ZhHans => &["noto serif cjk sc", "noto serif sc", "source han serif sc", "source han serif cn", "simsun", "宋体", "songti sc", "ar pl uming cn", "noto sans cjk sc", "wenquanyi zen hei"],
        CjkLang::ZhHant => &["noto serif cjk tc", "noto serif tc", "source han serif tc", "pmingliu", "新細明體", "mingliu", "ar pl uming tw", "noto sans cjk tc", "wenquanyi zen hei"],
        CjkLang::Ko => &["noto serif cjk kr", "noto serif kr", "source han serif kr", "batang", "바탕", "nanummyeongjo", "noto sans cjk kr"],
    }
}

const LATIN_SANS: &[&str] = &["liberation sans", "arimo", "arial", "helvetica neue", "helvetica", "dejavu sans", "noto sans", "freesans", "inter"];
const LATIN_SERIF: &[&str] = &["liberation serif", "tinos", "times new roman", "times", "dejavu serif", "noto serif", "freeserif"];
const LATIN_MONO: &[&str] = &["liberation mono", "cousine", "courier new", "dejavu sans mono", "noto sans mono", "freemono", "menlo", "consolas"];
const CJK_SANS: &[&str] = &[
    "noto sans cjk jp",
    "noto sans jp",
    "source han sans jp",
    "source han sans",
    "源ノ角ゴシック",
    "ipaexgothic",
    "ipaexゴシック",
    "ipagothic",
    "ipaゴシック",
    "ipapgothic",
    "ipa pゴシック",
    "takaogothic",
    "vl gothic",
    "vl ゴシック",
    "m+ 1p",
    "biz udgothic",
    "yu gothic",
    "游ゴシック",
    "meiryo",
    "メイリオ",
    "hiragino sans",
    "hiragino kaku gothic pron",
    "ヒラギノ角ゴ pron",
    "ms gothic",
    "ms ゴシック",
    "noto sans cjk sc",
    "noto sans cjk tc",
    "noto sans cjk kr",
    "microsoft yahei",
    "pingfang sc",
    "malgun gothic",
    "wenquanyi zen hei",
    "wenquanyi micro hei",
    "droid sans fallback",
    "unifont-jp",
    "unifont",
];
const CJK_SERIF: &[&str] = &[
    "noto serif cjk jp",
    "noto serif jp",
    "source han serif jp",
    "source han serif",
    "源ノ明朝",
    "ipaexmincho",
    "ipaex明朝",
    "ipamincho",
    "ipa明朝",
    "ipapmincho",
    "yu mincho",
    "游明朝",
    "hiragino mincho pron",
    "ヒラギノ明朝 pron",
    "ms mincho",
    "ms 明朝",
    "biz udmincho",
    "takaomincho",
    "noto serif cjk sc",
    "simsun",
    "songti sc",
    "batang",
];
const LAST_RESORT: &[&str] = &["dejavu sans", "noto sans symbols", "noto sans symbols2", "noto sans math", "segoe ui symbol", "apple symbols", "freesans", "freeserif", "unifont"];

/// Substitutes for well-known Office fonts that are usually not installed on servers.
/// Metric-compatible replacements come first so line breaks stay as close as possible.
fn substitutes(norm: &str) -> &'static [&'static str] {
    const GOTHIC: &[&str] = &[
        "noto sans cjk jp",
        "noto sans jp",
        "source han sans jp",
        "ipaexgothic",
        "ipaexゴシック",
        "ipagothic",
        "ipaゴシック",
        "takaogothic",
        "vl gothic",
        "yu gothic",
        "meiryo",
        "ms gothic",
        "hiragino sans",
    ];
    const PGOTHIC: &[&str] = &[
        "noto sans cjk jp",
        "noto sans jp",
        "source han sans jp",
        "ipaexgothic",
        "ipaexゴシック",
        "ipapgothic",
        "ipa pゴシック",
        "ipagothic",
        "ipaゴシック",
        "takaopgothic",
        "vl pgothic",
        "yu gothic",
        "meiryo",
        "hiragino sans",
    ];
    const MINCHO: &[&str] = &[
        "noto serif cjk jp",
        "noto serif jp",
        "source han serif jp",
        "ipaexmincho",
        "ipaex明朝",
        "ipamincho",
        "ipa明朝",
        "takaomincho",
        "yu mincho",
        "ms mincho",
        "hiragino mincho pron",
    ];
    const SC: &[&str] = &["noto sans cjk sc", "noto sans sc", "source han sans sc", "wenquanyi zen hei", "wenquanyi micro hei", "microsoft yahei", "pingfang sc"];
    const SC_SERIF: &[&str] = &["noto serif cjk sc", "noto serif sc", "source han serif sc", "simsun", "songti sc", "noto sans cjk sc", "wenquanyi zen hei"];
    const TC: &[&str] = &["noto sans cjk tc", "noto sans tc", "microsoft jhenghei", "pingfang tc", "noto sans cjk sc", "wenquanyi zen hei"];
    const KR: &[&str] = &["noto sans cjk kr", "noto sans kr", "malgun gothic", "nanumgothic", "apple sd gothic neo"];
    const KR_SERIF: &[&str] = &["noto serif cjk kr", "noto serif kr", "nanummyeongjo", "batang", "noto sans cjk kr"];
    match norm {
        "calibri" | "calibri light" | "aptos" | "aptos narrow" | "aptos display" | "segoe ui" | "candara" | "corbel" => &["carlito", "liberation sans", "arimo", "arial", "helvetica"],
        "cambria" | "cambria math" | "constantia" => &["caladea", "liberation serif", "tinos", "times new roman"],
        "arial" | "helvetica" | "helvetica neue" | "arial unicode ms" | "arial black" | "tahoma" | "verdana" | "trebuchet ms" | "gill sans mt" | "franklin gothic medium" | "century gothic"
        | "lucida sans unicode" | "microsoft sans serif" | "sans-serif" => &["liberation sans", "arimo", "arial", "helvetica", "dejavu sans"],
        "arial narrow" => &["liberation sans narrow", "liberation sans", "arimo"],
        "times new roman" | "times" | "book antiqua" | "palatino linotype" | "garamond" | "georgia" | "century" | "century schoolbook" | "bookman old style" | "serif" => {
            &["liberation serif", "tinos", "times new roman", "dejavu serif"]
        }
        "courier new" | "courier" | "consolas" | "lucida console" | "monospace" => &["liberation mono", "cousine", "courier new", "dejavu sans mono"],
        "symbol" => &["opensymbol", "symbola", "dejavu sans"],
        "wingdings" | "wingdings 2" | "wingdings 3" | "webdings" => &["opensymbol", "dejavu sans"],
        // Japanese gothic (sans) families
        "ms gothic" | "ms ゴシック" | "ms ui gothic" | "meiryo" | "メイリオ" | "meiryo ui" | "yu gothic" | "游ゴシック" | "yu gothic ui" | "yu gothic light" | "游ゴシック light"
        | "yu gothic medium" | "游ゴシック medium" | "hiragino sans" | "hiragino kaku gothic pro" | "hiragino kaku gothic pron" | "ヒラギノ角ゴ pro w3" | "ヒラギノ角ゴ pron w3"
        | "biz udgothic" | "biz udゴシック" | "hg丸ｺﾞｼｯｸm-pro" | "hg丸ゴシックm-pro" | "hgｺﾞｼｯｸm" | "hgｺﾞｼｯｸe" | "hgゴシックm" | "hgゴシックe" | "hgs創英角ｺﾞｼｯｸub" | "hgp創英角ｺﾞｼｯｸub"
        | "hg創英角ｺﾞｼｯｸub" | "osaka" | "noto sans cjk jp" | "noto sans jp" | "source han sans jp" | "ipagothic" | "ipaゴシック" | "ipaexgothic" | "ipaexゴシック" | "takaogothic" | "vl gothic" => GOTHIC,
        "ms pgothic" | "ms pゴシック" | "biz udpgothic" | "biz udpゴシック" | "ipapgothic" | "ipa pゴシック" | "hgpｺﾞｼｯｸm" | "hgpｺﾞｼｯｸe" | "hgsｺﾞｼｯｸm" | "hgsｺﾞｼｯｸe" => PGOTHIC,
        // Japanese mincho (serif) families
        "ms mincho" | "ms 明朝" | "ms pmincho" | "ms p明朝" | "yu mincho" | "游明朝" | "yu mincho light" | "yu mincho demibold" | "游明朝 light" | "游明朝 demibold" | "hiragino mincho pro"
        | "hiragino mincho pron" | "ヒラギノ明朝 pro w3" | "ヒラギノ明朝 pron w3" | "biz udmincho" | "biz ud明朝" | "biz udpmincho" | "biz udp明朝" | "hg明朝b" | "hg明朝e" | "hgs明朝e" | "hgp明朝e"
        | "hgp明朝b" | "hgs明朝b" | "hg正楷書体-pro" | "hg教科書体" | "hg行書体" | "noto serif cjk jp" | "noto serif jp" | "source han serif jp" | "ipamincho" | "ipa明朝" | "ipaexmincho" | "ipaex明朝"
        | "ipapmincho" | "ipa p明朝" | "takaomincho" => MINCHO,
        // Chinese / Korean
        "microsoft yahei" | "微软雅黑" | "simhei" | "黑体" | "dengxian" | "等线" | "dengxian light" | "pingfang sc" | "noto sans cjk sc" | "noto sans sc" => SC,
        "simsun" | "宋体" | "nsimsun" | "新宋体" | "fangsong" | "仿宋" | "kaiti" | "楷体" | "songti sc" | "noto serif cjk sc" => SC_SERIF,
        "microsoft jhenghei" | "微軟正黑體" | "pmingliu" | "新細明體" | "mingliu" | "細明體" | "pingfang tc" | "noto sans cjk tc" => TC,
        "malgun gothic" | "맑은 고딕" | "gulim" | "굴림" | "dotum" | "돋움" | "noto sans cjk kr" | "noto sans kr" => KR,
        "batang" | "바탕" | "gungsuh" | "궁서" | "noto serif cjk kr" => KR_SERIF,
        _ => {
            // Unknown family: guess from the name.
            if norm.contains("明朝") || norm.contains("mincho") {
                MINCHO
            } else if norm.contains("ゴシック") || norm.contains("ｺﾞｼｯｸ") || norm.contains("gothic") && norm.chars().any(|c| c as u32 > 0x2E80) {
                GOTHIC
            } else {
                &[]
            }
        }
    }
}

/// A face as used in one document, with the synthetic styles to apply when drawing it.
#[derive(Clone)]
pub struct FaceSlot {
    pub face: Arc<LoadedFace>,
    pub synth_bold: bool,
    pub synth_italic: bool,
}

/// Per-conversion font state: interned family names, resolved font chains and the per-character
/// fallback cache. Not shared between threads, so the text-measuring hot path needs no locking.
pub struct FontCtx {
    sys: Arc<FontSystem>,
    names: Vec<String>,
    name_ids: FxHashMap<String, u16>,
    cache: FxHashMap<u64, u32>,
    resolved: Vec<Arc<ResolvedFont>>,
    /// For every resolved chain: its faces as indices into `faces`, plus (bold, italic, role).
    chains: Vec<(Vec<u32>, bool, bool, FontRole)>,
    last: Option<(u64, u32)>,
    /// All faces used by this document (index = "slot").
    faces: Vec<FaceSlot>,
    face_index: FxHashMap<(u16, bool, bool), u32>,
    /// Fallback result per (character, chain): slot or `u32::MAX` for "no font has it".
    fallback: FxHashMap<(char, u32), u32>,
    cjk: CjkLang,
    /// Scratch buffers recycled by the paragraph layout.
    pub(crate) scratch_items: Vec<crate::text::Item>,
    pub(crate) scratch_lines: crate::text::LineScratch,
}

impl FontCtx {
    pub fn new(sys: Arc<FontSystem>) -> FontCtx {
        FontCtx {
            sys,
            names: vec![String::new()],
            name_ids: FxHashMap::default(),
            cache: FxHashMap::default(),
            resolved: Vec::new(),
            chains: Vec::new(),
            last: None,
            faces: Vec::new(),
            face_index: FxHashMap::default(),
            fallback: FxHashMap::default(),
            cjk: CjkLang::Ja,
            scratch_items: Vec::new(),
            scratch_lines: Default::default(),
        }
    }

    /// Language used to choose glyph styles for Han characters (Japanese by default).
    pub fn set_cjk_lang(&mut self, lang: CjkLang) {
        if lang != self.cjk {
            self.cjk = lang;
            self.cache.clear();
            self.last = None;
            self.fallback.clear();
        }
    }

    pub fn cjk_lang(&self) -> CjkLang {
        self.cjk
    }

    pub fn system(&self) -> &Arc<FontSystem> {
        &self.sys
    }

    /// Intern a font family name. Empty names map to `FamilyId(0)` ("unspecified").
    pub fn family(&mut self, name: &str) -> FamilyId {
        let name = name.trim();
        if name.is_empty() {
            return FamilyId(0);
        }
        if let Some(&id) = self.name_ids.get(name) {
            return FamilyId(id);
        }
        if self.names.len() >= u16::MAX as usize {
            return FamilyId(0);
        }
        let id = self.names.len() as u16;
        self.names.push(name.to_string());
        self.name_ids.insert(name.to_string(), id);
        FamilyId(id)
    }

    pub fn family_name(&self, id: FamilyId) -> &str {
        self.names.get(id.0 as usize).map(|s| s.as_str()).unwrap_or("")
    }

    fn slot_of(&mut self, face: &Arc<LoadedFace>, sb: bool, si: bool) -> u32 {
        if let Some(&i) = self.face_index.get(&(face.id, sb, si)) {
            return i;
        }
        self.faces.push(FaceSlot { face: face.clone(), synth_bold: sb, synth_italic: si });
        let i = (self.faces.len() - 1) as u32;
        self.face_index.insert((face.id, sb, si), i);
        i
    }

    /// Resolve the font chain for a spec (cached) and return its index.
    #[inline]
    pub fn resolve_idx(&mut self, spec: &FontSpec) -> u32 {
        let key = (spec.latin.0 as u64) | ((spec.ea.0 as u64) << 16) | ((spec.cs.0 as u64) << 32) | ((spec.role as u64) << 48) | ((spec.bold as u64) << 50) | ((spec.italic as u64) << 51);
        if let Some((k, i)) = self.last {
            if k == key {
                return i;
            }
        }
        let idx = match self.cache.get(&key) {
            Some(&i) => i,
            None => {
                let r = self.sys.resolve(
                    &self.names[spec.latin.0 as usize],
                    &self.names[spec.ea.0 as usize],
                    &self.names[spec.cs.0 as usize],
                    spec.role,
                    spec.bold,
                    spec.italic,
                    self.cjk,
                );
                let slots: Vec<u32> = (0..r.faces.len()).map(|i| self.slot_of(&r.faces[i].clone(), r.synth_bold[i], r.synth_italic[i])).collect();
                let role = if spec.latin.0 != 0 { classify_font_role(&self.names[spec.latin.0 as usize]) } else { spec.role };
                self.resolved.push(Arc::new(r));
                self.chains.push((slots, spec.bold, spec.italic, role));
                let i = (self.resolved.len() - 1) as u32;
                self.cache.insert(key, i);
                i
            }
        };
        self.last = Some((key, idx));
        idx
    }

    /// Resolve the font chain for a spec (cached).
    #[inline]
    pub fn resolve(&mut self, spec: &FontSpec) -> Arc<ResolvedFont> {
        let i = self.resolve_idx(spec);
        self.resolved[i as usize].clone()
    }

    /// Slot of the first face of a resolved chain.
    #[inline]
    pub fn chain_first_slot(&self, chain: u32) -> Option<u32> {
        self.chains.get(chain as usize).and_then(|c| c.0.first()).copied()
    }

    /// First face of a resolved chain.
    pub fn chain_first(&self, chain: u32) -> Option<Arc<LoadedFace>> {
        self.chains.get(chain as usize).and_then(|c| c.0.first()).map(|&s| self.faces[s as usize].face.clone())
    }

    /// Face slot table of this document.
    #[inline]
    pub fn slot(&self, slot: u32) -> &FaceSlot {
        &self.faces[slot as usize]
    }

    /// Glyph for a character: `(slot, glyph id, advance in font units)`. Searches the chain of
    /// `chain` first, then a script-specific fallback font. Glyph id 0 = nothing can show it.
    #[inline]
    pub fn glyph(&mut self, chain: u32, ch: char) -> (u32, u16, u16) {
        let (s, g, a, _) = self.glyph_ex(chain, ch);
        (s, g, a)
    }

    /// Like [`FontCtx::glyph`], also telling whether the face is a script fallback (a font the
    /// document did not ask for).
    #[inline]
    pub fn glyph_ex(&mut self, chain: u32, ch: char) -> (u32, u16, u16, bool) {
        let slots = &self.chains[chain as usize].0;
        for &s in slots {
            let (g, a) = self.faces[s as usize].face.glyph(ch);
            if g != 0 {
                return (s, g, a, false);
            }
        }
        let (s, g, a) = self.glyph_fallback(chain, ch);
        (s, g, a, true)
    }

    /// Largest line height (in em) a fallback font may impose on a line of this chain: script
    /// fallbacks such as Noto Sans Arabic (2.1 em) would otherwise double the line spacing of a
    /// document written for Arial or Times New Roman (1.15 em).
    pub fn fallback_line_cap(&self, chain: u32) -> f32 {
        let primary = self.chain_first_slot(chain).map(|s| self.faces[s as usize].face.line_height).unwrap_or(1.2);
        (primary * 1.1).max(1.2)
    }

    #[cold]
    fn glyph_fallback(&mut self, chain: u32, ch: char) -> (u32, u16, u16) {
        let first = self.chains[chain as usize].0.first().copied();
        let notdef = |ctx: &FontCtx| match first {
            Some(s) => (s, 0u16, ctx.faces[s as usize].face.advance(0)),
            None => (0, 0, 0),
        };
        if ch.is_whitespace() || (ch as u32) < 0x20 {
            return notdef(self);
        }
        let slot = match self.fallback.get(&(ch, chain)) {
            Some(&s) => s,
            None => {
                let (_, bold, italic, role) = self.chains[chain as usize];
                let s = match self.sys.fallback_for(ch, bold, italic, role, self.cjk) {
                    Some((f, sb, si)) => self.slot_of(&f, sb, si),
                    None => u32::MAX,
                };
                self.fallback.insert((ch, chain), s);
                s
            }
        };
        if slot == u32::MAX || self.faces.is_empty() {
            return notdef(self);
        }
        let (g, a) = self.faces[slot as usize].face.glyph(ch);
        (slot, g, a)
    }

    /// Advance width of `text` in points (per-character font fallback applied, no shaping).
    pub fn measure(&mut self, text: &str, spec: &FontSpec) -> f32 {
        let chain = self.resolve_idx(spec);
        let size = crate::text::effective_size(spec);
        let mut w = 0.0f32;
        for ch in text.chars() {
            if crate::text::is_ignorable(ch) || crate::script::is_mark(ch) {
                continue;
            }
            let (slot, _, adv) = self.glyph(chain, crate::text::map_char(ch));
            if let Some(f) = self.faces.get(slot as usize) {
                w += adv as f32 / f.face.upem * size;
            }
        }
        w
    }

    /// (ascent, descent, natural line height) in points for the primary face of a spec.
    pub fn line_metrics(&mut self, spec: &FontSpec) -> (f32, f32, f32) {
        let rf = self.resolve(spec);
        match rf.faces.first() {
            Some(f) => (f.ascent * spec.size, f.descent * spec.size, f.line_height * spec.size),
            None => (0.88 * spec.size, 0.12 * spec.size, 1.2 * spec.size),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_embeddable_os2_fstype_bits;

    #[test]
    fn os2_fstype_governance() {
        assert!(is_embeddable_os2_fstype_bits(0x0000), "installable");
        assert!(is_embeddable_os2_fstype_bits(0x0004), "preview & print");
        assert!(is_embeddable_os2_fstype_bits(0x0008), "editable");
        assert!(is_embeddable_os2_fstype_bits(0x0006), "OpenType v3 least-restrictive 0x0002|0x0004");
        assert!(!is_embeddable_os2_fstype_bits(0x0002), "restricted license embedding must be blocked");
        assert!(!is_embeddable_os2_fstype_bits(0x0100), "no-subsetting must be blocked");
        assert!(!is_embeddable_os2_fstype_bits(0x0200), "bitmap-only must be blocked");
    }
}
