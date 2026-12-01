//! Minimal read-only ZIP reader for OOXML packages.
//!
//! Only what Office files need: stored + deflate entries located through the central
//! directory (ZIP64 included). Entries are inflated on demand, straight from the input
//! buffer, so nothing is ever written to disk.

use rustc_hash::FxHashMap;

use crate::Error;

struct Entry {
    method: u16,
    comp_size: u64,
    size: u64,
    header_offset: u64,
}

pub struct Zip<'a> {
    data: &'a [u8],
    entries: Vec<Entry>,
    names: Vec<String>,
    index: FxHashMap<String, usize>,
    /// Upper bound for a single inflated entry (zip-bomb guard).
    max_entry_size: u64,
    budget: std::cell::Cell<u64>,
}

fn u16le(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn u32le(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn u64le(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

impl<'a> Zip<'a> {
    pub fn open(data: &'a [u8]) -> Result<Zip<'a>, Error> {
        Self::open_with_limits(data, 1 << 30, 4 << 30)
    }

    /// `max_entry_size`: largest allowed inflated entry; `max_total`: budget for all inflated data.
    pub fn open_with_limits(data: &'a [u8], max_entry_size: u64, max_total: u64) -> Result<Zip<'a>, Error> {
        let bad = || Error::NotOffice("not a ZIP archive (legacy .doc/.xls/.ppt files are not supported)".into());
        if data.len() < 22 || &data[0..2] != b"PK" {
            return Err(bad());
        }
        // Locate the End Of Central Directory record (it may be followed by a comment).
        let mut eocd = None;
        let lo = data.len().saturating_sub(22 + 65535);
        let mut i = data.len() - 22;
        loop {
            if data[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
                eocd = Some(i);
                break;
            }
            if i == lo {
                break;
            }
            i -= 1;
        }
        let eocd = eocd.ok_or_else(bad)?;
        let mut count = u16le(data, eocd + 10) as u64;
        let mut cd_offset = u32le(data, eocd + 16) as u64;
        // ZIP64: locator sits right before the EOCD.
        if (count == 0xFFFF || cd_offset == 0xFFFF_FFFF) && eocd >= 20 && data[eocd - 20..eocd - 16] == [0x50, 0x4b, 0x06, 0x07] {
            let z64 = u64le(data, eocd - 20 + 8) as usize;
            if z64 + 56 <= data.len() && data[z64..z64 + 4] == [0x50, 0x4b, 0x06, 0x06] {
                count = u64le(data, z64 + 32);
                cd_offset = u64le(data, z64 + 48);
            }
        }
        let mut entries = Vec::with_capacity(count.min(4096) as usize);
        let mut names = Vec::with_capacity(count.min(4096) as usize);
        let mut index = FxHashMap::default();
        let mut p = cd_offset as usize;
        for _ in 0..count {
            if p + 46 > data.len() || data[p..p + 4] != [0x50, 0x4b, 0x01, 0x02] {
                break;
            }
            let method = u16le(data, p + 10);
            let mut comp_size = u32le(data, p + 20) as u64;
            let mut size = u32le(data, p + 24) as u64;
            let name_len = u16le(data, p + 28) as usize;
            let extra_len = u16le(data, p + 30) as usize;
            let comment_len = u16le(data, p + 32) as usize;
            let mut header_offset = u32le(data, p + 42) as u64;
            if p + 46 + name_len + extra_len > data.len() {
                break;
            }
            let name = String::from_utf8_lossy(&data[p + 46..p + 46 + name_len]).replace('\\', "/");
            // ZIP64 extended information.
            let extra = &data[p + 46 + name_len..p + 46 + name_len + extra_len];
            let mut e = 0;
            while e + 4 <= extra.len() {
                let id = u16le(extra, e);
                let len = u16le(extra, e + 2) as usize;
                if id == 1 {
                    let mut q = e + 4;
                    let end = (e + 4 + len).min(extra.len());
                    if size == 0xFFFF_FFFF && q + 8 <= end {
                        size = u64le(extra, q);
                        q += 8;
                    }
                    if comp_size == 0xFFFF_FFFF && q + 8 <= end {
                        comp_size = u64le(extra, q);
                        q += 8;
                    }
                    if header_offset == 0xFFFF_FFFF && q + 8 <= end {
                        header_offset = u64le(extra, q);
                    }
                }
                e += 4 + len;
            }
            let name = name.trim_start_matches('/').to_string();
            index.insert(name.clone(), entries.len());
            names.push(name);
            entries.push(Entry { method, comp_size, size, header_offset });
            p += 46 + name_len + extra_len + comment_len;
        }
        if entries.is_empty() {
            return Err(bad());
        }
        Ok(Zip { data, entries, names, index, max_entry_size, budget: std::cell::Cell::new(max_total) })
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(|s| s.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.find(name).is_some()
    }

    fn find(&self, name: &str) -> Option<usize> {
        let name = name.trim_start_matches('/');
        if let Some(&i) = self.index.get(name) {
            return Some(i);
        }
        // Part names are case-insensitive in OPC; fall back to a linear scan.
        self.names.iter().position(|n| n.eq_ignore_ascii_case(name))
    }

    /// Uncompressed size of an entry, if present.
    pub fn size_of(&self, name: &str) -> Option<u64> {
        self.find(name).map(|i| self.entries[i].size)
    }

    /// Read (and inflate) an entry. Returns `None` when the entry does not exist or is corrupt.
    pub fn read(&self, name: &str) -> Option<Vec<u8>> {
        let e = &self.entries[self.find(name)?];
        let d = self.data;
        let h = e.header_offset as usize;
        if h + 30 > d.len() || d[h..h + 4] != [0x50, 0x4b, 0x03, 0x04] {
            return None;
        }
        let start = h + 30 + u16le(d, h + 26) as usize + u16le(d, h + 28) as usize;
        let end = start.checked_add(e.comp_size as usize)?;
        if end > d.len() || e.size > self.max_entry_size {
            return None;
        }
        let raw = &d[start..end];
        let out = match e.method {
            0 => raw.to_vec(),
            8 => {
                let limit = self.max_entry_size.min(self.budget.get()).min(usize::MAX as u64) as usize;
                crate::flate::inflate_raw(raw, e.size.min(usize::MAX as u64) as usize, limit)?
            }
            _ => return None,
        };
        self.budget.set(self.budget.get().saturating_sub(out.len() as u64));
        Some(out)
    }

    /// Read an entry as UTF-8 text (handles BOMs and UTF-16 encoded parts).
    pub fn read_text(&self, name: &str) -> Option<String> {
        let raw = self.read(name)?;
        Some(decode_xml(raw))
    }
}

/// Decode an XML part to a `String`, handling UTF-8/UTF-16 byte order marks.
pub fn decode_xml(raw: Vec<u8>) -> String {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&raw[3..]).into_owned();
    }
    if raw.starts_with(&[0xFF, 0xFE]) || raw.starts_with(&[0xFE, 0xFF]) {
        let le = raw[0] == 0xFF;
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        let s = String::from_utf16_lossy(&units);
        // roxmltree rejects a mismatching encoding declaration only if present; strip it.
        return s.replacen("encoding=\"UTF-16\"", "", 1).replacen("encoding=\"utf-16\"", "", 1);
    }
    match String::from_utf8(raw) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Resolve a relationship target against the part that owns the `.rels` file.
///
/// `base_part` is e.g. `ppt/slides/slide1.xml`; `target` e.g. `../media/image1.png`.
pub fn resolve_target(base_part: &str, target: &str) -> String {
    if let Some(abs) = target.strip_prefix('/') {
        return abs.to_string();
    }
    let mut parts: Vec<&str> = base_part.split('/').collect();
    parts.pop();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Path of the relationships part belonging to `part` (`a/b.xml` -> `a/_rels/b.xml.rels`).
pub fn rels_path(part: &str) -> String {
    match part.rfind('/') {
        Some(i) => format!("{}/_rels/{}.rels", &part[..i], &part[i + 1..]),
        None => format!("_rels/{}.rels", part),
    }
}
