//! Shape tree rendering: auto shapes, connectors, pictures, groups and graphic frames.

use std::sync::Arc;

use crate::fonts::FontCtx;
use crate::image::ImageSource;
use crate::ir::{Cmd, Color, Dash, PathSeg, Stroke, TextBox, VAlign};
use crate::ooxml::{attr, attr_f64, child, descendant, elements, emu_to_pt, local, parse_xml, path, Rels, Theme};
use crate::zip::Zip;

use super::color::{ClrMap, ColorCtx};
use super::geom::{self, Adj, Geom, LineEnd, Outline};
use super::style::{placeholder_of, BodyProps, Cascade, Levels, PhInfo, Reader, StyleCtx, Vert, Xfrm};
use super::text::TextEnv;
use super::{rid, Deck, ImageCache, N};

/// Maps EMU coordinates of the current (group) coordinate space to page points.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Xf {
    pub sx: f32,
    pub sy: f32,
    pub ox: f32,
    pub oy: f32,
}

impl Xf {
    pub fn identity() -> Xf {
        Xf { sx: 1.0 / 12700.0, sy: 1.0 / 12700.0, ox: 0.0, oy: 0.0 }
    }

    pub fn rect(&self, x: &Xfrm) -> (f32, f32, f32, f32) {
        (self.ox + x.x as f32 * self.sx, self.oy + x.y as f32 * self.sy, x.cx as f32 * self.sx, x.cy as f32 * self.sy)
    }
}

/// Load (and cache) an image part.
pub(crate) fn load_image(zip: &Zip, cache: &mut ImageCache, part: &str) -> Option<Arc<ImageSource>> {
    if let Some(v) = cache.get(part) {
        return v.clone();
    }
    let img = zip.read(part).map(|data| Arc::new(ImageSource::new(data)));
    cache.insert(part.to_string(), img.clone());
    img
}

/// Entry `idx` of the theme style matrix (`1..=999` = `a:fillStyleLst`, `1001..` = `a:bgFillStyleLst`)
/// as a flat colour, with `phClr` = `ph`. Outer `None` = no such entry; `Some(None)` = no fill.
pub(crate) fn style_list_fill(fmt: Option<N>, idx: usize, cc: &ColorCtx, ph: Option<Color>) -> Option<Option<Color>> {
    if idx == 0 {
        return Some(None);
    }
    let (list, i) = if idx >= 1001 { ("bgFillStyleLst", idx - 1001) } else { ("fillStyleLst", idx - 1) };
    let entry = elements(child(fmt?, list)?).nth(i)?;
    match local(entry) {
        "noFill" => Some(None),
        "solidFill" | "gradFill" | "pattFill" => Some(cc.fill_element(entry, ph).or(ph)),
        // Picture / group fills in a theme style: keep the placeholder colour.
        _ => Some(ph),
    }
}

/// `a:srcRect` -> crop fractions (left, top, right, bottom).
pub(crate) fn src_rect(n: Option<N>) -> Option<[f32; 4]> {
    let n = n?;
    let f = |a: &str| (attr_f64(n, a).unwrap_or(0.0) / 100000.0) as f32;
    let c = [f("l"), f("t"), f("r"), f("b")];
    if c.iter().all(|v| v.abs() < 0.0005) {
        None
    } else {
        Some(c)
    }
}

enum Fill<'a> {
    Unset,
    None,
    Solid(Color),
    Blip(N<'a>),
}

#[derive(Clone, Copy, Default)]
struct LineSpec {
    stroke: Option<Stroke>,
    head: Option<LineEnd>,
    tail: Option<LineEnd>,
}

fn shade(c: Color, amount: f32) -> Color {
    if amount < 0.0 {
        let k = 1.0 + amount;
        Color { r: c.r * k, g: c.g * k, b: c.b * k, a: c.a }
    } else if amount > 0.0 {
        Color { r: c.r + (1.0 - c.r) * amount, g: c.g + (1.0 - c.g) * amount, b: c.b + (1.0 - c.b) * amount, a: c.a }
    } else {
        c
    }
}

