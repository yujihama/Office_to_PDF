//! Run / paragraph properties, borders and the style sheet (`styles.xml`).

use std::cell::RefCell;
use std::rc::Rc;

use roxmltree::Node;
use rustc_hash::FxHashMap;

use crate::fonts::FontCtx;
use crate::ir::{Color, FamilyId, FontSpec, HAlign, LineSpacing, VertAlign};
use crate::ooxml::{attr, attr_f64, child, children, elements, local, toggle, twips_to_pt, Theme};

/// Border line. `Unset` = not specified at this level, `Nil` = explicitly no border.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Bdr {
    #[default]
    Unset,
    Nil,
    Line { width: f32, color: Color, dashed: bool, double: bool, space: f32 },
}

impl Bdr {
    pub fn or(self, lower: Bdr) -> Bdr {
        if self == Bdr::Unset {
            lower
        } else {
            self
        }
    }
    pub fn width(self) -> f32 {
        match self {
            Bdr::Line { width, .. } => width,
            _ => 0.0,
        }
    }
    pub fn is_line(self) -> bool {
        matches!(self, Bdr::Line { .. })
    }
    /// The border that wins when two cells share an edge.
    pub fn stronger(self, other: Bdr) -> Bdr {
        if other.width() > self.width() {
            other
        } else if self.is_line() {
            self
        } else {
            other.or(self)
        }
    }
}

pub fn parse_border(n: Node, theme: &Theme) -> Bdr {
    let val = attr(n, "val").unwrap_or("single");
    if matches!(val, "nil" | "none") {
        return Bdr::Nil;
    }
    let sz = attr_f64(n, "sz").unwrap_or(4.0) as f32 / 8.0;
    let color = parse_color_attrs(n, "color", theme).flatten().unwrap_or(Color::BLACK);
    let double = matches!(val, "double" | "triple" | "thinThickSmallGap" | "thickThinSmallGap" | "thinThickMediumGap" | "thickThinMediumGap");
    let dashed = val.contains("dash") || val.contains("dot");
    let width = if double { (sz * 3.0).max(1.5) } else { sz.clamp(0.25, 12.0) };
    Bdr::Line { width, color, dashed, double, space: attr_f64(n, "space").unwrap_or(0.0) as f32 }
}

/// Parse `w:color`-like attributes: `val`/`fill` hex plus `themeColor`, `themeTint`, `themeShade`.
/// Returns `None` if absent, `Some(None)` for "auto".
pub fn parse_color_attrs(n: Node, name: &str, theme: &Theme) -> Option<Option<Color>> {
    let (theme_attr, tint_attr, shade_attr) = match name {
        "fill" => ("themeFill", "themeFillTint", "themeFillShade"),
        _ => ("themeColor", "themeTint", "themeShade"),
    };
    if let Some(key) = attr(n, theme_attr) {
        if let Some(mut c) = theme.color(key) {
            let hex = |a: &str| attr(n, a).and_then(|v| u8::from_str_radix(v, 16).ok()).map(|v| v as f32 / 255.0);
            if let Some(t) = hex(tint_attr) {
                c = Color::rgb(1.0 - (1.0 - c.r) * t, 1.0 - (1.0 - c.g) * t, 1.0 - (1.0 - c.b) * t);
            }
            if let Some(s) = hex(shade_attr) {
                c = Color::rgb(c.r * s, c.g * s, c.b * s);
            }
            return Some(Some(c));
        }
    }
    let v = attr(n, name)?;
    if v.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    Color::from_hex(v).map(Some)
}

/// `w:shd` -> fill colour (`Some(None)` = explicitly clear).
pub fn parse_shd(n: Node, theme: &Theme) -> Option<Option<Color>> {
    let val = attr(n, "val").unwrap_or("clear");
    if val == "nil" {
        return Some(None);
    }
    let fill = parse_color_attrs(n, "fill", theme).flatten();
    if val == "clear" {
        return Some(fill);
    }
    // Patterns: blend foreground colour over the fill by the pattern's coverage.
    let fg = parse_color_attrs(n, "color", theme).flatten().unwrap_or(Color::BLACK);
    let cover = if val == "solid" {
        1.0
    } else if let Some(p) = val.strip_prefix("pct") {
        p.parse::<f32>().unwrap_or(0.0) / 100.0
    } else {
        0.25
    };
    let bg = fill.unwrap_or(Color::WHITE);
    Some(Some(Color::rgb(bg.r + (fg.r - bg.r) * cover, bg.g + (fg.g - bg.g) * cover, bg.b + (fg.b - bg.b) * cover)))
}

