//! Coarse Unicode script classification used for font fallback and for deciding which text
//! needs complex shaping. Deliberately table-light: a handful of range checks.

/// Script groups for which a fallback font may have to be searched.
/// The number is the bit position in a face's coverage mask.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum Bucket {
    Latin = 0,
    LatinExt,
    Vietnamese,
    Greek,
    Cyrillic,
    Armenian,
    Hebrew,
    Arabic,
    Syriac,
    Thaana,
    Devanagari,
    Bengali,
    Gurmukhi,
    Gujarati,
    Oriya,
    Tamil,
    Telugu,
    Kannada,
    Malayalam,
    Sinhala,
    Thai,
    Lao,
    Tibetan,
    Myanmar,
    Georgian,
    Hangul,
    Ethiopic,
    Khmer,
    Mongolian,
    Kana,
    Han,
    Bopomofo,
    CjkSymbols,
    Fullwidth,
    Arrows,
    Math,
    Dingbats,
    BoxDrawing,
    Geometric,
    MiscSymbols,
    Enclosed,
    Currency,
    Letterlike,
    Punctuation,
    Emoji,
}

/// One representative character per bucket, tested when a font is indexed.
pub const PROBES: [(Bucket, char); 45] = [
    (Bucket::Latin, 'A'),
    (Bucket::LatinExt, 'ł'),
    (Bucket::Vietnamese, 'ễ'),
    (Bucket::Greek, 'Ω'),
    (Bucket::Cyrillic, 'Ж'),
    (Bucket::Armenian, 'Ա'),
    (Bucket::Hebrew, 'א'),
    (Bucket::Arabic, 'ب'),
    (Bucket::Syriac, 'ܐ'),
    (Bucket::Thaana, 'ހ'),
    (Bucket::Devanagari, 'क'),
    (Bucket::Bengali, 'ক'),
    (Bucket::Gurmukhi, 'ਕ'),
    (Bucket::Gujarati, 'ક'),
    (Bucket::Oriya, 'କ'),
    (Bucket::Tamil, 'க'),
    (Bucket::Telugu, 'క'),
    (Bucket::Kannada, 'ಕ'),
    (Bucket::Malayalam, 'ക'),
    (Bucket::Sinhala, 'ක'),
    (Bucket::Thai, 'ก'),
    (Bucket::Lao, 'ກ'),
    (Bucket::Tibetan, 'ཀ'),
    (Bucket::Myanmar, 'က'),
    (Bucket::Georgian, 'ა'),
    (Bucket::Hangul, '한'),
    (Bucket::Ethiopic, 'አ'),
    (Bucket::Khmer, 'ក'),
    (Bucket::Mongolian, 'ᠠ'),
    (Bucket::Kana, 'あ'),
    (Bucket::Han, '中'),
    (Bucket::Bopomofo, 'ㄅ'),
    (Bucket::CjkSymbols, '、'),
    (Bucket::Fullwidth, 'Ａ'),
    (Bucket::Arrows, '→'),
    (Bucket::Math, '∑'),
    (Bucket::Dingbats, '✓'),
    (Bucket::BoxDrawing, '─'),
    (Bucket::Geometric, '■'),
    (Bucket::MiscSymbols, '☆'),
    (Bucket::Enclosed, '①'),
    (Bucket::Currency, '€'),
    (Bucket::Letterlike, '™'),
    (Bucket::Punctuation, '‐'),
    (Bucket::Emoji, '😀'),
];

