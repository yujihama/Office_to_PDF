//! Text / body property cascade: list styles, placeholders, master text styles.
//!
//! Everything read from layouts and masters is converted into owned property structs once
//! (per layout) so slides only do cheap "fill the gaps" merges.

use crate::fonts::FontCtx;
use crate::ir::{Color, FamilyId, HAlign, Stroke, VAlign};
use crate::ooxml::{attr, attr_bool, attr_f64, child, descendant, elements, emu_to_pt, local, path, Theme};

use super::color::{ClrMap, ColorCtx};
use super::N;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Spc {
    /// Fraction (1.0 = 100 %).
    Pct(f32),
    Pts(f32),
}

#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Bu {
    None,
    Char(String),
    Auto { scheme: String, start: u32 },
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum BuSize {
    Follow,
    Pct(f32),
    Pts(f32),
}

/// Paragraph-level properties; `None` = not specified at this level of the cascade.
#[derive(Clone, Default, Debug)]
pub(crate) struct ParaProps {
    pub algn: Option<HAlign>,
    pub mar_l: Option<f32>,
    pub indent: Option<f32>,
    pub ln_spc: Option<Spc>,
    pub spc_bef: Option<Spc>,
    pub spc_aft: Option<Spc>,
    pub bullet: Option<Bu>,
    /// `Some(None)` = follow the text font.
    pub bu_font: Option<Option<String>>,
    /// `Some(None)` = follow the text colour.
    pub bu_color: Option<Option<Color>>,
    pub bu_size: Option<BuSize>,
    pub def_tab: Option<f32>,
    pub rtl: Option<bool>,
}

/// Character-level properties.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct RunProps {
    pub sz: Option<f32>,
    pub b: Option<bool>,
    pub i: Option<bool>,
    pub u: Option<bool>,
    pub strike: Option<bool>,
    pub baseline: Option<f32>,
    pub caps: Option<bool>,
    pub color: Option<Color>,
    pub latin: Option<FamilyId>,
    pub ea: Option<FamilyId>,
    pub cs: Option<FamilyId>,
}

macro_rules! fill {
    ($s:expr, $o:expr, $($f:ident),*) => { $( if $s.$f.is_none() { $s.$f = $o.$f.clone(); } )* };
}

impl ParaProps {
    pub fn fill_from(&mut self, lower: &ParaProps) {
        fill!(self, lower, algn, mar_l, indent, ln_spc, spc_bef, spc_aft, bullet, bu_font, bu_color, bu_size, def_tab, rtl);
    }
}

impl RunProps {
    pub fn fill_from(&mut self, lower: &RunProps) {
        fill!(self, lower, sz, b, i, u, strike, baseline, caps, color, latin, ea, cs);
    }
}

/// One list level: paragraph properties + default run properties.
#[derive(Clone, Default, Debug)]
pub(crate) struct Lvl {
    pub p: ParaProps,
    pub r: RunProps,
}

impl Lvl {
    pub fn fill_from(&mut self, lower: &Lvl) {
        self.p.fill_from(&lower.p);
        self.r.fill_from(&lower.r);
    }
}

pub(crate) type Levels = Box<[Lvl; 9]>;

/// Shared inputs for reading text properties.
pub(crate) struct Reader<'a> {
    pub cc: ColorCtx<'a>,
    pub theme: &'a Theme,
}

fn spacing(n: Option<N>) -> Option<Spc> {
    let n = n?;
    if let Some(p) = child(n, "spcPct") {
        return Some(Spc::Pct((attr_f64(p, "val")? / 100000.0) as f32));
    }
    child(n, "spcPts").and_then(|p| attr_f64(p, "val")).map(|v| Spc::Pts((v / 100.0) as f32))
}