pub fn highlight_color(name: &str) -> Option<Color> {
    let hex = match name {
        "yellow" => "FFFF00",
        "green" => "00FF00",
        "cyan" => "00FFFF",
        "magenta" => "FF00FF",
        "blue" => "0000FF",
        "red" => "FF0000",
        "darkBlue" => "000080",
        "darkCyan" => "008080",
        "darkGreen" => "008000",
        "darkMagenta" => "800080",
        "darkRed" => "800000",
        "darkYellow" => "808000",
        "darkGray" => "808080",
        "lightGray" => "C0C0C0",
        "black" => "000000",
        "white" => "FFFFFF",
        _ => return None,
    };
    Color::from_hex(hex)
}

// ---------------------------------------------------------------- run properties

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct RProps {
    pub latin: Option<FamilyId>,
    pub ea: Option<FamilyId>,
    pub cs: Option<FamilyId>,
    pub size: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
    /// `Some(None)` = automatic colour.
    pub color: Option<Option<Color>>,
    pub highlight: Option<Option<Color>>,
    pub vert: Option<VertAlign>,
    pub caps: Option<bool>,
    pub vanish: Option<bool>,
    /// Complex-script formatting (`w:szCs`, `w:bCs`, `w:iCs`): Word applies these, not `sz`/`b`/`i`,
    /// to Arabic, Hebrew, Indic, Thai ... text and to every character of a `w:rtl` run.
    pub size_cs: Option<f32>,
    pub bold_cs: Option<bool>,
    pub italic_cs: Option<bool>,
    /// `w:rtl` / `w:cs`: the whole run is formatted as complex script.
    pub cs_run: Option<bool>,
}

macro_rules! merge_fields {
    ($dst:expr, $src:expr, $($f:ident),*) => { $( if $src.$f.is_some() { $dst.$f = $src.$f.clone(); } )* };
}

impl RProps {
    pub fn merge(&mut self, o: &RProps) {
        merge_fields!(self, o, latin, ea, cs, size, bold, italic, underline, strike, color, highlight, vert, caps, vanish, size_cs, bold_cs, italic_cs, cs_run);
    }

    pub fn merged(mut self, o: &RProps) -> RProps {
        self.merge(o);
        self
    }

    pub fn font(&self, auto_color: Color) -> FontSpec {
        FontSpec {
            latin: self.latin.unwrap_or_default(),
            ea: self.ea.unwrap_or_default(),
            cs: self.cs.unwrap_or_default(),
            size: self.size.unwrap_or(10.0).clamp(1.0, 400.0),
            bold: self.bold.unwrap_or(false),
            italic: self.italic.unwrap_or(false),
            underline: self.underline.unwrap_or(false),
            strike: self.strike.unwrap_or(false),
            color: self.color.flatten().unwrap_or(auto_color),
            vert_align: self.vert.unwrap_or_default(),
            ..Default::default()
        }
    }

    /// Font for complex-script text: the `cs` family first and the `*Cs` size / bold / italic.
    pub fn font_cs(&self, auto_color: Color) -> FontSpec {
        let mut f = self.font(auto_color);
        if let Some(cs) = self.cs {
            f.latin = cs;
        }
        f.size = self.size_cs.or(self.size).unwrap_or(10.0).clamp(1.0, 400.0);
        f.bold = self.bold_cs.unwrap_or(false);
        f.italic = self.italic_cs.unwrap_or(false);
        f
    }
}