fn translate(segs: &[PathSeg], dx: f32, dy: f32) -> Vec<PathSeg> {
    segs.iter()
        .map(|s| match *s {
            PathSeg::MoveTo(x, y) => PathSeg::MoveTo(x + dx, y + dy),
            PathSeg::LineTo(x, y) => PathSeg::LineTo(x + dx, y + dy),
            PathSeg::CurveTo(a, b, c, d, e, f) => PathSeg::CurveTo(a + dx, b + dy, c + dx, d + dy, e + dx, f + dy),
            PathSeg::Close => PathSeg::Close,
        })
        .collect()
}

/// State for rendering the shape tree of one part (master, layout or slide).
pub(crate) struct Render<'r, 'd> {
    pub deck: &'r Deck<'d>,
    pub style: &'r StyleCtx,
    pub map: &'r ClrMap,
    pub theme: &'r Theme,
    pub ln_w: [f32; 3],
    /// Theme format scheme (style matrix) for `a:fillRef` / `a:bgRef`.
    pub fmt: Option<N<'d>>,
    pub rels: &'r Rels,
    pub images: &'r mut ImageCache,
    pub ctx: &'r mut FontCtx,
    pub cmds: &'r mut Vec<Cmd>,
    pub slide_no: u32,
    /// Slide shapes inherit from layout placeholders; master/layout placeholders are not drawn.
    pub is_slide: bool,
}

