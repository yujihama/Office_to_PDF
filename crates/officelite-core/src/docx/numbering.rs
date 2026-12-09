//! List numbering (`numbering.xml`): level definitions, counters and number formats.

use roxmltree::Node;
use rustc_hash::FxHashMap;

use super::props::{parse_ppr, parse_rpr, PProps, RProps};
use crate::fonts::FontCtx;
use crate::ooxml::{attr, attr_f64, child, children, parse_xml, Theme};

#[derive(Clone, Default, Debug)]
pub struct Level {
    pub fmt: String,
    pub text: String,
    pub start: i32,
    pub ppr: PProps,
    pub rpr: RProps,
    /// The marker is drawn with a symbol font (Symbol / Wingdings) that must be mapped to Unicode.
    pub symbol_font: Option<String>,
    pub pstyle: Option<String>,
    pub legal: bool,
    /// What follows the marker: 0 = tab, 1 = space, 2 = nothing.
    pub suff: u8,
}

struct NumInst {
    abs: u32,
    overrides: Vec<(usize, Option<i32>, Option<Level>)>,
}

#[derive(Default, Clone, Copy)]
struct Counter {
    vals: [i32; 9],
    used: [bool; 9],
}

#[derive(Default)]
pub struct Numbering {
    abstracts: FxHashMap<u32, Vec<Option<Level>>>,
    nums: FxHashMap<u32, NumInst>,
    counters: FxHashMap<u32, Counter>,
    restarted: FxHashMap<u32, bool>,
}

pub struct Marker {
    pub text: String,
    pub rpr: RProps,
    /// True when the level's font must not be used for the marker (symbol font mapped to Unicode).
    pub drop_font: bool,
}

fn parse_level(l: Node, ctx: &mut FontCtx, theme: &Theme) -> Level {
    let mut lv = Level { start: 1, fmt: "decimal".into(), ..Default::default() };
    if let Some(v) = child(l, "start").and_then(|n| attr_f64(n, "val")) {
        lv.start = v as i32;
    }
    if let Some(v) = child(l, "numFmt").and_then(|n| attr(n, "val")) {
        lv.fmt = v.to_string();
    }
    if let Some(v) = child(l, "lvlText").and_then(|n| attr(n, "val")) {
        lv.text = v.to_string();
    }
    lv.pstyle = child(l, "pStyle").and_then(|n| attr(n, "val")).map(|s| s.to_string());
    lv.legal = child(l, "isLgl").is_some();
    lv.suff = match child(l, "suff").and_then(|n| attr(n, "val")) {
        Some("space") => 1,
        Some("nothing") => 2,
        _ => 0,
    };
    if let Some(p) = child(l, "pPr") {
        lv.ppr = parse_ppr(p, theme, 12.0, 10.5);
    }
    if let Some(r) = child(l, "rPr") {
        lv.rpr = parse_rpr(r, ctx, theme);
        if let Some(f) = child(r, "rFonts").and_then(|n| attr(n, "ascii").or_else(|| attr(n, "hAnsi"))) {
            let low = f.to_ascii_lowercase();
            if low == "symbol" || low.starts_with("wingdings") || low == "webdings" {
                lv.symbol_font = Some(low);
            }
        }
    }
    lv
}