/// Characters Word formats with the complex-script properties.
pub fn is_cs_char(ch: char) -> bool {
    let cp = ch as u32;
    cp >= 0x0590
        && matches!(cp,
            0x0590..=0x08FF        // Hebrew, Arabic, Syriac, Thaana, N'Ko, ...
            | 0x0900..=0x0DFF      // Indic scripts
            | 0x0E00..=0x0FFF      // Thai, Lao, Tibetan
            | 0x1000..=0x109F      // Myanmar
            | 0x1780..=0x17FF      // Khmer
            | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFC)
}

/// Split run text into (text, is_complex_script) pieces. Neutral characters (spaces, digits,
/// punctuation) stay with the preceding piece.
pub fn split_cs(text: &str) -> Vec<(&str, bool)> {
    let mut out: Vec<(&str, bool)> = Vec::new();
    let mut start = 0usize;
    let mut cur: Option<bool> = None;
    for (b, ch) in text.char_indices() {
        let strong = if is_cs_char(ch) {
            Some(true)
        } else if ch.is_alphabetic() {
            Some(false)
        } else {
            None
        };
        if let (Some(s), Some(c)) = (strong, cur) {
            if s != c {
                out.push((&text[start..b], c));
                start = b;
            }
        }
        if strong.is_some() {
            cur = strong;
        }
    }
    if start < text.len() {
        out.push((&text[start..], cur.unwrap_or(false)));
    }
    out
}

fn theme_font<'a>(theme: &'a Theme, key: &str) -> &'a str {
    let major = key.starts_with("major");
    if key.ends_with("EastAsia") {
        if major {
            &theme.major_ea
        } else {
            &theme.minor_ea
        }
    } else if major {
        &theme.major_latin
    } else {
        &theme.minor_latin
    }
}

pub fn parse_rpr(rpr: Node, ctx: &mut FontCtx, theme: &Theme) -> RProps {
    let mut p = RProps::default();
    for el in elements(rpr) {
        let on = || !matches!(attr(el, "val"), Some("0") | Some("false") | Some("off"));
        match local(el) {
            "rFonts" => {
                let latin = attr(el, "asciiTheme").map(|k| theme_font(theme, k)).filter(|s| !s.is_empty()).or_else(|| attr(el, "ascii")).or_else(|| attr(el, "hAnsi"));
                if let Some(n) = latin {
                    p.latin = Some(ctx.family(n));
                }
                let ea = attr(el, "eastAsiaTheme").map(|k| theme_font(theme, k)).filter(|s| !s.is_empty()).or_else(|| attr(el, "eastAsia"));
                if let Some(n) = ea {
                    p.ea = Some(ctx.family(n));
                }
                let cs = attr(el, "cstheme")
                    .map(|k| if k.starts_with("major") { theme.major_cs.as_str() } else { theme.minor_cs.as_str() })
                    .filter(|s| !s.is_empty())
                    .or_else(|| attr(el, "cs"));
                if let Some(n) = cs {
                    p.cs = Some(ctx.family(n));
                }
            }
            "sz" => p.size = attr_f64(el, "val").map(|v| v as f32 / 2.0),
            "szCs" => p.size_cs = attr_f64(el, "val").map(|v| v as f32 / 2.0),
            "b" => p.bold = Some(on()),
            "i" => p.italic = Some(on()),
            "bCs" => p.bold_cs = Some(on()),
            "iCs" => p.italic_cs = Some(on()),
            "rtl" | "cs" => p.cs_run = Some(on()),
            "caps" | "smallCaps" => p.caps = Some(on()),
            "vanish" => p.vanish = Some(on()),
            "strike" | "dstrike" => p.strike = Some(on()),
            "u" => p.underline = Some(!matches!(attr(el, "val"), Some("none") | Some("0") | Some("false"))),
            "color" => p.color = parse_color_attrs(el, "val", theme),
            "highlight" => p.highlight = Some(attr(el, "val").and_then(highlight_color)),
            "shd" => {
                if p.highlight.is_none() {
                    p.highlight = parse_shd(el, theme).map(|c| c.filter(|c| c.luminance() < 0.999));
                }
            }
            "vertAlign" => {
                p.vert = Some(match attr(el, "val") {
                    Some("superscript") => VertAlign::Superscript,
                    Some("subscript") => VertAlign::Subscript,
                    _ => VertAlign::Baseline,
                })
            }
            _ => {}
        }
    }
    p
}