impl<'r, 'd> Render<'r, 'd> {
    pub(crate) fn cc(&self) -> ColorCtx<'r> {
        ColorCtx { theme: self.theme, map: self.map }
    }

    /// Render all shapes that are children of `parent` (`p:spTree`, `p:grpSp`, ...).
    pub(crate) fn tree(&mut self, parent: N, xf: Xf, flips: (bool, bool), grp_fill: Option<Color>, depth: u32) {
        if depth > 24 {
            return;
        }
        for el in elements(parent) {
            match local(el) {
                "sp" | "cxnSp" => self.sp(el, xf, flips, grp_fill),
                "pic" => self.pic(el, xf),
                "grpSp" => self.group(el, xf, flips, grp_fill, depth),
                "graphicFrame" => self.frame(el, xf, flips, depth),
                "AlternateContent" => {
                    // Prefer the fallback (plain pictures / shapes) over extension content we cannot draw.
                    let fb = child(el, "Fallback").filter(|f| elements(*f).next().is_some());
                    if let Some(branch) = fb.or_else(|| child(el, "Choice")) {
                        self.tree(branch, xf, flips, grp_fill, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn group(&mut self, g: N, xf: Xf, flips: (bool, bool), grp_fill: Option<Color>, depth: u32) {
        let pr = child(g, "grpSpPr");
        let cc = self.cc();
        let fill = pr.and_then(|p| elements(p).find_map(|f| cc.fill_element(f, None))).or(grp_fill);
        let xn = pr.and_then(|p| child(p, "xfrm"));
        let Some(x) = Xfrm::read(xn) else {
            self.tree(g, xf, flips, fill, depth + 1);
            return;
        };
        let (gx, gy, gw, gh) = xf.rect(&x);
        let xn = xn.unwrap();
        let ch_off = child(xn, "chOff");
        let ch_ext = child(xn, "chExt");
        let chx = ch_off.and_then(|n| attr_f64(n, "x")).unwrap_or(x.x) as f32;
        let chy = ch_off.and_then(|n| attr_f64(n, "y")).unwrap_or(x.y) as f32;
        let chw = ch_ext.and_then(|n| attr_f64(n, "cx")).unwrap_or(x.cx) as f32;
        let chh = ch_ext.and_then(|n| attr_f64(n, "cy")).unwrap_or(x.cy) as f32;
        let sx = if chw > 0.0 && gw > 0.0 { gw / chw } else { xf.sx };
        let sy = if chh > 0.0 && gh > 0.0 { gh / chh } else { xf.sy };
        let sub = Xf { sx, sy, ox: gx - chx * sx, oy: gy - chy * sy };
        let transformed = x.rot != 0.0 || x.flip_h || x.flip_v;
        if transformed {
            self.cmds.push(Cmd::rotate_flip(x.rot, x.flip_h, x.flip_v, gx + gw / 2.0, gy + gh / 2.0));
        }
        self.tree(g, sub, (flips.0 ^ x.flip_h, flips.1 ^ x.flip_v), fill, depth + 1);
        if transformed {
            self.cmds.push(Cmd::Pop);
        }
    }

    /// Placeholders this shape inherits from (layout, master).
    fn inherited(&self, ph: &Option<(String, u32)>) -> (Option<&'r PhInfo>, Option<&'r PhInfo>) {
        match ph {
            Some((ty, idx)) if self.is_slide => {
                let style: &'r StyleCtx = self.style;
                let l = style.layout_ph(ty, *idx);
                let m = style.master_ph(l.map(|p| p.ty.as_str()).unwrap_or(ty));
                (l, m)
            }
            _ => (None, None),
        }
    }

    fn line_spec(&self, ln: Option<N>, style: Option<N>, is_line: bool, inherited: Option<Option<Stroke>>) -> LineSpec {
        let cc = self.cc();
        // Line from the shape style (`a:lnRef idx` + colour).
        let ln_ref = style.and_then(|s| child(s, "lnRef"));
        let ref_idx = ln_ref.and_then(|r| attr_f64(r, "idx")).unwrap_or(0.0) as usize;
        let ref_color = if ref_idx > 0 { cc.first_in(ln_ref, None) } else { None };
        let ref_width = if ref_idx > 0 { self.ln_w[(ref_idx - 1).min(2)] } else { 0.75 };
        let style_stroke = ref_color.map(|c| Stroke::solid(c, ref_width));
        let Some(ln) = ln else {
            return LineSpec { stroke: inherited.unwrap_or(style_stroke), head: None, tail: None };
        };
        let mut spec = LineSpec { stroke: None, head: LineEnd::read(child(ln, "headEnd")), tail: LineEnd::read(child(ln, "tailEnd")) };
        if child(ln, "noFill").is_some() {
            return spec;
        }
        let explicit = elements(ln).find_map(|f| cc.fill_element(f, ref_color));
        let color = explicit.or(inherited.flatten().map(|s| s.color)).or(ref_color).or(if is_line { Some(Color::BLACK) } else { None });
        let Some(color) = color else { return spec };
        let width = attr_f64(ln, "w").map(emu_to_pt).or(inherited.flatten().map(|s| s.width)).unwrap_or(ref_width);
        let dash = match child(ln, "prstDash").and_then(|d| attr(d, "val")) {
            Some("solid") | None => {
                if child(ln, "custDash").is_some() {
                    Dash::Dashed
                } else {
                    Dash::Solid
                }
            }
            Some(v) if v.to_ascii_lowercase().contains("dash") => Dash::Dashed,
            Some(_) => Dash::Dotted,
        };
        if width > 0.0 {
            spec.stroke = Some(Stroke { color, width: width.max(0.25), dash });
        }
        spec
    }

    fn image_for(&mut self, rel_id: &str) -> Option<Arc<ImageSource>> {
        let part = self.rels.target(rel_id)?;
        load_image(self.deck.zip, self.images, part)
    }

    /// Paint an outline with fill + line (and arrowheads on open paths). Coordinates are page space.
    fn draw_geom(&mut self, geom: &Geom, x: f32, y: f32, w: f32, h: f32, fill: Option<Color>, line: &LineSpec) {
        let stroke = line.stroke;
        match &geom.outline {
            Outline::Rect(r) => {
                if fill.is_some() || stroke.is_some() {
                    self.cmds.push(Cmd::Rect { x, y, w, h, fill, stroke, radius: *r });
                }
            }
            Outline::Ellipse => {
                if fill.is_some() || stroke.is_some() {
                    self.cmds.push(Cmd::Ellipse { cx: x + w / 2.0, cy: y + h / 2.0, rx: w / 2.0, ry: h / 2.0, fill, stroke });
                }
            }
            Outline::Paths(paths) => {
                for p in paths {
                    let f = if p.fill && !geom.is_line { fill.map(|c| shade(c, p.shade)) } else { None };
                    let s = if p.stroke { stroke } else { None };
                    if f.is_none() && s.is_none() {
                        continue;
                    }
                    let mut segs = translate(&p.segs, x, y);
                    let mut heads: Vec<Cmd> = Vec::new();
                    if let (Some(st), true) = (s, line.head.is_some() || line.tail.is_some()) {
                        if let Some(((p0, d0), (p1, d1))) = geom::path_ends(&segs) {
                            let mut add = |end: Option<LineEnd>, tip: (f32, f32), dir: (f32, f32)| {
                                if let Some(e) = end {
                                    let (path, filled) = e.path(tip, dir, st.width);
                                    heads.push(Cmd::Path {
                                        segs: path,
                                        fill: if filled { Some(st.color) } else { None },
                                        stroke: if filled { None } else { Some(Stroke { dash: Dash::Solid, ..st }) },
                                    });
                                }
                            };
                            add(line.head, p0, d0);
                            add(line.tail, p1, d1);
                            let len = ((p1.0 - p0.0).powi(2) + (p1.1 - p0.1).powi(2)).sqrt();
                            let sb0 = line.head.map(|e| e.setback(st.width)).unwrap_or(0.0);
                            let sb1 = line.tail.map(|e| e.setback(st.width)).unwrap_or(0.0);
                            if sb0 + sb1 < len * 0.9 {
                                geom::shorten_ends(&mut segs, sb0, sb1);
                            }
                        }
                    }
                    self.cmds.push(Cmd::Path { segs, fill: f, stroke: s });
                    self.cmds.extend(heads);
                }
            }
        }
    }

    fn sp(&mut self, sp: N, xf: Xf, flips: (bool, bool), grp_fill: Option<Color>) {
        let ph = placeholder_of(sp);
        if ph.is_some() && !self.is_slide {
            return;
        }
        let (lph, mph) = self.inherited(&ph);
        let sp_pr = child(sp, "spPr");
        let own_xfrm = Xfrm::read(sp_pr.and_then(|p| child(p, "xfrm")));
        let Some(xfrm) = own_xfrm.or(lph.and_then(|p| p.xfrm)).or(mph.and_then(|p| p.xfrm)) else { return };
        let (x, y, w, h) = xf.rect(&xfrm);
        let style = child(sp, "style");
        let cc = self.cc();

        let geom = match sp_pr.and_then(|p| child(p, "prstGeom")) {
            Some(pg) => geom::preset(attr(pg, "prst").unwrap_or("rect"), w, h, &Adj::read(pg)),
            None => match sp_pr.and_then(|p| child(p, "custGeom")) {
                Some(cg) => geom::custom(cg, w, h, (xf.sx, xf.sy)),
                None => geom::preset("rect", w, h, &Adj::default()),
            },
        };

        // ---- fill
        let fill_ref = style.and_then(|s| child(s, "fillRef")).filter(|f| attr(*f, "idx") != Some("0"));
        let ref_color = cc.first_in(fill_ref, None);
        // phClr substitution keeps the plain reference colour for explicit fills that use phClr.
        let style_fill = match fill_ref {
            Some(r) => style_list_fill(self.fmt, attr_f64(r, "idx").unwrap_or(0.0) as usize, &cc, ref_color).unwrap_or(ref_color),
            None => None,
        };
        let mut fill = Fill::Unset;
        if let Some(pr) = sp_pr {
            for c in elements(pr) {
                fill = match local(c) {
                    "noFill" => Fill::None,
                    "solidFill" | "gradFill" | "pattFill" => cc.fill_element(c, ref_color).map(Fill::Solid).unwrap_or(Fill::None),
                    "blipFill" => Fill::Blip(c),
                    "grpFill" => grp_fill.map(Fill::Solid).unwrap_or(Fill::None),
                    _ => continue,
                };
                break;
            }
        }
        if matches!(fill, Fill::Unset) {
            let inherited = lph.and_then(|p| p.fill).or(mph.and_then(|p| p.fill));
            fill = match inherited {
                Some(Some(c)) => Fill::Solid(c),
                Some(None) => Fill::None,
                None => style_fill.map(Fill::Solid).unwrap_or(Fill::None),
            };
        }
        let inherited_line = lph.and_then(|p| p.line).or(mph.and_then(|p| p.line));
        let line = self.line_spec(sp_pr.and_then(|p| child(p, "ln")), style, geom.is_line || local(sp) == "cxnSp", inherited_line);

        // ---- geometry
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let transformed = xfrm.rot != 0.0 || xfrm.flip_h || xfrm.flip_v;
        if transformed {
            self.cmds.push(Cmd::rotate_flip(xfrm.rot, xfrm.flip_h, xfrm.flip_v, cx, cy));
        }
        let mut text_bg = None;
        match fill {
            Fill::Solid(c) => {
                text_bg = Some(c);
                self.draw_geom(&geom, x, y, w, h, Some(c), &line);
            }
            Fill::Blip(bf) => {
                let img = child(bf, "blip").and_then(|b| rid(b, "embed")).and_then(|id| self.image_for(id));
                if let Some(image) = img {
                    self.cmds.push(Cmd::Image { x, y, w, h, image, crop: src_rect(child(bf, "srcRect")) });
                }
                self.draw_geom(&geom, x, y, w, h, None, &line);
            }
            _ => self.draw_geom(&geom, x, y, w, h, None, &line),
        }
        if transformed {
            self.cmds.push(Cmd::Pop);
        }
        let _ = text_bg;

        // ---- text
        if let Some(tx) = child(sp, "txBody") {
            // SmartArt drawings position the text separately (`dsp:txXfrm`).
            let (tr, t_rot) = match Xfrm::read(child(sp, "txXfrm")) {
                Some(t) => (xf.rect(&t), t.rot),
                None => ((x, y, w, h), xfrm.rot),
            };
            let mut inset = if child(sp, "txXfrm").is_some() { [0.0; 4] } else { geom.text_inset };
            // The text area follows the mirrored outline (a vertical flip is drawn as a 180° turn of the text).
            if xfrm.flip_h != xfrm.flip_v {
                inset.swap(0, 2);
            }
            self.shape_text(tx, &ph, lph, mph, style, inset, tr, t_rot, xfrm.flip_v, flips);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn shape_text(
        &mut self,
        tx: N,
        ph: &Option<(String, u32)>,
        lph: Option<&'r PhInfo>,
        mph: Option<&'r PhInfo>,
        style: Option<N>,
        inset: [f32; 4],
        rect: (f32, f32, f32, f32),
        rot: f32,
        flip_v: bool,
        flips: (bool, bool),
    ) {
        // Cheap exit for empty placeholders / shapes without text.
        if !tx.descendants().any(|n| n.is_element() && local(n) == "t" && n.text().map(|t| !t.is_empty()).unwrap_or(false))
            && !tx.descendants().any(|n| n.is_element() && local(n) == "fld")
        {
            return;
        }
        let (x, y, w, h) = rect;
        let cc = self.cc();
        let mut body = BodyProps::read(child(tx, "bodyPr"));
        if let Some(l) = lph {
            body.fill_from(&l.body);
        }
        if let Some(m) = mph {
            body.fill_from(&m.body);
        }
        let own: Option<Levels> = {
            let rd = Reader { cc, theme: self.theme };
            rd.levels(child(tx, "lstStyle"), self.ctx)
        };
        let st: &'r StyleCtx = self.style;
        // The shape style's font colour (`p:style/a:fontRef`) beats inherited list styles,
        // but not the shape's own list style or explicit run properties.
        let font_ref = style.and_then(|s| child(s, "fontRef"));
        let ref_color = cc.first_in(font_ref, None);
        let ref_levels: Option<Levels> = ref_color.map(|c| {
            let mut l: Levels = Default::default();
            for lvl in l.iter_mut() {
                lvl.r.color = Some(c);
            }
            l
        });
        let mut sources: Vec<&Levels> = Vec::with_capacity(6);
        if let Some(o) = &own {
            sources.push(o);
        }
        if let Some(r) = &ref_levels {
            sources.push(r);
        }
        if let Some(l) = lph.and_then(|p| p.lst.as_ref()) {
            sources.push(l);
        }
        if let Some(m) = mph.and_then(|p| p.lst.as_ref()) {
            sources.push(m);
        }
        if let Some(t) = st.tx_style(ph.as_ref().map(|p| p.0.as_str())) {
            sources.push(t);
        }
        if let Some(d) = st.deflt.as_ref() {
            sources.push(d);
        }
        let mut casc = Cascade::new(sources);
        let default_color = ref_color.or_else(|| cc.scheme("tx1")).unwrap_or(Color::BLACK);
        let env = TextEnv { default_color, table: Default::default(), ln_reduction: body.autofit.map(|a| a.1).unwrap_or(0.0) };
        let (paras, has_text) = self.paragraphs(tx, &mut casc, &env);
        if !has_text {
            return;
        }
        let ins = [body.ins[0].unwrap_or(7.2), body.ins[1].unwrap_or(3.6), body.ins[2].unwrap_or(7.2), body.ins[3].unwrap_or(3.6)];
        let vert = body.vert.unwrap_or(Vert::Horz);
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let (bw, bh) = if vert == Vert::Horz { (w, h) } else { (h, w) };
        let mut tb = TextBox::new(cx - bw / 2.0, cy - bh / 2.0, bw, bh, paras);
        tb.pad = if vert == Vert::Horz { [ins[0] + inset[0], ins[1] + inset[1], ins[2] + inset[2], ins[3] + inset[3]] } else { ins };
        if bw - tb.pad[0] - tb.pad[2] < 12.0 {
            // Text area of the outline is too narrow to be readable: use the full shape width instead.
            tb.pad[0] = ins[0].min(bw * 0.1);
            tb.pad[2] = ins[2].min(bw * 0.1);
        }
        if bh - tb.pad[1] - tb.pad[3] < 6.0 {
            tb.pad[1] = ins[1].min(bh * 0.1);
            tb.pad[3] = ins[3].min(bh * 0.1);
        }
        tb.valign = body.anchor.unwrap_or(VAlign::Top);
        tb.wrap = body.wrap.unwrap_or(true);
        tb.font_scale = body.autofit.map(|a| a.0).filter(|s| *s > 0.05).unwrap_or(1.0);
        if !tb.wrap && bw - tb.pad[0] - tb.pad[2] < 1.0 {
            // Zero-width auto-sized boxes: give the layout something to centre on.
            tb.x -= 1.0;
            tb.w = tb.pad[0] + tb.pad[2] + 2.0;
        }
        let mut angle = rot + body.rot.unwrap_or(0.0);
        match vert {
            Vert::Vert => angle += 90.0,
            Vert::Vert270 => angle += 270.0,
            Vert::Horz => {}
        }
        if flip_v {
            angle += 180.0;
        }
        let angle = angle.rem_euclid(360.0);
        // Text is never mirrored: cancel the flips of enclosing groups.
        let transformed = angle.abs() > 0.01 || flips.0 || flips.1;
        if transformed {
            self.cmds.push(Cmd::rotate_flip(angle, flips.0, flips.1, cx, cy));
        }
        self.cmds.push(Cmd::TextBox(Box::new(tb)));
        if transformed {
            self.cmds.push(Cmd::Pop);
        }
    }

    pub(crate) fn pic(&mut self, pic: N, xf: Xf) {
        let ph = placeholder_of(pic);
        if ph.is_some() && !self.is_slide {
            return;
        }
        let (lph, mph) = self.inherited(&ph);
        let sp_pr = child(pic, "spPr");
        let Some(xfrm) = Xfrm::read(sp_pr.and_then(|p| child(p, "xfrm"))).or(lph.and_then(|p| p.xfrm)).or(mph.and_then(|p| p.xfrm)) else { return };
        let (x, y, w, h) = xf.rect(&xfrm);
        let Some(bf) = child(pic, "blipFill") else { return };
        let image = child(bf, "blip").and_then(|b| rid(b, "embed")).and_then(|id| self.image_for(id));
        let line = self.line_spec(sp_pr.and_then(|p| child(p, "ln")), child(pic, "style").filter(|_| sp_pr.and_then(|p| child(p, "ln")).is_some()), false, None);
        if image.is_none() && line.stroke.is_none() {
            return;
        }
        let transformed = xfrm.rot != 0.0 || xfrm.flip_h || xfrm.flip_v;
        if transformed {
            self.cmds.push(Cmd::rotate_flip(xfrm.rot, xfrm.flip_h, xfrm.flip_v, x + w / 2.0, y + h / 2.0));
        }
        if let Some(image) = image {
            self.cmds.push(Cmd::Image { x, y, w, h, image, crop: src_rect(child(bf, "srcRect")) });
        }
        if let Some(stroke) = line.stroke {
            self.cmds.push(Cmd::Rect { x, y, w, h, fill: None, stroke: Some(stroke), radius: 0.0 });
        }
        if transformed {
            self.cmds.push(Cmd::Pop);
        }
    }

    fn frame(&mut self, gf: N, xf: Xf, flips: (bool, bool), depth: u32) {
        let ph = placeholder_of(gf);
        if ph.is_some() && !self.is_slide {
            return;
        }
        let (lph, mph) = self.inherited(&ph);
        let Some(xfrm) = Xfrm::read(child(gf, "xfrm")).or(lph.and_then(|p| p.xfrm)).or(mph.and_then(|p| p.xfrm)) else { return };
        let (x, y, w, h) = xf.rect(&xfrm);
        let Some(gd) = path(gf, &["graphic", "graphicData"]) else { return };
        if let Some(tbl) = child(gd, "tbl") {
            self.table(tbl, x, y, w, h, &xf);
        } else if let Some(ch) = child(gd, "chart") {
            let part = rid(ch, "id").and_then(|id| self.rels.target(id)).map(|s| s.to_string());
            if let Some(chart) = part.and_then(|p| self.chart(&p, x, y, w, h)) {
                self.cmds.push(Cmd::Chart(Box::new(chart)));
            }
        } else if let Some(rel_ids) = child(gd, "relIds") {
            self.diagram(rel_ids, x, y, xf, flips, depth);
        } else if let Some(pic) = gd.descendants().find(|n| n.is_element() && local(*n) == "pic") {
            // OLE objects and similar: draw their preview picture.
            self.pic(pic, xf);
        }
    }

    /// SmartArt: render the pre-computed drawing part that Office stores next to the diagram data.
    fn diagram(&mut self, rel_ids: N, x: f32, y: f32, xf: Xf, flips: (bool, bool), depth: u32) {
        let zip = self.deck.zip;
        // The data model names the relationship of its drawing part.
        let drawing_rel = rid(rel_ids, "dm").and_then(|id| self.rels.target(id)).and_then(|p| zip.read_text(p)).and_then(|t| {
            let i = t.find("dataModelExt")?;
            let rest = &t[i..];
            let j = rest.find("relId=\"")? + 7;
            let end = rest[j..].find('"')?;
            Some(rest[j..j + end].to_string())
        });
        let part = drawing_rel.and_then(|id| self.rels.target(&id).map(|s| s.to_string())).or_else(|| self.rels.first_of_type("/diagramDrawing").map(|s| s.to_string()));
        let Some(part) = part else { return };
        let Some(text) = zip.read_text(&part) else { return };
        let Some(doc) = parse_xml(&text) else { return };
        let Some(tree) = descendant(doc.root_element(), "spTree") else { return };
        let rels = Rels::load(zip, &part);
        let mut sub = Render {
            deck: self.deck,
            style: self.style,
            map: self.map,
            theme: self.theme,
            ln_w: self.ln_w,
            fmt: self.fmt,
            rels: &rels,
            images: &mut *self.images,
            ctx: &mut *self.ctx,
            cmds: &mut *self.cmds,
            slide_no: self.slide_no,
            is_slide: false,
        };
        sub.tree(tree, Xf { sx: xf.sx, sy: xf.sy, ox: x, oy: y }, flips, None, depth + 1);
    }
}
