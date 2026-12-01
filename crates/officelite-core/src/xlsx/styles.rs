//! `styles.xml`: fonts, fills, borders, number formats and the cell formats (`cellXfs`)
//! that combine them. Every cell format is resolved once into a ready-to-use [`CellStyle`].

use roxmltree::Node;
use rustc_hash::FxHashMap;

use crate::fonts::FontCtx;
use crate::ir::{Color, FontSpec, VertAlign};
use crate::numfmt::{builtin_format, NumFormat};
use crate::ooxml::{apply_tint, attr, attr_bool, attr_f64, attr_i64, child, children, elements, local, parse_xml, Theme};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum HA {
    #[default]
    General,
    Left,
    Center,
    Right,
    Fill,
    Justify,
    Distributed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VA {
    Top,
    Center,
    #[default]
    Bottom,
}

/// One border edge. `style == 0` means "no border".
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Edge {
    pub style: u8,
    pub rgb: u32,
}

pub const B_HAIR: u8 = 1;
pub const B_THIN: u8 = 2;
pub const B_DOTTED: u8 = 3;
pub const B_DASHED: u8 = 4;
pub const B_MEDIUM: u8 = 5;
pub const B_MEDIUM_DASHED: u8 = 6;
pub const B_DOUBLE: u8 = 7;
pub const B_THICK: u8 = 8;

impl Edge {
    pub fn is_some(self) -> bool {
        self.style != 0
    }
    /// The visually heavier of two candidate edges for a shared cell boundary.
    pub fn stronger(self, other: Edge) -> Edge {
        if other.style > self.style {
            other
        } else {
            self
        }
    }
    pub fn color(self) -> Color {
        Color::rgb8((self.rgb >> 16) as u8, (self.rgb >> 8) as u8, self.rgb as u8)
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Border {
    pub left: Edge,
    pub right: Edge,
    pub top: Edge,
    pub bottom: Edge,
}

impl Border {
    pub fn any(&self) -> bool {
        self.left.is_some() || self.right.is_some() || self.top.is_some() || self.bottom.is_some()
    }
}

/// A fully resolved cell format.
#[derive(Clone, Debug)]
pub struct CellStyle {
    pub font: FontSpec,
    pub fill: Option<Color>,
    pub border: Border,
    /// Index into [`Styles::fmts`].
    pub fmt: u32,
    pub halign: HA,
    pub valign: VA,
    pub wrap: bool,
    pub shrink: bool,
    pub indent: u8,
    /// Text rotation in degrees, counter-clockwise positive (-90..=90); 255 = stacked vertical text.
    pub rotation: i16,
    /// `readingOrder`: 0 = context, 1 = left-to-right, 2 = right-to-left.
    pub reading: u8,
    /// The style paints something even when the cell is empty.
    pub visible: bool,
}

pub struct Styles {
    pub xfs: Vec<CellStyle>,
    pub fmts: Vec<NumFormat>,
    /// Font of the "Normal" style (first font); drives default row height and column width units.
    pub default_font: FontSpec,
    pub default_font_name: String,
}

const INDEXED: [u32; 64] = [
    0x000000, 0xFFFFFF, 0xFF0000, 0x00FF00, 0x0000FF, 0xFFFF00, 0xFF00FF, 0x00FFFF, 0x000000, 0xFFFFFF, 0xFF0000, 0x00FF00, 0x0000FF, 0xFFFF00, 0xFF00FF, 0x00FFFF, 0x800000, 0x008000, 0x000080,
    0x808000, 0x800080, 0x008080, 0xC0C0C0, 0x808080, 0x9999FF, 0x993366, 0xFFFFCC, 0xCCFFFF, 0x660066, 0xFF8080, 0x0066CC, 0xCCCCFF, 0x000080, 0xFF00FF, 0xFFFF00, 0x00FFFF, 0x800080, 0x800000,
    0x008080, 0x0000FF, 0x00CCFF, 0xCCFFFF, 0xCCFFCC, 0xFFFF99, 0x99CCFF, 0xFF99CC, 0xCC99FF, 0xFFCC99, 0x3366FF, 0x33CCCC, 0x99CC00, 0xFFCC00, 0xFF9900, 0xFF6600, 0x666699, 0x969696, 0x003366,
    0x339966, 0x003300, 0x333300, 0x993300, 0x993366, 0x333399, 0x333333,
];

const THEME_ORDER: [&str; 12] = ["lt1", "dk1", "lt2", "dk2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6", "hlink", "folHlink"];

struct ColorCtx<'a> {
    theme: &'a Theme,
    indexed: Vec<u32>,
}

impl<'a> ColorCtx<'a> {
    /// Resolve a `CT_Color` element. `None` for automatic / missing colours.
    fn resolve(&self, n: Option<Node>) -> Option<Color> {
        let n = n?;
        let tint = attr_f64(n, "tint").unwrap_or(0.0) as f32;
        if let Some(rgb) = attr(n, "rgb") {
            return Color::from_hex(rgb).map(|c| apply_tint(c, tint));
        }
        if let Some(t) = attr_i64(n, "theme") {
            let key = THEME_ORDER.get(t as usize)?;
            return self.theme.color(key).map(|c| apply_tint(c, tint));
        }
        if let Some(i) = attr_i64(n, "indexed") {
            // 64 = system foreground, 65 = system background: treated as automatic
            let v = *self.indexed.get(i as usize)?;
            return Some(apply_tint(Color::rgb8((v >> 16) as u8, (v >> 8) as u8, v as u8), tint));
        }
        None
    }
}

fn rgb_u32(c: Color) -> u32 {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (q(c.r) << 16) | (q(c.g) << 8) | q(c.b)
}

fn blend(fg: Color, bg: Color, t: f32) -> Color {
    Color::rgb(bg.r + (fg.r - bg.r) * t, bg.g + (fg.g - bg.g) * t, bg.b + (fg.b - bg.b) * t)
}

fn parse_fill(n: Node, cc: &ColorCtx) -> Option<Color> {
    if let Some(p) = child(n, "patternFill") {
        let pt = attr(p, "patternType").unwrap_or("none");
        if pt == "none" {
            return None;
        }
        let fg = cc.resolve(child(p, "fgColor"));
        let bg = cc.resolve(child(p, "bgColor"));
        if pt == "solid" {
            return fg.or(bg);
        }
        // Hatch / dot patterns are approximated by a flat tone of the same average density.
        let density = match pt {
            "darkGray" => 0.75,
            "mediumGray" => 0.5,
            "lightGray" => 0.25,
            "gray125" => 0.125,
            "gray0625" => 0.0625,
            s if s.starts_with("dark") => 0.5,
            s if s.starts_with("light") => 0.25,
            _ => 0.3,
        };
        return Some(blend(fg.unwrap_or(Color::BLACK), bg.unwrap_or(Color::WHITE), density));
    }
    if let Some(g) = child(n, "gradientFill") {
        let cols: Vec<Color> = children(g, "stop").filter_map(|s| cc.resolve(child(s, "color"))).collect();
        if cols.is_empty() {
            return None;
        }
        let k = cols.len() as f32;
        return Some(Color::rgb(cols.iter().map(|c| c.r).sum::<f32>() / k, cols.iter().map(|c| c.g).sum::<f32>() / k, cols.iter().map(|c| c.b).sum::<f32>() / k));
    }
    None
}

fn parse_edge(n: Option<Node>, cc: &ColorCtx) -> Edge {
    let Some(n) = n else { return Edge::default() };
    let style = match attr(n, "style").unwrap_or("none") {
        "none" | "" => 0,
        "hair" => B_HAIR,
        "thin" => B_THIN,
        "dotted" => B_DOTTED,
        "dashed" | "dashDot" | "dashDotDot" => B_DASHED,
        "medium" => B_MEDIUM,
        "mediumDashed" | "mediumDashDot" | "mediumDashDotDot" | "slantDashDot" => B_MEDIUM_DASHED,
        "double" => B_DOUBLE,
        "thick" => B_THICK,
        _ => B_THIN,
    };
    if style == 0 {
        return Edge::default();
    }
    Edge { style, rgb: cc.resolve(child(n, "color")).map(rgb_u32).unwrap_or(0) }
}

struct RawFont {
    spec: FontSpec,
    name: String,
}

fn parse_font(n: Node, cc: &ColorCtx, ctx: &mut FontCtx) -> RawFont {
    let mut spec = FontSpec { size: 11.0, ..Default::default() };
    let mut name = String::new();
    for e in elements(n) {
        let on = || !matches!(attr(e, "val"), Some("0") | Some("false"));
        match local(e) {
            "b" => spec.bold = on(),
            "i" => spec.italic = on(),
            "strike" => spec.strike = on(),
            "u" => spec.underline = attr(e, "val") != Some("none"),
            "sz" => {
                if let Some(v) = attr_f64(e, "val") {
                    if v > 0.0 && v < 500.0 {
                        spec.size = v as f32;
                    }
                }
            }
            "color" => {
                if let Some(c) = cc.resolve(Some(e)) {
                    spec.color = c;
                }
            }
            "name" | "rFont" => name = attr(e, "val").unwrap_or("").to_string(),
            "vertAlign" => {
                spec.vert_align = match attr(e, "val") {
                    Some("superscript") => VertAlign::Superscript,
                    Some("subscript") => VertAlign::Subscript,
                    _ => VertAlign::Baseline,
                }
            }
            _ => {}
        }
    }
    spec.latin = ctx.family(&name);
    RawFont { spec, name }
}

impl Styles {
    /// Styles used when the workbook has no (usable) `styles.xml`.
    pub fn fallback() -> Styles {
        let font = FontSpec { size: 11.0, ..Default::default() };
        Styles {
            xfs: vec![CellStyle { font, fill: None, border: Border::default(), fmt: 0, halign: HA::General, valign: VA::Bottom, wrap: false, shrink: false, indent: 0, rotation: 0, reading: 0, visible: false }],
            fmts: vec![NumFormat::general()],
            default_font: font,
            default_font_name: String::new(),
        }
    }

    pub fn parse(xml: &str, theme: &Theme, ctx: &mut FontCtx) -> Styles {
        let Some(doc) = parse_xml(xml) else { return Styles::fallback() };
        let root = doc.root_element();
        let mut indexed: Vec<u32> = INDEXED.to_vec();
        if let Some(ic) = child(root, "colors").and_then(|c| child(c, "indexedColors")) {
            for (i, rc) in children(ic, "rgbColor").enumerate() {
                if let (Some(slot), Some(c)) = (indexed.get_mut(i), attr(rc, "rgb").and_then(Color::from_hex)) {
                    *slot = rgb_u32(c);
                }
            }
        }
        let cc = ColorCtx { theme, indexed };

        let mut custom: FxHashMap<u32, String> = FxHashMap::default();
        if let Some(nf) = child(root, "numFmts") {
            for f in children(nf, "numFmt") {
                if let (Some(id), Some(code)) = (attr_i64(f, "numFmtId"), attr(f, "formatCode")) {
                    custom.insert(id as u32, code.to_string());
                }
            }
        }
        let fonts: Vec<RawFont> = child(root, "fonts").map(|f| children(f, "font").map(|n| parse_font(n, &cc, ctx)).collect()).unwrap_or_default();
        let fills: Vec<Option<Color>> = child(root, "fills").map(|f| children(f, "fill").map(|n| parse_fill(n, &cc)).collect()).unwrap_or_default();
        let borders: Vec<Border> = child(root, "borders")
            .map(|b| {
                children(b, "border")
                    .map(|n| Border {
                        left: parse_edge(child(n, "left").or_else(|| child(n, "start")), &cc),
                        right: parse_edge(child(n, "right").or_else(|| child(n, "end")), &cc),
                        top: parse_edge(child(n, "top"), &cc),
                        bottom: parse_edge(child(n, "bottom"), &cc),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let default_spec = fonts.first().map(|f| f.spec).unwrap_or(FontSpec { size: 11.0, ..Default::default() });
        let default_font_name = fonts.first().map(|f| f.name.clone()).unwrap_or_default();

        let mut fmts: Vec<NumFormat> = vec![NumFormat::general()];
        let mut fmt_idx: FxHashMap<u32, u32> = FxHashMap::default();
        fmt_idx.insert(0, 0);
        let mut xfs: Vec<CellStyle> = Vec::new();
        if let Some(cx) = child(root, "cellXfs") {
            for xf in children(cx, "xf") {
                let font = attr_i64(xf, "fontId").and_then(|i| fonts.get(i as usize)).map(|f| f.spec).unwrap_or(default_spec);
                let fill = attr_i64(xf, "fillId").and_then(|i| fills.get(i as usize).copied()).flatten();
                let border = attr_i64(xf, "borderId").and_then(|i| borders.get(i as usize).copied()).unwrap_or_default();
                let fmt_id = attr_i64(xf, "numFmtId").unwrap_or(0).max(0) as u32;
                let fmt = *fmt_idx.entry(fmt_id).or_insert_with(|| {
                    let code = custom.get(&fmt_id).map(|s| s.as_str()).or_else(|| builtin_format(fmt_id)).unwrap_or("General");
                    fmts.push(NumFormat::parse(code));
                    (fmts.len() - 1) as u32
                });
                let mut st = CellStyle { font, fill, border, fmt, halign: HA::General, valign: VA::Bottom, wrap: false, shrink: false, indent: 0, rotation: 0, reading: 0, visible: fill.is_some() || border.any() };
                if let Some(al) = child(xf, "alignment") {
                    st.halign = match attr(al, "horizontal") {
                        Some("left") => HA::Left,
                        Some("center") | Some("centerContinuous") => HA::Center,
                        Some("right") => HA::Right,
                        Some("fill") => HA::Fill,
                        Some("justify") => HA::Justify,
                        Some("distributed") => HA::Distributed,
                        _ => HA::General,
                    };
                    st.valign = match attr(al, "vertical") {
                        Some("top") => VA::Top,
                        Some("center") | Some("justify") | Some("distributed") => VA::Center,
                        _ => VA::Bottom,
                    };
                    st.wrap = attr_bool(al, "wrapText").unwrap_or(false);
                    st.shrink = attr_bool(al, "shrinkToFit").unwrap_or(false);
                    st.indent = attr_i64(al, "indent").unwrap_or(0).clamp(0, 60) as u8;
                    st.reading = attr_i64(al, "readingOrder").unwrap_or(0).clamp(0, 2) as u8;
                    st.rotation = match attr_i64(al, "textRotation").unwrap_or(0) {
                        r @ 0..=90 => r as i16,
                        r @ 91..=180 => -((r - 90) as i16),
                        255 => 255,
                        _ => 0,
                    };
                }
                xfs.push(st);
            }
        }
        if xfs.is_empty() {
            let mut fb = Styles::fallback();
            fb.default_font = default_spec;
            fb.xfs[0].font = default_spec;
            fb.default_font_name = default_font_name;
            return fb;
        }
        Styles { xfs, fmts, default_font: default_spec, default_font_name }
    }

    #[inline]
    pub fn get(&self, idx: u32) -> &CellStyle {
        self.xfs.get(idx as usize).unwrap_or(&self.xfs[0])
    }

    /// Maximum digit width in pixels of the default font: the unit of column widths.
    pub fn max_digit_width_px(&self) -> f32 {
        let size = self.default_font.size;
        let l = self.default_font_name.to_lowercase();
        let east_asian = l.chars().any(|c| c as u32 > 0x2E80) || ["ms gothic", "ms pgothic", "ms mincho", "ms pmincho", "ms ui gothic", "yu gothic", "yu mincho", "meiryo"].iter().any(|k| l.starts_with(k));
        let base: f32 = if east_asian { 8.0 } else { 7.0 };
        if size < 9.5 {
            (base - 1.0).max(4.0)
        } else if size <= 11.5 {
            base
        } else {
            (base * size / 11.0).round()
        }
    }
}