impl<'a> Reader<'a> {
    /// Read `a:pPr` / `a:lvlNpPr`.
    pub fn para(&self, n: N) -> ParaProps {
        let mut p = ParaProps {
            algn: match attr(n, "algn") {
                Some("l") => Some(HAlign::Left),
                Some("ctr") => Some(HAlign::Center),
                Some("r") => Some(HAlign::Right),
                Some("just") | Some("dist") | Some("justLow") | Some("thaiDist") => Some(HAlign::Justify),
                _ => None,
            },
            mar_l: attr_f64(n, "marL").map(emu_to_pt),
            indent: attr_f64(n, "indent").map(emu_to_pt),
            def_tab: attr_f64(n, "defTabSz").map(emu_to_pt),
            rtl: attr_bool(n, "rtl"),
            ..Default::default()
        };
        for c in elements(n) {
            match local(c) {
                "lnSpc" => p.ln_spc = spacing(Some(c)),
                "spcBef" => p.spc_bef = spacing(Some(c)),
                "spcAft" => p.spc_aft = spacing(Some(c)),
                "buNone" => p.bullet = Some(Bu::None),
                "buChar" => p.bullet = Some(Bu::Char(attr(c, "char").unwrap_or("•").to_string())),
                "buAutoNum" => {
                    p.bullet = Some(Bu::Auto { scheme: attr(c, "type").unwrap_or("arabicPeriod").to_string(), start: attr_f64(c, "startAt").map(|v| v.max(1.0) as u32).unwrap_or(1) })
                }
                "buBlip" => p.bullet = Some(Bu::Char("•".to_string())),
                "buFont" => p.bu_font = Some(attr(c, "typeface").map(|t| self.theme.resolve_font(t).to_string())),
                "buFontTx" => p.bu_font = Some(None),
                "buClr" => p.bu_color = Some(self.cc.first_in(Some(c), None)),
                "buClrTx" => p.bu_color = Some(None),
                "buSzPct" => p.bu_size = attr_f64(c, "val").map(|v| BuSize::Pct((v / 100000.0) as f32)),
                "buSzPts" => p.bu_size = attr_f64(c, "val").map(|v| BuSize::Pts((v / 100.0) as f32)),
                "buSzTx" => p.bu_size = Some(BuSize::Follow),
                _ => {}
            }
        }
        p
    }

    /// Read `a:rPr` / `a:defRPr` / `a:endParaRPr`.
    pub fn run(&self, n: N, fonts: &mut FontCtx) -> RunProps {
        let mut r = RunProps {
            sz: attr_f64(n, "sz").map(|v| (v / 100.0) as f32).filter(|v| *v > 0.0),
            b: attr_bool(n, "b"),
            i: attr_bool(n, "i"),
            u: attr(n, "u").map(|v| v != "none"),
            strike: attr(n, "strike").map(|v| v != "noStrike"),
            baseline: attr_f64(n, "baseline").map(|v| (v / 100000.0) as f32),
            caps: attr(n, "cap").map(|v| v == "all"),
            ..Default::default()
        };
        for c in elements(n) {
            match local(c) {
                "solidFill" | "gradFill" | "pattFill" => {
                    if r.color.is_none() {
                        r.color = self.cc.fill_element(c, None);
                    }
                }
                "latin" => {
                    if let Some(t) = attr(c, "typeface") {
                        let name = self.theme.resolve_font(t);
                        if !name.is_empty() {
                            r.latin = Some(fonts.family(name));
                        }
                    }
                }
                "ea" => {
                    if let Some(t) = attr(c, "typeface") {
                        let name = self.theme.resolve_font(t);
                        if !name.is_empty() {
                            r.ea = Some(fonts.family(name));
                        }
                    }
                }
                "cs" => {
                    if let Some(t) = attr(c, "typeface") {
                        // Theme references (`+mj-cs`) resolve to "" in the shared theme reader -> unspecified.
                        let name = self.theme.resolve_font(t);
                        if !name.is_empty() {
                            r.cs = Some(fonts.family(name));
                        }
                    }
                }
                _ => {}
            }
        }
        r
    }

    /// Read one level element (`a:lvl1pPr`, ...) including its `a:defRPr`.
    pub fn level(&self, n: N, fonts: &mut FontCtx) -> Lvl {
        Lvl { p: self.para(n), r: child(n, "defRPr").map(|d| self.run(d, fonts)).unwrap_or_default() }
    }