/// Script bucket of a character (`None` for blocks without a dedicated bucket).
pub fn bucket(ch: char) -> Option<Bucket> {
    use Bucket::*;
    let cp = ch as u32;
    Some(match cp {
        0x0000..=0x00FF => Latin,
        0x0100..=0x024F | 0x1E00..=0x1E9F | 0x2C60..=0x2C7F | 0xA720..=0xA7FF => LatinExt,
        0x1EA0..=0x1EFF => Vietnamese,
        0x0250..=0x036F => LatinExt,
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Greek,
        0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => Cyrillic,
        0x0530..=0x058F => Armenian,
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => Hebrew,
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => Arabic,
        0x0700..=0x074F => Syriac,
        0x0780..=0x07BF => Thaana,
        0x0900..=0x097F | 0xA8E0..=0xA8FF => Devanagari,
        0x0980..=0x09FF => Bengali,
        0x0A00..=0x0A7F => Gurmukhi,
        0x0A80..=0x0AFF => Gujarati,
        0x0B00..=0x0B7F => Oriya,
        0x0B80..=0x0BFF => Tamil,
        0x0C00..=0x0C7F => Telugu,
        0x0C80..=0x0CFF => Kannada,
        0x0D00..=0x0D7F => Malayalam,
        0x0D80..=0x0DFF => Sinhala,
        0x0E00..=0x0E7F => Thai,
        0x0E80..=0x0EFF => Lao,
        0x0F00..=0x0FFF => Tibetan,
        0x1000..=0x109F | 0xAA60..=0xAA7F => Myanmar,
        0x10A0..=0x10FF | 0x2D00..=0x2D2F => Georgian,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => Hangul,
        0x1200..=0x139F | 0x2D80..=0x2DDF => Ethiopic,
        0x1780..=0x17FF | 0x19E0..=0x19FF => Khmer,
        0x1800..=0x18AF => Mongolian,
        0x2000..=0x206F | 0x2E00..=0x2E7F => Punctuation,
        0x20A0..=0x20CF => Currency,
        0x2100..=0x214F => Letterlike,
        0x2150..=0x218F | 0x2460..=0x24FF | 0x3200..=0x32FF => Enclosed,
        0x2190..=0x21FF | 0x27F0..=0x27FF | 0x2900..=0x297F | 0x2B00..=0x2BFF => Arrows,
        0x2200..=0x22FF | 0x2980..=0x2AFF | 0x27C0..=0x27EF => Math,
        0x2300..=0x23FF | 0x2600..=0x26FF => MiscSymbols,
        0x2500..=0x259F => BoxDrawing,
        0x25A0..=0x25FF => Geometric,
        0x2700..=0x27BF => Dingbats,
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => Kana,
        0x3100..=0x312F | 0x31A0..=0x31BF => Bopomofo,
        0x3000..=0x303F | 0x3300..=0x33FF | 0xFE30..=0xFE4F => CjkSymbols,
        0x2E80..=0x2FDF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF => Han,
        0xFF00..=0xFF65 | 0xFFA0..=0xFFEF => Fullwidth,
        0x1F000..=0x1FAFF => Emoji,
        _ => return None,
    })
}

/// Scripts whose correct rendering needs a shaping engine (contextual forms, reordering,
/// mark positioning) rather than a simple character -> glyph mapping.
#[inline]
pub fn needs_shaping(ch: char) -> bool {
    let cp = ch as u32;
    if cp < 0x0300 {
        return false;
    }
    matches!(cp,
        0x0300..=0x036F                 // combining diacritics
        | 0x0483..=0x0489
        | 0x0590..=0x08FF               // Hebrew, Arabic, Syriac, Thaana, N'Ko ...
        | 0x0900..=0x0DFF               // Indic scripts
        | 0x0E00..=0x0EFF               // Thai, Lao
        | 0x0F00..=0x109F               // Tibetan, Myanmar
        | 0x1100..=0x11FF               // conjoining Hangul jamo
        | 0x1780..=0x18AF               // Khmer, Mongolian
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF
        | 0x200C..=0x200D               // ZWNJ / ZWJ
        | 0xA8E0..=0xA8FF | 0xAA60..=0xAA7F
        | 0xFB1D..=0xFDFF | 0xFE20..=0xFE2F | 0xFE70..=0xFEFC
        | 0x10800..=0x10FFF | 0x11000..=0x11FFF | 0x1E800..=0x1EFFF)
}

/// Characters with a strong right-to-left direction (Hebrew, Arabic, Syriac, Thaana, N'Ko, ...).
#[inline]
pub fn is_rtl(ch: char) -> bool {
    let cp = ch as u32;
    cp >= 0x0590 && matches!(cp, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFC | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF | 0x202B | 0x202E | 0x200F | 0x2067)
}

/// Combining marks and joiners: they belong to the preceding base character (same font, same cluster).
#[inline]
pub fn is_mark(ch: char) -> bool {
    let cp = ch as u32;
    cp >= 0x0300
        && matches!(cp,
            0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
            | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8 | 0x06EA..=0x06ED
            | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E | 0x0EB1 | 0x0EB4..=0x0EBC | 0x0EC8..=0x0ECD
            | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200C..=0x200D | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F)
}

/// Preferred language for Han characters shared by Chinese, Japanese and Korean.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum CjkLang {
    #[default]
    Ja,
    ZhHans,
    ZhHant,
    Ko,
}