// ---------------------------------------------------------------- paragraph properties

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct TabStop {
    pub pos: f32,
    /// 0 = left, 1 = center, 2 = right / decimal
    pub kind: u8,
    pub leader: bool,
    pub clear: bool,
}

#[derive(Clone, Default, Debug)]
pub struct PProps {
    pub jc: Option<HAlign>,
    pub ind_left: Option<f32>,
    pub ind_right: Option<f32>,
    /// First-line indent; negative = hanging.
    pub first_line: Option<f32>,
    pub before: Option<f32>,
    pub after: Option<f32>,
    pub line: Option<LineSpacing>,
    pub contextual: Option<bool>,
    pub keep_next: Option<bool>,
    pub keep_lines: Option<bool>,
    pub page_break_before: Option<bool>,
    pub widow: Option<bool>,
    pub snap: Option<bool>,
    pub shd: Option<Option<Color>>,
    /// top, left, bottom, right
    pub borders: [Bdr; 4],
    pub bidi: Option<bool>,
    pub num_id: Option<u32>,
    pub ilvl: Option<u32>,
    pub tabs: Vec<TabStop>,
}

impl PProps {
    pub fn merge(&mut self, o: &PProps) {
        merge_fields!(self, o, jc, ind_left, ind_right, first_line, before, after, line, contextual, keep_next, keep_lines, page_break_before, widow, snap, shd, bidi, num_id, ilvl);
        for i in 0..4 {
            self.borders[i] = o.borders[i].or(self.borders[i]);
        }
        for t in &o.tabs {
            self.tabs.retain(|x| (x.pos - t.pos).abs() > 0.5);
            if !t.clear {
                self.tabs.push(*t);
            }
        }
    }
}