    /// Read a list style container (`a:lstStyle`, `p:titleStyle`, `p:defaultTextStyle`, ...).
    pub fn levels(&self, n: Option<N>, fonts: &mut FontCtx) -> Option<Levels> {
        let n = n?;
        let mut out: Levels = Default::default();
        let mut any = false;
        for c in elements(n) {
            let name = local(c);
            let idx = match name.strip_prefix("lvl").and_then(|s| s.strip_suffix("pPr")).and_then(|s| s.parse::<usize>().ok()) {
                Some(i) if (1..=9).contains(&i) => i - 1,
                _ => continue,
            };
            out[idx] = self.level(c, fonts);
            any = true;
        }
        if any {
            Some(out)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Vert {
    Horz,
    /// Rotated 90° clockwise.
    Vert,
    /// Rotated 270°.
    Vert270,
}

/// `a:bodyPr` properties.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct BodyProps {
    /// Insets: left, top, right, bottom.
    pub ins: [Option<f32>; 4],
    pub anchor: Option<VAlign>,
    pub wrap: Option<bool>,
    pub vert: Option<Vert>,
    /// `(font scale, line spacing reduction)`.
    pub autofit: Option<(f32, f32)>,
    pub rot: Option<f32>,
}

impl BodyProps {
    pub fn read(n: Option<N>) -> BodyProps {
        let Some(n) = n else { return BodyProps::default() };
        let ins = |name: &str| attr_f64(n, name).map(emu_to_pt);
        let mut b = BodyProps {
            ins: [ins("lIns"), ins("tIns"), ins("rIns"), ins("bIns")],
            anchor: match attr(n, "anchor") {
                Some("t") => Some(VAlign::Top),
                Some("ctr") => Some(VAlign::Middle),
                Some("b") => Some(VAlign::Bottom),
                _ => None,
            },
            wrap: attr(n, "wrap").map(|w| w != "none"),
            vert: match attr(n, "vert") {
                Some("horz") => Some(Vert::Horz),
                Some("vert") | Some("eaVert") | Some("wordArtVert") | Some("wordArtVertRtl") | Some("mongolianVert") => Some(Vert::Vert),
                Some("vert270") => Some(Vert::Vert270),
                _ => None,
            },
            autofit: None,
            rot: attr_f64(n, "rot").map(|v| (v / 60000.0) as f32),
        };
        for c in elements(n) {
            match local(c) {
                "normAutofit" => {
                    b.autofit =
                        Some(((attr_f64(c, "fontScale").unwrap_or(100000.0) / 100000.0) as f32, (attr_f64(c, "lnSpcReduction").unwrap_or(0.0) / 100000.0) as f32))
                }
                "noAutofit" | "spAutoFit" => b.autofit = Some((1.0, 0.0)),
                _ => {}
            }
        }
        b
    }

    pub fn fill_from(&mut self, lower: &BodyProps) {
        for i in 0..4 {
            if self.ins[i].is_none() {
                self.ins[i] = lower.ins[i];
            }
        }
        fill!(self, lower, anchor, wrap, vert, autofit, rot);
    }
}

/// Shape transform as stored in the file (EMU), before group mapping.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Xfrm {
    pub x: f64,
    pub y: f64,
    pub cx: f64,
    pub cy: f64,
    pub rot: f32,
    pub flip_h: bool,
    pub flip_v: bool,
}

impl Xfrm {
    /// Read an `a:xfrm` / `p:xfrm` element.
    pub fn read(n: Option<N>) -> Option<Xfrm> {
        let n = n?;
        let off = child(n, "off")?;
        let ext = child(n, "ext")?;
        Some(Xfrm {
            x: attr_f64(off, "x").unwrap_or(0.0),
            y: attr_f64(off, "y").unwrap_or(0.0),
            cx: attr_f64(ext, "cx").unwrap_or(0.0),
            cy: attr_f64(ext, "cy").unwrap_or(0.0),
            rot: (attr_f64(n, "rot").unwrap_or(0.0) / 60000.0) as f32,
            flip_h: attr_bool(n, "flipH").unwrap_or(false),
            flip_v: attr_bool(n, "flipV").unwrap_or(false),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PhClass {
    Title,
    Body,
    Date,
    Footer,
    SlideNum,
    Other,
}

pub(crate) fn ph_class(ty: &str) -> PhClass {
    match ty {
        "title" | "ctrTitle" => PhClass::Title,
        "dt" => PhClass::Date,
        "ftr" => PhClass::Footer,
        "sldNum" => PhClass::SlideNum,
        "hdr" => PhClass::Other,
        _ => PhClass::Body,
    }
}

/// A placeholder defined on a layout or master.
#[derive(Clone, Debug)]
pub(crate) struct PhInfo {
    pub ty: String,
    pub idx: u32,
    pub xfrm: Option<Xfrm>,
    pub lst: Option<Levels>,
    pub body: BodyProps,
    /// Explicit fill on the placeholder shape: `Some(None)` = `noFill`.
    pub fill: Option<Option<Color>>,
    pub line: Option<Option<Stroke>>,
}

/// `(type, idx)` of the `p:ph` element of a shape-like node, if it is a placeholder.
pub(crate) fn placeholder_of(sp: N) -> Option<(String, u32)> {
    let nv = elements(sp).find(|c| local(*c).starts_with("nv"))?;
    let ph = path(nv, &["nvPr", "ph"])?;
    Some((attr(ph, "type").unwrap_or("obj").to_string(), attr_f64(ph, "idx").map(|v| v as u32).unwrap_or(0)))
}

fn collect_placeholders(root: N, rd: &Reader, fonts: &mut FontCtx, out: &mut Vec<PhInfo>) {
    let Some(tree) = path(root, &["cSld", "spTree"]) else { return };
    for sp in tree.descendants().filter(|n| n.is_element() && matches!(local(*n), "sp" | "pic" | "graphicFrame")) {
        let Some((ty, idx)) = placeholder_of(sp) else { continue };
        let sp_pr = child(sp, "spPr");
        let tx = child(sp, "txBody");
        let mut fill = None;
        let mut line = None;
        if let Some(pr) = sp_pr {
            for c in elements(pr) {
                match local(c) {
                    "noFill" => fill = Some(None),
                    "solidFill" | "gradFill" | "pattFill" => fill = Some(rd.cc.fill_element(c, None)),
                    "ln" => {
                        if child(c, "noFill").is_some() {
                            line = Some(None);
                        } else if let Some(col) = elements(c).find_map(|f| rd.cc.fill_element(f, None)) {
                            line = Some(Some(Stroke::solid(col, attr_f64(c, "w").map(emu_to_pt).unwrap_or(0.75))));
                        }
                    }
                    _ => {}
                }
            }
        }
        out.push(PhInfo {
            ty,
            idx,
            xfrm: Xfrm::read(sp_pr.and_then(|p| child(p, "xfrm")).or_else(|| child(sp, "xfrm"))),
            lst: rd.levels(tx.and_then(|t| child(t, "lstStyle")), fonts),
            body: BodyProps::read(tx.and_then(|t| child(t, "bodyPr"))),
            fill,
            line,
        });
    }
}

/// Everything a slide inherits from its layout + master, with colours already resolved.
pub(crate) struct StyleCtx {
    pub map: ClrMap,
    pub title: Option<Levels>,
    pub body: Option<Levels>,
    pub other: Option<Levels>,
    pub deflt: Option<Levels>,
    pub layout_phs: Vec<PhInfo>,
    pub master_phs: Vec<PhInfo>,
}

impl StyleCtx {
    pub fn build(master: Option<N>, layout: Option<N>, default_text: Option<N>, theme: &Theme, map: ClrMap, fonts: &mut FontCtx) -> StyleCtx {
        let rd = Reader { cc: ColorCtx { theme, map: &map }, theme };
        let tx = master.and_then(|m| child(m, "txStyles"));
        let mut s = StyleCtx {
            map,
            title: rd.levels(tx.and_then(|t| child(t, "titleStyle")), fonts),
            body: rd.levels(tx.and_then(|t| child(t, "bodyStyle")), fonts),
            other: rd.levels(tx.and_then(|t| child(t, "otherStyle")), fonts),
            deflt: rd.levels(default_text, fonts),
            layout_phs: Vec::new(),
            master_phs: Vec::new(),
        };
        if let Some(m) = master {
            collect_placeholders(m, &rd, fonts, &mut s.master_phs);
        }
        if let Some(l) = layout {
            collect_placeholders(l, &rd, fonts, &mut s.layout_phs);
        }
        s
    }

    /// Layout placeholder a slide placeholder inherits from.
    pub fn layout_ph(&self, ty: &str, idx: u32) -> Option<&PhInfo> {
        let class = ph_class(ty);
        let phs = &self.layout_phs;
        phs.iter()
            .find(|p| p.idx == idx && ph_class(&p.ty) == class)
            .or_else(|| phs.iter().find(|p| p.ty == ty && class != PhClass::Body))
            .or_else(|| if class != PhClass::Body { phs.iter().find(|p| ph_class(&p.ty) == class) } else { None })
            .or_else(|| phs.iter().find(|p| p.idx == idx && idx != 0))
            .or_else(|| if class == PhClass::Body { phs.iter().find(|p| ph_class(&p.ty) == class) } else { None })
    }

    /// Master placeholder for a placeholder type (matched by class).
    pub fn master_ph(&self, ty: &str) -> Option<&PhInfo> {
        let class = ph_class(ty);
        let want = match class {
            PhClass::Title => "title",
            PhClass::Body => "body",
            PhClass::Date => "dt",
            PhClass::Footer => "ftr",
            PhClass::SlideNum => "sldNum",
            PhClass::Other => return None,
        };
        self.master_phs.iter().find(|p| p.ty == want)
    }

    /// Master text style that applies to a placeholder type.
    pub fn tx_style(&self, ty: Option<&str>) -> Option<&Levels> {
        match ty.map(ph_class) {
            Some(PhClass::Title) => self.title.as_ref(),
            Some(PhClass::Body) => self.body.as_ref(),
            _ => self.other.as_ref(),
        }
    }
}

/// Lazily merged per-level properties for one text body.
pub(crate) struct Cascade<'s> {
    /// Sources from highest to lowest priority.
    pub sources: Vec<&'s Levels>,
    cache: [Option<Lvl>; 9],
}

impl<'s> Cascade<'s> {
    pub fn new(sources: Vec<&'s Levels>) -> Cascade<'s> {
        Cascade { sources, cache: Default::default() }
    }

    pub fn level(&mut self, lvl: usize) -> &Lvl {
        let lvl = lvl.min(8);
        if self.cache[lvl].is_none() {
            let mut m = Lvl::default();
            for s in &self.sources {
                m.fill_from(&s[lvl]);
            }
            self.cache[lvl] = Some(m);
        }
        self.cache[lvl].as_ref().unwrap()
    }
}

/// Line widths (pt) of the theme's three line styles (`a:lnStyleLst`), used by `a:lnRef idx`.
pub(crate) fn theme_line_widths(theme_xml: &str) -> [f32; 3] {
    let mut out = [0.75f32, 1.5, 2.25];
    if let Some(doc) = crate::ooxml::parse_xml(theme_xml) {
        if let Some(lst) = descendant(doc.root_element(), "lnStyleLst") {
            for (i, ln) in elements(lst).take(3).enumerate() {
                if let Some(w) = attr_f64(ln, "w") {
                    out[i] = emu_to_pt(w);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::{FontCtx, FontSystem};
    use crate::ooxml::parse_xml;
    use std::sync::Arc;

    #[test]
    fn reads_rtl_and_complex_script_font() {
        let theme = Theme::default();
        let map = ClrMap::default();
        let rd = Reader { cc: ColorCtx { theme: &theme, map: &map }, theme: &theme };
        let mut fonts = FontCtx::new(Arc::new(FontSystem::with_dirs(&[])));
        let doc = parse_xml(r#"<a:lvl1pPr xmlns:a="urn:a" rtl="1" algn="r" marL="12700"><a:defRPr sz="2000"><a:latin typeface="Arial"/><a:cs typeface="Arial Unicode"/></a:defRPr></a:lvl1pPr>"#).unwrap();
        let lvl = rd.level(doc.root_element(), &mut fonts);
        assert_eq!(lvl.p.rtl, Some(true));
        assert_eq!(lvl.p.algn, Some(HAlign::Right));
        assert_eq!(lvl.p.mar_l, Some(1.0));
        assert_eq!(lvl.r.sz, Some(20.0));
        let cs = lvl.r.cs.expect("cs font");
        assert_eq!(fonts.family_name(cs), "Arial Unicode");
        // Lower levels only fill gaps.
        let mut hi = Lvl::default();
        hi.p.rtl = Some(false);
        hi.fill_from(&lvl);
        assert_eq!(hi.p.rtl, Some(false));
        assert_eq!(hi.r.cs, Some(cs));
    }
}