impl Numbering {
    pub fn parse(xml: &str, ctx: &mut FontCtx, theme: &Theme) -> Numbering {
        let mut nb = Numbering::default();
        let Some(doc) = parse_xml(xml) else { return nb };
        let root = doc.root_element();
        let mut style_links: FxHashMap<String, u32> = FxHashMap::default();
        let mut num_style_links: Vec<(u32, String)> = Vec::new();
        for a in children(root, "abstractNum") {
            let Some(id) = attr_f64(a, "abstractNumId") else { continue };
            let id = id as u32;
            let mut levels: Vec<Option<Level>> = vec![None; 9];
            for l in children(a, "lvl") {
                let i = attr_f64(l, "ilvl").unwrap_or(0.0) as usize;
                if i < 9 {
                    levels[i] = Some(parse_level(l, ctx, theme));
                }
            }
            if let Some(v) = child(a, "styleLink").and_then(|n| attr(n, "val")) {
                style_links.insert(v.to_string(), id);
            }
            if let Some(v) = child(a, "numStyleLink").and_then(|n| attr(n, "val")) {
                num_style_links.push((id, v.to_string()));
            }
            nb.abstracts.insert(id, levels);
        }
        for (id, link) in num_style_links {
            if let Some(levels) = style_links.get(&link).and_then(|t| nb.abstracts.get(t)).cloned() {
                nb.abstracts.insert(id, levels);
            }
        }
        for n in children(root, "num") {
            let (Some(id), Some(abs)) = (attr_f64(n, "numId"), child(n, "abstractNumId").and_then(|a| attr_f64(a, "val"))) else { continue };
            let mut inst = NumInst { abs: abs as u32, overrides: Vec::new() };
            for o in children(n, "lvlOverride") {
                let i = attr_f64(o, "ilvl").unwrap_or(0.0) as usize;
                if i >= 9 {
                    continue;
                }
                let start = child(o, "startOverride").and_then(|s| attr_f64(s, "val")).map(|v| v as i32);
                let lvl = child(o, "lvl").map(|l| parse_level(l, ctx, theme));
                inst.overrides.push((i, start, lvl));
            }
            nb.nums.insert(id as u32, inst);
        }
        nb
    }

    pub fn level(&self, num_id: u32, ilvl: u32) -> Option<&Level> {
        let inst = self.nums.get(&num_id)?;
        let i = (ilvl as usize).min(8);
        if let Some((_, _, Some(l))) = inst.overrides.iter().find(|o| o.0 == i && o.2.is_some()) {
            return Some(l);
        }
        self.abstracts.get(&inst.abs)?.get(i)?.as_ref()
    }

    /// Level of a numbering definition that is bound to paragraph style `style_id`.
    pub fn ilvl_for_style(&self, num_id: u32, style_id: &str) -> Option<u32> {
        let inst = self.nums.get(&num_id)?;
        let levels = self.abstracts.get(&inst.abs)?;
        levels.iter().position(|l| l.as_ref().and_then(|l| l.pstyle.as_deref()) == Some(style_id)).map(|i| i as u32)
    }

    /// Advance the counter for a paragraph at (`num_id`, `ilvl`) and build its marker.
    pub fn next(&mut self, num_id: u32, ilvl: u32) -> Option<Marker> {
        let i = (ilvl as usize).min(8);
        let abs = self.nums.get(&num_id)?.abs;
        // A num instance with start overrides restarts the shared counter the first time it is used.
        if !self.restarted.contains_key(&num_id) {
            self.restarted.insert(num_id, true);
            let inst = &self.nums[&num_id];
            if inst.overrides.iter().any(|o| o.1.is_some()) {
                let mut c = self.counters.get(&abs).copied().unwrap_or_default();
                for (lvl, start, _) in &inst.overrides {
                    if let Some(s) = start {
                        c.vals[*lvl] = *s - 1;
                        c.used[*lvl] = true;
                        for k in lvl + 1..9 {
                            c.used[k] = false;
                        }
                    }
                }
                self.counters.insert(abs, c);
            }
        }
        let starts: Vec<i32> = (0..9).map(|k| self.level(num_id, k as u32).map(|l| l.start).unwrap_or(1)).collect();
        let c = self.counters.entry(abs).or_default();
        for k in 0..i {
            if !c.used[k] {
                c.vals[k] = starts[k];
                c.used[k] = true;
            }
        }
        if c.used[i] {
            c.vals[i] += 1;
        } else {
            c.vals[i] = starts[i];
            c.used[i] = true;
        }
        for k in i + 1..9 {
            c.used[k] = false;
        }
        let vals = c.vals;
        let lv = self.level(num_id, ilvl)?;
        if lv.fmt == "none" && lv.text.is_empty() {
            return Some(Marker { text: String::new(), rpr: lv.rpr, drop_font: false });
        }
        let mut text = String::new();
        let mut drop_font = false;
        if lv.fmt == "bullet" {
            for ch in lv.text.chars() {
                match map_symbol(lv.symbol_font.as_deref(), ch) {
                    Some(m) => {
                        text.push(m);
                        drop_font = true;
                    }
                    None => text.push(ch),
                }
            }
            if lv.symbol_font.is_some() {
                drop_font = true;
            }
        } else {
            let mut chars = lv.text.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '%' {
                    if let Some(d) = chars.peek().and_then(|d| d.to_digit(10)).filter(|d| *d >= 1) {
                        chars.next();
                        let k = (d - 1) as usize;
                        let fmt = if k == i {
                            lv.fmt.as_str()
                        } else if lv.legal {
                            "decimal"
                        } else {
                            self.level(num_id, k as u32).map(|l| l.fmt.as_str()).unwrap_or("decimal")
                        };
                        text.push_str(&format_number(vals[k.min(8)], fmt));
                        continue;
                    }
                }
                text.push(ch);
            }
        }
        Some(Marker { text, rpr: lv.rpr, drop_font })
    }
}