/// `line_unit`: height of one "line" for `beforeLines`/`afterLines`; `char_unit`: width of one character for `*Chars` indents.
pub fn parse_ppr(ppr: Node, theme: &Theme, line_unit: f32, char_unit: f32) -> PProps {
    let mut p = PProps::default();
    for el in elements(ppr) {
        let on = || !matches!(attr(el, "val"), Some("0") | Some("false") | Some("off"));
        match local(el) {
            "jc" => {
                p.jc = Some(match attr(el, "val") {
                    Some("center") => HAlign::Center,
                    Some("right") | Some("end") => HAlign::Right,
                    Some("both") | Some("distribute") | Some("thaiDistribute") | Some("lowKashida") | Some("mediumKashida") | Some("highKashida") => HAlign::Justify,
                    _ => HAlign::Left,
                })
            }
            "ind" => {
                let tw = |a: &str| attr_f64(el, a).map(twips_to_pt);
                let ch = |a: &str| attr_f64(el, a).filter(|v| *v != 0.0).map(|v| v as f32 / 100.0 * char_unit);
                if let Some(v) = ch("leftChars").or_else(|| ch("startChars")).or_else(|| tw("left")).or_else(|| tw("start")) {
                    p.ind_left = Some(v);
                }
                if let Some(v) = ch("rightChars").or_else(|| ch("endChars")).or_else(|| tw("right")).or_else(|| tw("end")) {
                    p.ind_right = Some(v);
                }
                if let Some(v) = ch("hangingChars").or_else(|| tw("hanging")) {
                    p.first_line = Some(-v);
                } else if let Some(v) = ch("firstLineChars").or_else(|| tw("firstLine")) {
                    p.first_line = Some(v);
                }
            }
            "spacing" => {
                let lines = |a: &str| attr_f64(el, a).filter(|v| *v != 0.0).map(|v| v as f32 / 100.0 * line_unit);
                if matches!(attr(el, "beforeAutospacing"), Some("1") | Some("true") | Some("on")) {
                    p.before = Some(14.0);
                } else if let Some(v) = lines("beforeLines").or_else(|| attr_f64(el, "before").map(twips_to_pt)) {
                    p.before = Some(v);
                }
                if matches!(attr(el, "afterAutospacing"), Some("1") | Some("true") | Some("on")) {
                    p.after = Some(14.0);
                } else if let Some(v) = lines("afterLines").or_else(|| attr_f64(el, "after").map(twips_to_pt)) {
                    p.after = Some(v);
                }
                if let Some(line) = attr_f64(el, "line") {
                    p.line = Some(match attr(el, "lineRule") {
                        Some("exact") => LineSpacing::Exact(twips_to_pt(line.abs())),
                        Some("atLeast") => LineSpacing::AtLeast(twips_to_pt(line)),
                        _ => LineSpacing::Auto((line / 240.0) as f32),
                    });
                }
            }
            "contextualSpacing" => p.contextual = Some(on()),
            "keepNext" => p.keep_next = Some(on()),
            "keepLines" => p.keep_lines = Some(on()),
            "pageBreakBefore" => p.page_break_before = Some(on()),
            "widowControl" => p.widow = Some(on()),
            "snapToGrid" => p.snap = Some(on()),
            "bidi" => p.bidi = Some(on()),
            "shd" => p.shd = parse_shd(el, theme),
            "pBdr" => {
                for b in elements(el) {
                    let i = match local(b) {
                        "top" => 0,
                        "left" | "start" => 1,
                        "bottom" => 2,
                        "right" | "end" => 3,
                        _ => continue,
                    };
                    p.borders[i] = parse_border(b, theme);
                }
            }
            "numPr" => {
                if let Some(v) = child(el, "numId").and_then(|n| attr_f64(n, "val")) {
                    p.num_id = Some(v as u32);
                }
                if let Some(v) = child(el, "ilvl").and_then(|n| attr_f64(n, "val")) {
                    p.ilvl = Some(v as u32);
                }
            }
            "tabs" => {
                for t in children(el, "tab") {
                    let val = attr(t, "val").unwrap_or("left");
                    if val == "bar" {
                        continue;
                    }
                    p.tabs.push(TabStop {
                        pos: twips_to_pt(attr_f64(t, "pos").unwrap_or(0.0)),
                        kind: match val {
                            "center" => 1,
                            "right" | "end" | "decimal" => 2,
                            _ => 0,
                        },
                        leader: !matches!(attr(t, "leader"), None | Some("none")),
                        clear: val == "clear",
                    });
                }
            }
            _ => {}
        }
    }
    p
}

// ---------------------------------------------------------------- table style pieces

/// Six table borders: top, left, bottom, right, insideH, insideV.
pub type Borders6 = [Bdr; 6];

pub fn parse_borders6(n: Node, theme: &Theme) -> Borders6 {
    let mut b = [Bdr::Unset; 6];
    for el in elements(n) {
        let i = match local(el) {
            "top" => 0,
            "left" | "start" => 1,
            "bottom" => 2,
            "right" | "end" => 3,
            "insideH" => 4,
            "insideV" => 5,
            _ => continue,
        };
        b[i] = parse_border(el, theme);
    }
    b
}

pub fn merge_b6(dst: &mut Borders6, src: &Borders6) {
    for i in 0..6 {
        dst[i] = src[i].or(dst[i]);
    }
}

/// `tblCellMar` / `tcMar`: top, left, bottom, right in points.
pub fn parse_margins(n: Node) -> [Option<f32>; 4] {
    let mut m = [None; 4];
    for el in elements(n) {
        let i = match local(el) {
            "top" => 0,
            "left" | "start" => 1,
            "bottom" => 2,
            "right" | "end" => 3,
            _ => continue,
        };
        m[i] = attr_f64(el, "w").map(twips_to_pt);
    }
    m
}

/// Formatting contributed by one table-style region (whole table or a conditional band).
#[derive(Clone, Default, Debug)]
pub struct TblFmt {
    pub rpr: RProps,
    pub ppr: PProps,
    pub shd: Option<Option<Color>>,
    pub borders: Borders6,
}

impl TblFmt {
    pub fn merge(&mut self, o: &TblFmt) {
        self.rpr.merge(&o.rpr);
        self.ppr.merge(&o.ppr);
        if o.shd.is_some() {
            self.shd = o.shd;
        }
        merge_b6(&mut self.borders, &o.borders);
    }
}