impl CjkLang {
    /// Parse a BCP-47 / POSIX language tag (`ja-JP`, `zh_CN.UTF-8`, `zh-Hant`, `ko` ...).
    pub fn from_tag(tag: &str) -> Option<CjkLang> {
        let t = tag.trim().to_ascii_lowercase().replace('_', "-");
        if t.starts_with("ja") {
            Some(CjkLang::Ja)
        } else if t.starts_with("ko") {
            Some(CjkLang::Ko)
        } else if t.starts_with("zh") {
            if t.contains("hant") || t.contains("-tw") || t.contains("-hk") || t.contains("-mo") {
                Some(CjkLang::ZhHant)
            } else {
                Some(CjkLang::ZhHans)
            }
        } else {
            None
        }
    }

    /// Guess from text: kana means Japanese, hangul Korean, Han characters alone Chinese.
    pub fn sniff(text: &str) -> Option<CjkLang> {
        let (mut han, mut seen) = (0usize, 0usize);
        for ch in text.chars() {
            let cp = ch as u32;
            if cp < 0x1100 {
                continue;
            }
            match cp {
                0x3040..=0x30FF | 0xFF66..=0xFF9F => return Some(CjkLang::Ja),
                0xAC00..=0xD7AF | 0x1100..=0x11FF | 0x3130..=0x318F => return Some(CjkLang::Ko),
                0x4E00..=0x9FFF => han += 1,
                _ => {}
            }
            seen += 1;
            if seen > 20_000 {
                break;
            }
        }
        if han >= 4 {
            Some(if Self::looks_traditional(text) { CjkLang::ZhHant } else { CjkLang::ZhHans })
        } else {
            None
        }
    }

    /// Han-only text: count characters that exist only in Traditional or only in Simplified form.
    fn looks_traditional(text: &str) -> bool {
        const TRAD: &str = "這們說國會為時學發對經進來個門開關見長東車馬語話機電頁業產務實點從後問題現與當應錄設體";
        const SIMP: &str = "这们说国会为时学发对经进来个门开关见长东车马语话机电页业产务实点从后问题现与当应录设体";
        let (mut t, mut s) = (0usize, 0usize);
        for ch in text.chars().take(50_000) {
            if (ch as u32) < 0x4E00 {
                continue;
            }
            if TRAD.contains(ch) && !SIMP.contains(ch) {
                t += 1;
            } else if SIMP.contains(ch) && !TRAD.contains(ch) {
                s += 1;
            }
        }
        t > s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_probes_agree() {
        for (b, ch) in PROBES {
            assert_eq!(bucket(ch), Some(b), "probe {:?} for {:?}", ch, b);
            assert!((b as u8) < 64);
        }
        assert_eq!(bucket('한'), Some(Bucket::Hangul));
        assert_eq!(bucket('ไ'), Some(Bucket::Thai));
        assert_eq!(bucket('ñ'), Some(Bucket::Latin));
    }

    #[test]
    fn shaping_and_direction_classes() {
        for ch in "Aé中あ한Жω€".chars() {
            assert!(!needs_shaping(ch), "{:?}", ch);
            assert!(!is_rtl(ch));
        }
        for ch in "بשकกம\u{0301}".chars() {
            assert!(needs_shaping(ch), "{:?}", ch);
        }
        assert!(is_rtl('ب') && is_rtl('ש') && !is_rtl('क'));
        assert!(is_mark('\u{0301}') && is_mark('\u{064E}') && is_mark('\u{0E34}') && !is_mark('a'));
    }

    #[test]
    fn language_tags_and_sniffing() {
        assert_eq!(CjkLang::from_tag("ja-JP"), Some(CjkLang::Ja));
        assert_eq!(CjkLang::from_tag("zh_CN.UTF-8"), Some(CjkLang::ZhHans));
        assert_eq!(CjkLang::from_tag("zh-TW"), Some(CjkLang::ZhHant));
        assert_eq!(CjkLang::from_tag("ko"), Some(CjkLang::Ko));
        assert_eq!(CjkLang::from_tag("en-US"), None);
        assert_eq!(CjkLang::sniff("報告書 これは日本語"), Some(CjkLang::Ja));
        assert_eq!(CjkLang::sniff("보고서 한국어"), Some(CjkLang::Ko));
        assert_eq!(CjkLang::sniff("这是一份中文报告"), Some(CjkLang::ZhHans));
        assert_eq!(CjkLang::sniff("這是一份繁體中文報告，用於檢查"), Some(CjkLang::ZhHant));
        assert_eq!(CjkLang::sniff("plain English"), None);
    }
}