/// Map a character of a symbol font (Symbol / Wingdings, usually in the U+F0xx private-use range)
/// to a real Unicode character. `None` = keep the character as is.
pub fn map_symbol(font: Option<&str>, ch: char) -> Option<char> {
    let cp = ch as u32;
    let code = if (0xF000..=0xF0FF).contains(&cp) {
        cp - 0xF000
    } else if font.is_some() && cp < 0x100 {
        cp
    } else {
        return None;
    };
    let font = font.unwrap_or("symbol");
    let mapped = if font.starts_with("wingdings") {
        match code {
            0x6C | 0x9F => '●',
            0x6E => '■',
            0x6F | 0xA8 => '□',
            0x71 | 0x72 => '❑',
            0x75 => '◆',
            0x76 => '❖',
            0xA1 => '○',
            0xA7 => '▪',
            0xD8 => '➢',
            0xE0 => '→',
            0xE8 => '➔',
            0xF0 => '⇨',
            0xFC => '✓',
            0xFB => '✗',
            0xFE => '☑',
            0x46 => '☞',
            0xAB => '★',
            _ => '•',
        }
    } else {
        match code {
            0xB7 => '•',
            0x6F => '○',
            0xA7 => '▪',
            0xA8 => '♦',
            0xD8 => '➢',
            0x2D => '−',
            0xDE => '⇒',
            0xAE => '→',
            0xB1 => '±',
            0xB4 => '×',
            0xB0 => '°',
            0xD7 => '⋅',
            0xA3 => '≤',
            0xB3 => '≥',
            0xB9 => '≠',
            _ => '•',
        }
    };
    Some(mapped)
}

fn roman(mut n: i32, upper: bool) -> String {
    if n <= 0 || n >= 4000 {
        return n.to_string();
    }
    const T: [(i32, &str); 13] = [(1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"), (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i")];
    let mut s = String::new();
    for (v, r) in T {
        while n >= v {
            s.push_str(r);
            n -= v;
        }
    }
    if upper {
        s.to_uppercase()
    } else {
        s
    }
}

fn letters(n: i32, upper: bool) -> String {
    if n <= 0 {
        return n.to_string();
    }
    // Word repeats the letter: a..z, aa, bb, ...
    let idx = ((n - 1) % 26) as u8;
    let reps = ((n - 1) / 26 + 1) as usize;
    let ch = (if upper { b'A' } else { b'a' } + idx) as char;
    std::iter::repeat(ch).take(reps.min(8)).collect()
}