pub const COND_KINDS: [&str; 12] = ["band1Vert", "band2Vert", "band1Horz", "band2Horz", "firstCol", "lastCol", "firstRow", "lastRow", "nwCell", "neCell", "swCell", "seCell"];

#[derive(Clone, Default, Debug)]
pub struct TblStyle {
    pub whole: TblFmt,
    pub tbl_borders: Borders6,
    pub cell_mar: [Option<f32>; 4],
    pub ind: Option<f32>,
    pub jc: Option<HAlign>,
    /// Indexed like `COND_KINDS`.
    pub cond: [Option<Box<TblFmt>>; 12],
}

struct StyleDef {
    based_on: Option<String>,
    ppr: PProps,
    rpr: RProps,
    tbl: Option<Box<TblStyle>>,
    uid: u32,
}

/// A paragraph style with its `basedOn` chain applied (document defaults not included).
#[derive(Default)]
pub struct ResolvedStyle {
    pub ppr: PProps,
    pub rpr: RProps,
    pub uid: u32,
}

#[derive(Default)]
pub struct Styles {
    pub doc_r: RProps,
    pub doc_p: PProps,
    defs: FxHashMap<String, StyleDef>,
    pub default_para: Option<String>,
    pub default_table: Option<String>,
    para_cache: RefCell<FxHashMap<String, Rc<ResolvedStyle>>>,
    char_cache: RefCell<FxHashMap<String, RProps>>,
    tbl_cache: RefCell<FxHashMap<String, Rc<TblStyle>>>,
}

fn parse_tbl_fmt(n: Node, ctx: &mut FontCtx, theme: &Theme) -> TblFmt {
    let mut f = TblFmt::default();
    if let Some(r) = child(n, "rPr") {
        f.rpr = parse_rpr(r, ctx, theme);
    }
    if let Some(p) = child(n, "pPr") {
        f.ppr = parse_ppr(p, theme, 12.0, 10.5);
    }
    if let Some(tc) = child(n, "tcPr") {
        if let Some(s) = child(tc, "shd") {
            f.shd = parse_shd(s, theme);
        }
        if let Some(b) = child(tc, "tcBorders") {
            f.borders = parse_borders6(b, theme);
        }
    }
    f
}

impl Styles {
    pub fn parse(xml: &str, ctx: &mut FontCtx, theme: &Theme) -> Styles {
        let mut st = Styles::default();
        let Some(doc) = crate::ooxml::parse_xml(xml) else { return st };
        let root = doc.root_element();
        if let Some(dd) = child(root, "docDefaults") {
            if let Some(r) = crate::ooxml::path(dd, &["rPrDefault", "rPr"]) {
                st.doc_r = parse_rpr(r, ctx, theme);
            }
            if let Some(p) = crate::ooxml::path(dd, &["pPrDefault", "pPr"]) {
                st.doc_p = parse_ppr(p, theme, 12.0, 10.5);
            }
        }
        let mut uid = 1u32;
        for s in children(root, "style") {
            let Some(id) = attr(s, "styleId") else { continue };
            let kind = attr(s, "type").unwrap_or("paragraph");
            let is_default = matches!(attr(s, "default"), Some("1") | Some("true") | Some("on"));
            let mut def = StyleDef { based_on: child(s, "basedOn").and_then(|b| attr(b, "val")).map(|v| v.to_string()), ppr: PProps::default(), rpr: RProps::default(), tbl: None, uid };
            uid += 1;
            if let Some(r) = child(s, "rPr") {
                def.rpr = parse_rpr(r, ctx, theme);
            }
            if let Some(p) = child(s, "pPr") {
                def.ppr = parse_ppr(p, theme, 12.0, 10.5);
            }
            match kind {
                "paragraph" if is_default => st.default_para = Some(id.to_string()),
                "table" => {
                    if is_default {
                        st.default_table = Some(id.to_string());
                    }
                    let mut t = TblStyle { whole: parse_tbl_fmt(s, ctx, theme), ..Default::default() };
                    if let Some(tp) = child(s, "tblPr") {
                        if let Some(b) = child(tp, "tblBorders") {
                            t.tbl_borders = parse_borders6(b, theme);
                        }
                        if let Some(m) = child(tp, "tblCellMar") {
                            t.cell_mar = parse_margins(m);
                        }
                        t.ind = child(tp, "tblInd").and_then(|n| attr_f64(n, "w")).map(twips_to_pt);
                        t.jc = child(tp, "jc").and_then(|n| attr(n, "val")).map(|v| match v {
                            "center" => HAlign::Center,
                            "right" | "end" => HAlign::Right,
                            _ => HAlign::Left,
                        });
                    }
                    for c in children(s, "tblStylePr") {
                        if let Some(i) = attr(c, "type").and_then(|t| COND_KINDS.iter().position(|k| *k == t)) {
                            t.cond[i] = Some(Box::new(parse_tbl_fmt(c, ctx, theme)));
                        }
                    }
                    def.tbl = Some(Box::new(t));
                }
                _ => {}
            }
            st.defs.insert(id.to_string(), def);
        }
        st
    }

    fn chain(&self, id: &str) -> Vec<&StyleDef> {
        let mut out = Vec::new();
        let mut cur = self.defs.get(id);
        while let Some(d) = cur {
            out.push(d);
            if out.len() > 24 {
                break;
            }
            cur = d.based_on.as_deref().and_then(|b| self.defs.get(b));
        }
        out.reverse();
        out
    }

    /// Paragraph style (or the default one when `id` is `None` / unknown).
    pub fn para(&self, id: Option<&str>) -> Rc<ResolvedStyle> {
        let id = match id.filter(|i| self.defs.contains_key(*i)).or(self.default_para.as_deref()) {
            Some(i) => i,
            None => return Rc::new(ResolvedStyle::default()),
        };
        if let Some(r) = self.para_cache.borrow().get(id) {
            return r.clone();
        }
        let mut res = ResolvedStyle::default();
        for d in self.chain(id) {
            res.ppr.merge(&d.ppr);
            res.rpr.merge(&d.rpr);
            res.uid = d.uid;
        }
        let rc = Rc::new(res);
        self.para_cache.borrow_mut().insert(id.to_string(), rc.clone());
        rc
    }

    /// Character style run properties.
    pub fn character(&self, id: &str) -> RProps {
        if let Some(r) = self.char_cache.borrow().get(id) {
            return *r;
        }
        let mut r = RProps::default();
        for d in self.chain(id) {
            r.merge(&d.rpr);
        }
        self.char_cache.borrow_mut().insert(id.to_string(), r);
        r
    }

    pub fn table(&self, id: Option<&str>) -> Rc<TblStyle> {
        let id = match id.filter(|i| self.defs.contains_key(*i)).or(self.default_table.as_deref()) {
            Some(i) => i,
            None => return Rc::new(TblStyle::default()),
        };
        if let Some(r) = self.tbl_cache.borrow().get(id) {
            return r.clone();
        }
        let mut t = TblStyle::default();
        for d in self.chain(id) {
            let Some(s) = &d.tbl else { continue };
            t.whole.merge(&s.whole);
            merge_b6(&mut t.tbl_borders, &s.tbl_borders);
            for i in 0..4 {
                if s.cell_mar[i].is_some() {
                    t.cell_mar[i] = s.cell_mar[i];
                }
            }
            if s.ind.is_some() {
                t.ind = s.ind;
            }
            if s.jc.is_some() {
                t.jc = s.jc;
            }
            for i in 0..12 {
                if let Some(c) = &s.cond[i] {
                    match &mut t.cond[i] {
                        Some(existing) => existing.merge(c),
                        slot => *slot = Some(c.clone()),
                    }
                }
            }
        }
        let rc = Rc::new(t);
        self.tbl_cache.borrow_mut().insert(id.to_string(), rc.clone());
        rc
    }
}

/// `w:b`-style toggle directly under `parent`.
pub fn flag(parent: Node, name: &str) -> bool {
    toggle(parent, name).unwrap_or(false)
}