fn kanji_number(n: i32) -> String {
    if n <= 0 || n >= 10000 {
        return n.to_string();
    }
    const D: [&str; 10] = ["", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    let mut s = String::new();
    for (unit, name) in [(1000, "千"), (100, "百"), (10, "十")] {
        let d = (n / unit) % 10;
        if d > 0 {
            if d > 1 {
                s.push_str(D[d as usize]);
            }
            s.push_str(name);
        }
    }
    s.push_str(D[(n % 10) as usize]);
    s
}

fn from_table(n: i32, table: &str) -> String {
    let chars: Vec<char> = table.chars().collect();
    if n <= 0 {
        return n.to_string();
    }
    chars[((n - 1) as usize) % chars.len()].to_string()
}

/// Render a list counter in a WordprocessingML number format.
pub fn format_number(n: i32, fmt: &str) -> String {
    match fmt {
        "decimalZero" => format!("{:02}", n),
        "upperRoman" => roman(n, true),
        "lowerRoman" => roman(n, false),
        "upperLetter" => letters(n, true),
        "lowerLetter" => letters(n, false),
        "ordinal" => {
            let suffix = match (n % 10, n % 100) {
                (1, 11) | (2, 12) | (3, 13) => "th",
                (1, _) => "st",
                (2, _) => "nd",
                (3, _) => "rd",
                _ => "th",
            };
            format!("{}{}", n, suffix)
        }
        "decimalFullWidth" | "decimalFullWidth2" => n.to_string().chars().map(|c| char::from_u32(c as u32 - '0' as u32 + 0xFF10).unwrap_or(c)).collect(),
        "decimalEnclosedCircle" | "decimalEnclosedCircleChinese" => {
            if (1..=20).contains(&n) {
                char::from_u32(0x2460 + n as u32 - 1).unwrap().to_string()
            } else {
                n.to_string()
            }
        }
        "decimalEnclosedParen" => {
            if (1..=20).contains(&n) {
                char::from_u32(0x2474 + n as u32 - 1).unwrap().to_string()
            } else {
                format!("({})", n)
            }
        }
        "decimalEnclosedFullstop" => {
            if (1..=20).contains(&n) {
                char::from_u32(0x2488 + n as u32 - 1).unwrap().to_string()
            } else {
                format!("{}.", n)
            }
        }
        "aiueoFullWidth" => from_table(n, "アイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワヲン"),
        "aiueo" => from_table(n, "ｱｲｳｴｵｶｷｸｹｺｻｼｽｾｿﾀﾁﾂﾃﾄﾅﾆﾇﾈﾉﾊﾋﾌﾍﾎﾏﾐﾑﾒﾓﾔﾕﾖﾗﾘﾙﾚﾛﾜｦﾝ"),
        "irohaFullWidth" => from_table(n, "イロハニホヘトチリヌルヲワカヨタレソツネナラムウヰノオクヤマケフコエテアサキユメミシヱヒモセスン"),
        "iroha" => from_table(n, "ｲﾛﾊﾆﾎﾍﾄﾁﾘﾇﾙｦﾜｶﾖﾀﾚｿﾂﾈﾅﾗﾑｳﾉｵｸﾔﾏｹﾌｺｴﾃｱｻｷﾕﾒﾐｼﾋﾓｾｽﾝ"),
        "japaneseCounting" | "chineseCounting" | "chineseCountingThousand" | "taiwaneseCounting" | "taiwaneseCountingThousand" | "ideographTraditional" => kanji_number(n),
        "japaneseDigitalTenThousand" | "ideographDigital" | "taiwaneseDigital" => n
            .to_string()
            .chars()
            .map(|c| match c {
                '0' => '〇',
                '1' => '一',
                '2' => '二',
                '3' => '三',
                '4' => '四',
                '5' => '五',
                '6' => '六',
                '7' => '七',
                '8' => '八',
                '9' => '九',
                o => o,
            })
            .collect(),
        "none" => String::new(),
        _ => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formats() {
        assert_eq!(format_number(4, "lowerRoman"), "iv");
        assert_eq!(format_number(1994, "upperRoman"), "MCMXCIV");
        assert_eq!(format_number(1, "lowerLetter"), "a");
        assert_eq!(format_number(27, "upperLetter"), "AA");
        assert_eq!(format_number(3, "decimalEnclosedCircle"), "③");
        assert_eq!(format_number(12, "decimalFullWidth"), "１２");
        assert_eq!(format_number(23, "japaneseCounting"), "二十三");
        assert_eq!(format_number(110, "japaneseCounting"), "百十");
        assert_eq!(format_number(2, "aiueoFullWidth"), "イ");
        assert_eq!(format_number(21, "ordinal"), "21st");
        assert_eq!(format_number(12, "ordinal"), "12th");
        assert_eq!(format_number(7, "decimalZero"), "07");
    }

    #[test]
    fn symbol_mapping() {
        assert_eq!(map_symbol(Some("symbol"), '\u{F0B7}'), Some('•'));
        assert_eq!(map_symbol(Some("wingdings"), '\u{F0FC}'), Some('✓'));
        assert_eq!(map_symbol(None, 'o'), None);
    }
}
