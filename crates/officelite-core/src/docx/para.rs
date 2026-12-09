//! Paragraph building: run collection (text, fields, breaks, drawings), list markers,
//! custom tab stops and the static (non-paginated) drawing of blocks.

use std::sync::Arc;

use roxmltree::Node;

use super::numbering::map_symbol;
use super::props::{parse_ppr, parse_rpr, Bdr, PProps, RProps, TabStop, TblFmt};
use super::{Block, Dx, Field, FieldKind};
use crate::fonts::FontCtx;
use crate::image::ImageSource;
use crate::ir::{Bullet, Cmd, Color, Dash, HAlign, LineSpacing, Paragraph, Stroke, TextDir, TextSpan, VertAlign};
use crate::ooxml::{attr, attr_f64, child, descendant, elements, emu_to_pt, local, path, resolve_color_in, Rels};
use crate::text::{layout_paragraph, LaidLine, ParaLayout};

/// Where a paragraph is being built.
pub(crate) struct Env<'e> {
    pub rels: &'e Rels,
    pub width: f32,
    /// Table-style formatting of the enclosing cell.
    pub tbl: Option<&'e TblFmt>,
    /// Background of the enclosing cell (for automatic text colour).
    pub fill: Option<Color>,
    pub depth: u8,
}

#[derive(Clone)]
pub(crate) enum ObjKind {
    Image { image: Arc<ImageSource>, crop: Option<[f32; 4]> },
    Box { blocks: Vec<Block>, fill: Option<Color>, stroke: Option<Stroke>, pad: [f32; 4] },
    Group(Vec<(f32, f32, Obj)>),
    Placeholder,
}

/// An inline or floating object (picture, text box, group).
#[derive(Clone)]
pub(crate) struct Obj {
    pub w: f32,
    pub h: f32,
    pub kind: ObjKind,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Rel {
    Page,
    Margin,
    Para,
}

#[derive(Clone, Copy)]
pub(crate) enum Pos {
    Offset(f32),
    /// 0 = left/top, 1 = centre, 2 = right/bottom
    Align(u8),
}

#[derive(Clone)]
pub(crate) struct Float {
    pub obj: Obj,
    pub h_rel: Rel,
    pub h: Pos,
    pub v_rel: Rel,
    pub v: Pos,
    /// Text must not overlap the object's vertical extent.
    pub exclusive: bool,
    pub dist_bottom: f32,
}

#[derive(Clone)]
pub(crate) enum Item {
    Text(ParaLayout),
    /// A row of inline objects, optionally preceded / followed by one line of text on the same line.
    Objs { objs: Vec<Obj>, h: f32, lead: Option<ParaLayout>, trail: Option<ParaLayout> },
    PageBreak,
}

#[derive(Clone)]
pub(crate) struct ParaBlock {
    pub items: Vec<Item>,
    pub before: f32,
    pub after: f32,
    /// Left / right edges of the shading & border box, relative to the content box.
    pub box_left: f32,
    pub box_right_inset: f32,
    pub pad_top: f32,
    pub pad_bottom: f32,
    pub shd: Option<Color>,
    pub borders: [Bdr; 4],
    pub keep_next: bool,
    pub keep_lines: bool,
    pub page_break_before: bool,
    pub widow: bool,
    pub contextual: bool,
    pub style_uid: u32,
    pub align: HAlign,
    pub indent_left: f32,
    pub floats: Vec<Float>,
    /// Sum of item heights plus border padding (no spacing before/after).
    pub height: f32,
}

impl ParaBlock {
    pub fn has_box(&self) -> bool {
        self.shd.is_some() || self.borders.iter().any(|b| b.is_line())
    }
    /// Borders identical to the next paragraph merge into one box.
    pub fn box_sig(&self) -> ([Bdr; 4], f32, f32) {
        (self.borders, self.box_left, self.box_right_inset)
    }
}

enum Seg {
    Text(Vec<TextSpan>),
    Obj(Obj),
    PageBreak,
}

#[derive(Default)]
struct Inl {
    segs: Vec<Seg>,
    cur: Vec<TextSpan>,
    floats: Vec<Float>,
    has_tab: bool,
}

impl Inl {
    fn flush(&mut self) {
        if !self.cur.is_empty() {
            self.segs.push(Seg::Text(std::mem::take(&mut self.cur)));
        }
    }
}

fn length_pt(s: &str) -> Option<f32> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-')).unwrap_or(s.len());
    let v: f32 = s[..split].parse().ok()?;
    Some(match &s[split..] {
        "in" => v * 72.0,
        "cm" => v * 28.3465,
        "mm" => v * 2.83465,
        "px" => v * 0.75,
        "pc" => v * 12.0,
        "emu" => v / 12700.0,
        _ => v,
    })
}

fn css_prop<'s>(style: &'s str, name: &str) -> Option<&'s str> {
    style.split(';').find_map(|kv| {
        let (k, v) = kv.split_once(':')?;
        if k.trim() == name {
            Some(v.trim())
        } else {
            None
        }
    })
}

impl<'a> Dx<'a> {
    pub(crate) fn load_image(&mut self, rels: &Rels, rid: &str) -> Option<Arc<ImageSource>> {
        let part = rels.target(rid)?;
        if let Some(c) = self.images.get(part) {
            return c.clone();
        }
        let img = self.zip.read(part).map(ImageSource::new).map(Arc::new);
        self.images.insert(part.to_string(), img.clone());
        img
    }

    /// Resolve run properties: paragraph base -> character style -> direct formatting.
    fn run_props(&self, ctx: &mut FontCtx, r: Node, base: &RProps) -> RProps {
        let mut rp = *base;
        if let Some(rpr) = child(r, "rPr") {
            if let Some(sid) = child(rpr, "rStyle").and_then(|n| attr(n, "val")) {
                rp.merge(&self.styles.character(sid));
            }
            rp.merge(&parse_rpr(rpr, ctx, &self.theme));
        }
        rp
    }

    fn field_text(&self, kind: FieldKind) -> String {
        match kind {
            FieldKind::Page => super::format_page_number(self.page_no, &self.page_fmt),
            FieldKind::NumPages => {
                if self.page_total > 0 {
                    self.page_total.to_string()
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_inline(&mut self, ctx: &mut FontCtx, node: Node, base: &RProps, link: Option<&Arc<str>>, env: &Env, auto: Color, out: &mut Inl) {
        for el in elements(node) {
            match local(el) {
                "r" => self.collect_run(ctx, el, base, link, env, auto, out),
                "hyperlink" => {
                    let url: Option<Arc<str>> = attr(el, "id").and_then(|id| env.rels.get(id)).filter(|r| r.external).map(|r| Arc::from(r.target.as_str()));
                    self.collect_inline(ctx, el, base, url.as_ref().or(link), env, auto, out);
                }
                "smartTag" | "ins" | "moveTo" | "customXml" | "bdo" | "dir" | "sdtContent" => self.collect_inline(ctx, el, base, link, env, auto, out),
                "sdt" => {
                    if let Some(c) = child(el, "sdtContent") {
                        self.collect_inline(ctx, c, base, link, env, auto, out);
                    }
                }
                "fldSimple" => {
                    let instr = attr(el, "instr").unwrap_or("");
                    match field_kind(instr) {
                        (k @ (FieldKind::Page | FieldKind::NumPages), _) => {
                            let rp = descendant(el, "r").map(|r| self.run_props(ctx, r, base)).unwrap_or(*base);
                            let text = self.field_text(k);
                            if text.is_empty() {
                                self.collect_inline(ctx, el, base, link, env, auto, out);
                            } else {
                                out.cur.push(TextSpan { text, font: rp.font(auto), highlight: rp.highlight.flatten(), link: link.cloned() });
                            }
                        }
                        (FieldKind::Link, url) => self.collect_inline(ctx, el, base, url.as_ref().or(link), env, auto, out),
                        _ => self.collect_inline(ctx, el, base, link, env, auto, out),
                    }
                }
                "AlternateContent" => {
                    if let Some(branch) = pick_alternate(el) {
                        self.collect_inline(ctx, branch, base, link, env, auto, out);
                    }
                }
                "oMath" | "oMathPara" => {
                    // Equations: keep the characters (no 2-D math layout).
                    let mut s = String::new();
                    for t in el.descendants().filter(|d| d.is_element() && local(*d) == "t") {
                        s.push_str(t.text().unwrap_or(""));
                    }
                    if !s.is_empty() {
                        let mut f = base.font(auto);
                        f.italic = true;
                        out.cur.push(TextSpan::new(s, f));
                    }
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_run(&mut self, ctx: &mut FontCtx, r: Node, base: &RProps, link: Option<&Arc<str>>, env: &Env, auto: Color, out: &mut Inl) {
        let rp = self.run_props(ctx, r, base);
        let hidden = rp.vanish == Some(true);
        let caps = rp.caps == Some(true);
        let mut text = String::new();
        let field_link: Option<Arc<str>> = self.fields.iter().rev().find_map(|f| f.link.clone());
        let link = field_link.as_ref().or(link);
        macro_rules! flush_text {
            () => {
                if !text.is_empty() {
                    let t = std::mem::take(&mut text);
                    let t = if caps { t.to_uppercase() } else { t };
                    if rp.cs_run == Some(true) {
                        out.cur.push(TextSpan { text: t, font: rp.font_cs(auto), highlight: rp.highlight.flatten(), link: link.cloned() });
                    } else if t.chars().any(crate::docx::props::is_cs_char) {
                        for (piece, cs) in crate::docx::props::split_cs(&t) {
                            let font = if cs { rp.font_cs(auto) } else { rp.font(auto) };
                            out.cur.push(TextSpan { text: piece.to_string(), font, highlight: rp.highlight.flatten(), link: link.cloned() });
                        }
                    } else {
                        out.cur.push(TextSpan { text: t, font: rp.font(auto), highlight: rp.highlight.flatten(), link: link.cloned() });
                    }
                }
            };
        }
        for el in elements(r) {
            let name = local(el);
            // Complex field bookkeeping comes first: it decides whether text is visible at all.
            match name {
                "fldChar" => {
                    match attr(el, "fldCharType") {
                        Some("begin") => self.fields.push(Field { instr: String::new(), in_result: false, kind: FieldKind::Other, emitted: false, link: None }),
                        Some("separate") => {
                            if let Some(f) = self.fields.last_mut() {
                                f.in_result = true;
                                let (k, url) = field_kind(&f.instr);
                                f.kind = k;
                                f.link = url;
                            }
                        }
                        Some("end") => {
                            if let Some(f) = self.fields.pop() {
                                let kind = if f.in_result { f.kind } else { field_kind(&f.instr).0 };
                                if !f.emitted && matches!(kind, FieldKind::Page | FieldKind::NumPages) && !self.fields.iter().any(|f| !f.in_result) {
                                    text.push_str(&self.field_text(kind));
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                "instrText" => {
                    if let Some(f) = self.fields.last_mut() {
                        if !f.in_result {
                            f.instr.push_str(el.text().unwrap_or(""));
                        }
                    }
                    continue;
                }
                _ => {}
            }
            if hidden || self.fields.iter().any(|f| !f.in_result) {
                continue;
            }
            if let Some(f) = self.fields.last_mut() {
                if matches!(f.kind, FieldKind::Page | FieldKind::NumPages) {
                    if !f.emitted && matches!(name, "t") {
                        let k = f.kind;
                        f.emitted = true;
                        let s = self.field_text(k);
                        if s.is_empty() {
                            // Total not known in this context: fall back to the cached result.
                            text.push_str(el.text().unwrap_or(""));
                        } else {
                            text.push_str(&s);
                        }
                    }
                    continue;
                }
            }
            match name {
                "t" => {
                    let t = el.text().unwrap_or("");
                    if t.contains(['\n', '\r', '\t']) {
                        text.extend(t.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }));
                    } else {
                        text.push_str(t);
                    }
                }
                "tab" | "ptab" => {
                    text.push('\t');
                    out.has_tab = true;
                }
                "br" | "cr" => match attr(el, "type") {
                    Some("page") | Some("column") => {
                        flush_text!();
                        out.flush();
                        out.segs.push(Seg::PageBreak);
                    }
                    _ => text.push('\n'),
                },
                "noBreakHyphen" => text.push('\u{2011}'),
                "sym" => {
                    if let Some(code) = attr(el, "char").and_then(|c| u32::from_str_radix(c, 16).ok()).and_then(char::from_u32) {
                        let font = attr(el, "font").map(|f| f.to_ascii_lowercase());
                        match map_symbol(font.as_deref(), code) {
                            Some(m) => {
                                // Symbol-font glyph: draw the Unicode equivalent with the default font chain.
                                flush_text!();
                                let mut f = rp.font(auto);
                                f.latin = Default::default();
                                f.ea = Default::default();
                                out.cur.push(TextSpan { text: m.to_string(), font: f, highlight: None, link: link.cloned() });
                            }
                            None => text.push(code),
                        }
                    }
                }
                "footnoteReference" | "endnoteReference" => {
                    flush_text!();
                    self.note_no += 1;
                    let mut f = rp.font(auto);
                    f.vert_align = VertAlign::Superscript;
                    out.cur.push(TextSpan::new(self.note_no.to_string(), f));
                }
                "drawing" => {
                    flush_text!();
                    self.collect_drawing(ctx, el, env, out);
                }
                "pict" | "object" => {
                    flush_text!();
                    self.collect_vml(ctx, el, env, out);
                }
                "AlternateContent" => {
                    flush_text!();
                    if let Some(branch) = pick_alternate(el) {
                        for d in elements(branch) {
                            match local(d) {
                                "drawing" => self.collect_drawing(ctx, d, env, out),
                                "pict" | "object" => self.collect_vml(ctx, d, env, out),
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        flush_text!();
    }

    /// Build the object described by a DrawingML graphic (`pic:pic`, `wps:wsp`, `wpg:wgp`).
    fn graphic_obj(&mut self, ctx: &mut FontCtx, node: Node, w: f32, h: f32, env: &Env) -> Option<Obj> {
        match local(node) {
            "pic" => {
                let blip_fill = child(node, "blipFill")?;
                let rid = child(blip_fill, "blip").and_then(|b| attr(b, "embed"))?;
                let image = self.load_image(env.rels, rid)?;
                let crop = child(blip_fill, "srcRect").map(|s| {
                    let f = |a: &str| (attr_f64(s, a).unwrap_or(0.0) / 100000.0) as f32;
                    [f("l"), f("t"), f("r"), f("b")]
                });
                Some(Obj { w, h, kind: ObjKind::Image { image, crop } })
            }
            "wsp" => {
                let sp_pr = child(node, "spPr");
                let fill = sp_pr.and_then(|s| child(s, "solidFill")).and_then(|f| resolve_color_in(Some(f), &self.theme, None));
                let stroke = sp_pr.and_then(|s| child(s, "ln")).filter(|ln| child(*ln, "noFill").is_none()).and_then(|ln| {
                    let col = resolve_color_in(child(ln, "solidFill"), &self.theme, None)?;
                    Some(Stroke { color: col, width: attr_f64(ln, "w").map(emu_to_pt).unwrap_or(0.75).max(0.25), dash: if child(ln, "prstDash").is_some() { Dash::Dashed } else { Dash::Solid } })
                });
                let body = child(node, "bodyPr");
                let ins = |a: &str, d: f32| body.and_then(|b| attr_f64(b, a)).map(emu_to_pt).unwrap_or(d);
                let pad = [ins("lIns", 7.2), ins("tIns", 3.6), ins("rIns", 7.2), ins("bIns", 3.6)];
                let mut blocks = Vec::new();
                if let Some(content) = path(node, &["txbx", "txbxContent"]) {
                    if env.depth < 6 {
                        let sub = Env { rels: env.rels, width: (w - pad[0] - pad[2]).max(20.0), tbl: None, fill, depth: env.depth + 1 };
                        blocks = self.build_blocks(ctx, content, &sub);
                    }
                }
                if blocks.is_empty() && fill.is_none() && stroke.is_none() {
                    return None;
                }
                Some(Obj { w, h, kind: ObjKind::Box { blocks, fill, stroke, pad } })
            }
            "wgp" | "grpSp" => {
                let xfrm = path(node, &["grpSpPr", "xfrm"]);
                let g = |n: &str, a: &str| xfrm.and_then(|x| child(x, n)).and_then(|c| attr_f64(c, a)).map(emu_to_pt);
                let (cx0, cy0) = (g("chOff", "x").unwrap_or(0.0), g("chOff", "y").unwrap_or(0.0));
                let (cw, chh) = (g("chExt", "cx").filter(|v| *v > 0.0).unwrap_or(w), g("chExt", "cy").filter(|v| *v > 0.0).unwrap_or(h));
                let (sx, sy) = (w / cw, h / chh);
                let mut kids = Vec::new();
                for c in elements(node) {
                    if !matches!(local(c), "pic" | "wsp" | "grpSp") || env.depth >= 6 {
                        continue;
                    }
                    let cx = path(c, &[if local(c) == "grpSp" { "grpSpPr" } else { "spPr" }, "xfrm"]);
                    let v = |n: &str, a: &str| cx.and_then(|x| child(x, n)).and_then(|k| attr_f64(k, a)).map(emu_to_pt).unwrap_or(0.0);
                    let (kw, kh) = (v("ext", "cx") * sx, v("ext", "cy") * sy);
                    let sub = Env { rels: env.rels, width: env.width, tbl: None, fill: None, depth: env.depth + 1 };
                    if let Some(o) = self.graphic_obj(ctx, c, kw, kh, &sub) {
                        kids.push(((v("off", "x") - cx0) * sx, (v("off", "y") - cy0) * sy, o));
                    }
                }
                if kids.is_empty() {
                    None
                } else {
                    Some(Obj { w, h, kind: ObjKind::Group(kids) })
                }
            }
            _ => None,
        }
    }

    fn collect_drawing(&mut self, ctx: &mut FontCtx, drawing: Node, env: &Env, out: &mut Inl) {
        for holder in elements(drawing) {
            let kind = local(holder);
            if kind != "inline" && kind != "anchor" {
                continue;
            }
            let ext = child(holder, "extent");
            let w = ext.and_then(|e| attr_f64(e, "cx")).map(emu_to_pt).unwrap_or(0.0);
            let h = ext.and_then(|e| attr_f64(e, "cy")).map(emu_to_pt).unwrap_or(0.0);
            if w <= 0.5 || h <= 0.5 {
                continue;
            }
            let Some(data) = path(holder, &["graphic", "graphicData"]) else { continue };
            let obj = elements(data).find_map(|g| self.graphic_obj(ctx, g, w, h, env)).unwrap_or(Obj { w, h, kind: ObjKind::Placeholder });
            if kind == "inline" {
                out.flush();
                out.segs.push(Seg::Obj(obj));
                continue;
            }
            // Floating object.
            let wrap = elements(holder).map(local).find(|n| n.starts_with("wrap")).unwrap_or("wrapNone");
            let pos = |n: &str| -> (Rel, Pos) {
                let Some(p) = child(holder, n) else { return (Rel::Para, Pos::Offset(0.0)) };
                let rel = match attr(p, "relativeFrom") {
                    Some("page") => Rel::Page,
                    Some("margin") | Some("leftMargin") | Some("topMargin") | Some("insideMargin") => Rel::Margin,
                    Some("column") => Rel::Margin,
                    _ => Rel::Para,
                };
                if let Some(a) = child(p, "align").and_then(|a| a.text()) {
                    let k = match a.trim() {
                        "center" => 1,
                        "right" | "bottom" | "outside" => 2,
                        _ => 0,
                    };
                    (rel, Pos::Align(k))
                } else {
                    let off = child(p, "posOffset").and_then(|o| o.text()).and_then(|t| t.trim().parse::<f64>().ok()).map(emu_to_pt).unwrap_or(0.0);
                    (rel, Pos::Offset(off))
                }
            };
            let (h_rel, hp) = pos("positionH");
            let (v_rel, vp) = pos("positionV");
            // Horizontal "paragraph" does not exist: character/column-relative -> margin.
            let h_rel = if h_rel == Rel::Para { Rel::Margin } else { h_rel };
            out.floats.push(Float {
                obj,
                h_rel,
                h: hp,
                v_rel,
                v: vp,
                exclusive: wrap != "wrapNone",
                dist_bottom: attr_f64(holder, "distB").map(emu_to_pt).unwrap_or(0.0),
            });
        }
    }

    fn collect_vml(&mut self, ctx: &mut FontCtx, pict: Node, env: &Env, out: &mut Inl) {
        for shape in pict.descendants().filter(|d| d.is_element() && matches!(local(*d), "shape" | "rect" | "roundrect")) {
            let style = attr(shape, "style").unwrap_or("");
            let w = css_prop(style, "width").and_then(length_pt).unwrap_or(0.0);
            let h = css_prop(style, "height").and_then(length_pt).unwrap_or(0.0);
            if let Some(rid) = child(shape, "imagedata").and_then(|i| attr(i, "id")) {
                if let Some(image) = self.load_image(env.rels, rid) {
                    let (w, h) = if w > 0.5 && h > 0.5 { (w, h) } else { image.natural_size_pt().unwrap_or((200.0, 140.0)) };
                    out.flush();
                    out.segs.push(Seg::Obj(Obj { w, h, kind: ObjKind::Image { image, crop: None } }));
                }
            } else if let Some(content) = path(shape, &["textbox", "txbxContent"]) {
                if env.depth < 6 && w > 10.0 {
                    let pad = [7.2, 3.6, 7.2, 3.6];
                    let sub = Env { rels: env.rels, width: (w - 14.4).max(20.0), tbl: None, fill: None, depth: env.depth + 1 };
                    let blocks = self.build_blocks(ctx, content, &sub);
                    let stroke = if attr(shape, "stroked") == Some("f") { None } else { Some(Stroke::solid(Color::BLACK, 0.75)) };
                    let fill = attr(shape, "fillcolor").and_then(|c| Color::from_hex(c.split_whitespace().next().unwrap_or("")));
                    let hh = h.max(super::blocks_height(&blocks) + 7.2);
                    out.flush();
                    out.segs.push(Seg::Obj(Obj { w, h: hh, kind: ObjKind::Box { blocks, fill, stroke, pad } }));
                }
            }
        }
    }

    /// Build one paragraph for a column of `env.width` points.
    pub(crate) fn build_para(&mut self, ctx: &mut FontCtx, p: Node, env: &Env) -> ParaBlock {
        let ppr_node = child(p, "pPr");
        let style_id = ppr_node.and_then(|n| child(n, "pStyle")).and_then(|n| attr(n, "val"));
        let style = self.styles.para(style_id);
        let line_unit = if self.grid_pitch > 0.0 { self.grid_pitch } else { 12.0 };
        let direct = ppr_node.map(|n| parse_ppr(n, &self.theme, line_unit, self.char_unit)).unwrap_or_default();

        let mut pp: PProps = self.styles.doc_p.clone();
        if let Some(t) = env.tbl {
            pp.merge(&t.ppr);
        }
        let num_id = direct.num_id.or(style.ppr.num_id).filter(|n| *n != 0);
        let mut marker = None;
        let mut level_ind: Option<(Option<f32>, Option<f32>)> = None;
        if let Some(nid) = num_id {
            let ilvl = direct.ilvl.or(style.ppr.ilvl).or_else(|| style_id.and_then(|s| self.num.ilvl_for_style(nid, s))).unwrap_or(0);
            level_ind = self.num.level(nid, ilvl).map(|l| (l.ppr.ind_left, l.ppr.first_line));
            marker = self.num.next(nid, ilvl);
        }
        let apply_level = |pp: &mut PProps| {
            if let Some((l, f)) = level_ind {
                if l.is_some() {
                    pp.ind_left = l;
                }
                if f.is_some() {
                    pp.first_line = f;
                }
            }
        };
        if direct.num_id.is_some() {
            pp.merge(&style.ppr);
            apply_level(&mut pp);
        } else {
            apply_level(&mut pp);
            pp.merge(&style.ppr);
        }
        pp.merge(&direct);

        let mut base = self.styles.doc_r;
        if let Some(t) = env.tbl {
            base.merge(&t.rpr);
        }
        base.merge(&style.rpr);
        let mark = match ppr_node.and_then(|n| child(n, "rPr")) {
            Some(r) => {
                let mut m = base;
                if let Some(sid) = child(r, "rStyle").and_then(|n| attr(n, "val")) {
                    m.merge(&self.styles.character(sid));
                }
                m.merged(&parse_rpr(r, ctx, &self.theme))
            }
            None => base,
        };
        let shd = pp.shd.flatten().filter(|c| c.luminance() < 0.9995);
        let auto = match shd.or(env.fill) {
            Some(bg) if bg.luminance() < 0.3 => Color::WHITE,
            _ => Color::BLACK,
        };

        let mut inl = Inl::default();
        self.collect_inline(ctx, p, &base, None, env, auto, &mut inl);
        inl.flush();

        let align = pp.jc.unwrap_or(HAlign::Left);
        let indent_left = pp.ind_left.unwrap_or(0.0);
        let indent_right = pp.ind_right.unwrap_or(0.0);
        let first_line = pp.first_line.unwrap_or(0.0);
        let spacing = pp.line.unwrap_or(LineSpacing::Auto(1.0));
        let grid_pitch = if pp.snap == Some(false) { 0.0 } else { self.grid_pitch };

        let mut bullet = marker.filter(|m| !m.text.is_empty()).map(|m| {
            let mut rp = mark.merged(&m.rpr);
            if m.drop_font {
                rp.latin = None;
                rp.ea = None;
            }
            let mut f = rp.font(auto);
            f.underline = m.rpr.underline.unwrap_or(false);
            f.vert_align = VertAlign::Baseline;
            Bullet { text: m.text, font: Some(f) }
        });

        if inl.segs.is_empty() {
            inl.segs.push(Seg::Text(vec![TextSpan::new("", mark.font(auto))]));
        } else if !inl.segs.iter().any(|s| matches!(s, Seg::Text(_) | Seg::Obj(_))) {
            // Only page breaks: the paragraph mark still occupies a line after the break.
            inl.segs.push(Seg::Text(vec![TextSpan::new("", mark.font(auto))]));
        }

        let width = env.width.max(20.0);
        let mut items: Vec<Item> = Vec::with_capacity(inl.segs.len());
        let mut first_text = true;
        let mut height = 0.0f32;
        let mut pending_objs: Vec<Obj> = Vec::new();
        let flush_objs = |objs: &mut Vec<Obj>, items: &mut Vec<Item>, height: &mut f32| {
            if objs.is_empty() {
                return;
            }
            // Pack objects into rows.
            let avail = (width - indent_left - indent_right).max(20.0);
            let mut row: Vec<Obj> = Vec::new();
            let mut row_w = 0.0f32;
            for mut o in objs.drain(..) {
                if o.w > avail {
                    let k = avail / o.w;
                    scale_obj(&mut o, k);
                }
                if !row.is_empty() && row_w + o.w > avail + 0.5 {
                    let h = row.iter().map(|o| o.h).fold(0.0, f32::max);
                    *height += h;
                    items.push(Item::Objs { objs: std::mem::take(&mut row), h, lead: None, trail: None });
                    row_w = 0.0;
                }
                row_w += o.w;
                row.push(o);
            }
            if !row.is_empty() {
                let h = row.iter().map(|o| o.h).fold(0.0, f32::max);
                *height += h;
                items.push(Item::Objs { objs: row, h, lead: None, trail: None });
            }
        };
        for seg in inl.segs {
            match seg {
                Seg::Obj(o) => pending_objs.push(o),
                Seg::PageBreak => {
                    flush_objs(&mut pending_objs, &mut items, &mut height);
                    items.push(Item::PageBreak);
                }
                Seg::Text(spans) => {
                    if !pending_objs.is_empty() && spans.iter().all(|s| s.text.trim().is_empty()) {
                        continue; // whitespace between pictures
                    }
                    flush_objs(&mut pending_objs, &mut items, &mut height);
                    let para = Paragraph {
                        spans,
                        align,
                        spacing,
                        grid_pitch,
                        space_before: 0.0,
                        space_after: 0.0,
                        indent_left,
                        indent_right,
                        first_line_indent: if first_text { first_line } else { 0.0 },
                        bullet: if first_text { bullet.take() } else { None },
                        dir: if pp.bidi == Some(true) { TextDir::Rtl } else { TextDir::Ltr },
                        tab_width: self.default_tab,
                    };
                    first_text = false;
                    let lay = if inl.has_tab && !pp.tabs.is_empty() && para.bullet.is_none() && para.dir != TextDir::Rtl {
                        layout_tabbed(ctx, &para, width, &pp.tabs, self.default_tab).unwrap_or_else(|| layout_paragraph(ctx, &para, width, 1.0, true))
                    } else {
                        layout_paragraph(ctx, &para, width, 1.0, true)
                    };
                    height += lay.height;
                    items.push(Item::Text(lay));
                }
            }
        }
        flush_objs(&mut pending_objs, &mut items, &mut height);
        let avail = (width - indent_left - indent_right).max(20.0);
        let items = merge_inline_rows(items, avail, &mut height);

        let pad = |b: Bdr| match b {
            Bdr::Line { width, space, .. } => width + space,
            _ => 0.0,
        };
        let (pad_top, pad_bottom) = (pad(pp.borders[0]), pad(pp.borders[2]));
        let box_left = indent_left + first_line.min(0.0) - pad(pp.borders[1]);
        let box_right_inset = indent_right - pad(pp.borders[3]);
        ParaBlock {
            items,
            before: pp.before.unwrap_or(0.0),
            after: pp.after.unwrap_or(0.0),
            box_left,
            box_right_inset,
            pad_top,
            pad_bottom,
            shd,
            borders: pp.borders,
            keep_next: pp.keep_next.unwrap_or(false),
            keep_lines: pp.keep_lines.unwrap_or(false),
            page_break_before: pp.page_break_before.unwrap_or(false),
            widow: pp.widow.unwrap_or(true),
            contextual: pp.contextual.unwrap_or(false),
            style_uid: style.uid,
            align,
            indent_left,
            floats: inl.floats,
            height: height + pad_top + pad_bottom,
        }
    }
}

pub(crate) fn scale_obj(o: &mut Obj, k: f32) {
    o.w *= k;
    o.h *= k;
    if let ObjKind::Group(kids) = &mut o.kind {
        for (x, y, c) in kids.iter_mut() {
            *x *= k;
            *y *= k;
            scale_obj(c, k);
        }
    }
}

/// `mc:AlternateContent`: take the Choice when it only needs namespaces we understand, else the Fallback.
fn pick_alternate<'n, 'i>(ac: Node<'n, 'i>) -> Option<Node<'n, 'i>> {
    for c in elements(ac) {
        if local(c) == "Choice" {
            let req = attr(c, "Requires").unwrap_or("");
            if req.split_whitespace().all(|r| matches!(r, "wps" | "wpg" | "wp14" | "w14" | "w15" | "w16" | "w16se" | "wpc" | "w16cid" | "w16cex" | "w16sdtdh")) {
                return Some(c);
            }
        }
    }
    child(ac, "Fallback")
}

/// Classify a field instruction. Returns the kind and, for HYPERLINK fields, the URL.
pub(crate) fn field_kind(instr: &str) -> (FieldKind, Option<Arc<str>>) {
    let t = instr.trim();
    let word = t.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
    match word.as_str() {
        "PAGE" => (FieldKind::Page, None),
        "NUMPAGES" | "SECTIONPAGES" => (FieldKind::NumPages, None),
        "HYPERLINK" => {
            let rest = t[word.len()..].trim();
            if rest.starts_with("\\l") {
                return (FieldKind::Other, None);
            }
            let url = rest.split('"').nth(1).filter(|u| !u.is_empty()).map(Arc::from);
            match url {
                Some(u) => (FieldKind::Link, Some(u)),
                None => (FieldKind::Other, None),
            }
        }
        _ => (FieldKind::Other, None),
    }
}

/// Single-line layout honouring custom tab stops (centre / right tabs, dot leaders).
/// Returns `None` when the content does not fit on one line (caller falls back to normal wrapping).
fn layout_tabbed(ctx: &mut FontCtx, para: &Paragraph, width: f32, tabs: &[TabStop], default_tab: f32) -> Option<ParaLayout> {
    if para.spans.iter().any(|s| s.text.contains('\n')) {
        return None;
    }
    let mut stops: Vec<TabStop> = tabs.to_vec();
    stops.sort_by(|a, b| a.pos.total_cmp(&b.pos));
    // Split into tab-separated segments.
    let mut segs: Vec<Vec<TextSpan>> = vec![Vec::new()];
    for sp in &para.spans {
        let mut first = true;
        for piece in sp.text.split('\t') {
            if !first {
                segs.push(Vec::new());
            }
            first = false;
            if !piece.is_empty() {
                segs.last_mut().unwrap().push(TextSpan { text: piece.to_string(), font: sp.font, highlight: sp.highlight, link: sp.link.clone() });
            }
        }
    }
    let default_font = para.spans.first().map(|s| s.font).unwrap_or_default();
    let mk = |spans: Vec<TextSpan>| Paragraph { spans, align: HAlign::Left, spacing: para.spacing, grid_pitch: para.grid_pitch, tab_width: para.tab_width, dir: para.dir, ..Default::default() };
    let mut line = LaidLine::default();
    let mut cur_x = para.indent_left + para.first_line_indent;
    let mut last_font = default_font;
    for (k, spans) in segs.into_iter().enumerate() {
        if let Some(f) = spans.first() {
            last_font = f.font;
        }
        let spans = if spans.is_empty() { vec![TextSpan::new("", last_font)] } else { spans };
        let mut lay = layout_paragraph(ctx, &mk(spans), 1.0e6, 1.0, false);
        let l = lay.lines.pop()?;
        let mut x = cur_x;
        if k > 0 {
            let stop = stops.iter().find(|s| s.pos > cur_x + 0.5).copied();
            let (pos, kind, leader) = match stop {
                // Explicit stops are honoured even beyond the right margin (as Word and LibreOffice do).
                Some(s) => (s.pos, s.kind, s.leader),
                None => {
                    let d = if default_tab > 1.0 { default_tab } else { 36.0 };
                    (((cur_x / d).floor() + 1.0) * d, 0, false)
                }
            };
            x = match kind {
                1 => pos - l.width * 0.5,
                2 => pos - l.width,
                _ => pos,
            }
            .max(cur_x);
            if leader && x - cur_x > 6.0 {
                let mut df = last_font;
                df.underline = false;
                df.strike = false;
                let dot_w = ctx.measure(".", &df).max(0.5);
                let n = ((x - cur_x - 2.0) / dot_w).floor() as usize;
                if n > 0 && n < 2000 {
                    let mut dl = layout_paragraph(ctx, &mk(vec![TextSpan::new(".".repeat(n), df)]), 1.0e6, 1.0, false);
                    if let Some(dots) = dl.lines.pop() {
                        let shift = x - 1.0 - dots.width;
                        for mut r in dots.runs {
                            r.x += shift;
                            line.runs.push(r);
                        }
                    }
                }
            }
        }
        for mut r in l.runs {
            r.x += x;
            line.runs.push(r);
        }
        if l.height > line.height {
            line.height = l.height;
            line.baseline = l.baseline;
        }
        cur_x = x + l.width;
    }
    // Text running past the last explicit stop into the margin means the line really overflows.
    let last_stop = stops.last().map(|s| s.pos).unwrap_or(0.0);
    if cur_x > (width - para.indent_right).max(last_stop) + 1.0 {
        return None;
    }
    line.width = cur_x;
    let height = line.height;
    Some(ParaLayout { lines: vec![line], height })
}

// ---------------------------------------------------------------- static drawing (cells, headers, text boxes)

pub(crate) fn border_stroke(b: Bdr) -> Option<Stroke> {
    match b {
        Bdr::Line { width, color, dashed, double, .. } => Some(Stroke { color, width: if double { width / 3.0 } else { width }, dash: if dashed { Dash::Dashed } else { Dash::Solid } }),
        _ => None,
    }
}

/// Draw one border line; doubles are drawn as two parallel thin lines.
pub(crate) fn draw_border(cmds: &mut Vec<Cmd>, b: Bdr, x1: f32, y1: f32, x2: f32, y2: f32) {
    let Some(stroke) = border_stroke(b) else { return };
    if let Bdr::Line { double: true, width, .. } = b {
        let off = width / 3.0;
        let (dx, dy) = if (y1 - y2).abs() < 0.01 { (0.0, off) } else { (off, 0.0) };
        cmds.push(Cmd::Line { x1: x1 - dx, y1: y1 - dy, x2: x2 - dx, y2: y2 - dy, stroke });
        cmds.push(Cmd::Line { x1: x1 + dx, y1: y1 + dy, x2: x2 + dx, y2: y2 + dy, stroke });
    } else {
        cmds.push(Cmd::Line { x1, y1, x2, y2, stroke });
    }
}

/// Shading and borders of a paragraph fragment spanning `y0..y1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_para_box(cmds: &mut Vec<Cmd>, insert_at: usize, pb: &ParaBlock, x: f32, w: f32, y0: f32, y1: f32, top: bool, bottom: bool) {
    let (l, r) = (x + pb.box_left, x + w - pb.box_right_inset);
    if let Some(c) = pb.shd {
        cmds.insert(insert_at.min(cmds.len()), Cmd::Rect { x: l, y: y0, w: r - l, h: y1 - y0, fill: Some(c), stroke: None, radius: 0.0 });
    }
    let half = |b: Bdr| b.width() * 0.5;
    if top {
        draw_border(cmds, pb.borders[0], l, y0 + half(pb.borders[0]), r, y0 + half(pb.borders[0]));
    }
    if bottom {
        draw_border(cmds, pb.borders[2], l, y1 - half(pb.borders[2]), r, y1 - half(pb.borders[2]));
    }
    draw_border(cmds, pb.borders[1], l + half(pb.borders[1]), y0, l + half(pb.borders[1]), y1);
    draw_border(cmds, pb.borders[3], r - half(pb.borders[3]), y0, r - half(pb.borders[3]), y1);
}

pub(crate) fn draw_obj(cmds: &mut Vec<Cmd>, o: Obj, x: f32, y: f32) {
    match o.kind {
        ObjKind::Image { image, crop } => cmds.push(Cmd::Image { x, y, w: o.w, h: o.h, image, crop }),
        ObjKind::Box { blocks, fill, stroke, pad } => {
            if fill.is_some() || stroke.is_some() {
                cmds.push(Cmd::Rect { x, y, w: o.w, h: o.h, fill, stroke, radius: 0.0 });
            }
            super::draw_blocks(blocks, x + pad[0], y + pad[1], (o.w - pad[0] - pad[2]).max(1.0), cmds);
        }
        ObjKind::Group(kids) => {
            for (dx, dy, k) in kids {
                draw_obj(cmds, k, x + dx, y + dy);
            }
        }
        ObjKind::Placeholder => cmds.push(Cmd::Rect { x, y, w: o.w, h: o.h, fill: None, stroke: Some(Stroke::solid(Color::rgb(0.8, 0.8, 0.8), 0.5)), radius: 0.0 }),
    }
}

fn line_extent(l: &ParaLayout) -> (f32, f32) {
    let line = &l.lines[0];
    let x0 = line.runs.iter().map(|r| r.x).fold(f32::MAX, f32::min);
    let x1 = line.runs.iter().map(|r| r.x + r.width).fold(0.0f32, f32::max);
    if x0 == f32::MAX {
        (0.0, 0.0)
    } else {
        (x0, x1)
    }
}

/// Ascent and descent of the text lines that share a row with inline objects.
fn row_text_metrics(lead: &Option<ParaLayout>, trail: &Option<ParaLayout>) -> (f32, f32) {
    let mut asc = 0.0f32;
    let mut desc = 0.0f32;
    for l in [lead, trail].into_iter().flatten() {
        let line = &l.lines[0];
        asc = asc.max(line.baseline);
        desc = desc.max(line.height - line.baseline);
    }
    (asc, desc)
}

/// Merge single text lines with an adjacent object row when they fit on one line
/// (Word puts inline pictures on the text baseline).
fn merge_inline_rows(items: Vec<Item>, avail: f32, height: &mut f32) -> Vec<Item> {
    if !items.iter().any(|i| matches!(i, Item::Objs { .. })) {
        return items;
    }
    let one_line = |i: &Item| matches!(i, Item::Text(l) if l.lines.len() == 1 && !l.lines[0].runs.is_empty());
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    let mut it = items.into_iter().peekable();
    while let Some(item) = it.next() {
        match item {
            Item::Objs { objs, h, mut lead, mut trail } => {
                let objs_w: f32 = objs.iter().map(|o| o.w).sum();
                let old_h = h + lead.as_ref().map(|l| l.height).unwrap_or(0.0);
                // Leading text: the previous item if it is a single line.
                if lead.is_none() && out.last().map(one_line).unwrap_or(false) {
                    if let Some(Item::Text(l)) = out.last() {
                        let (_, x1) = line_extent(l);
                        if x1 + objs_w <= avail + 0.5 {
                            if let Some(Item::Text(l)) = out.pop() {
                                *height -= l.height;
                                lead = Some(l);
                            }
                        }
                    }
                }
                let used = lead.as_ref().map(|l| line_extent(l).1).unwrap_or(0.0) + objs_w;
                if trail.is_none() && it.peek().map(one_line).unwrap_or(false) {
                    if let Some(Item::Text(l)) = it.peek() {
                        let (x0, x1) = line_extent(l);
                        if used + (x1 - x0) <= avail + 0.5 {
                            if let Some(Item::Text(l)) = it.next() {
                                *height -= l.height;
                                trail = Some(l);
                            }
                        }
                    }
                }
                let _ = old_h;
                let (asc, desc) = row_text_metrics(&lead, &trail);
                let row_h = if lead.is_some() || trail.is_some() { h.max(asc) + desc } else { h };
                *height += row_h - h;
                out.push(Item::Objs { objs, h: row_h, lead, trail });
            }
            other => out.push(other),
        }
    }
    out
}

/// Draw a row of inline objects (plus text sharing the line) honouring the paragraph alignment.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_obj_row(cmds: &mut Vec<Cmd>, objs: Vec<Obj>, row_h: f32, lead: Option<ParaLayout>, trail: Option<ParaLayout>, pb_align: HAlign, indent_left: f32, indent_right: f32, x: f32, y: f32, w: f32) {
    let objs_w: f32 = objs.iter().map(|o| o.w).sum();
    let (asc, desc) = row_text_metrics(&lead, &trail);
    let has_text = lead.is_some() || trail.is_some();
    // Bottom of the pictures = text baseline.
    let base = if has_text { y + row_h - desc } else { y + row_h };
    let lead_ext = lead.as_ref().map(line_extent);
    let trail_ext = trail.as_ref().map(line_extent);
    let lead_w = lead_ext.map(|(a, b)| b - a).unwrap_or(0.0);
    let trail_w = trail_ext.map(|(a, b)| b - a).unwrap_or(0.0);
    let total = lead_w + objs_w + trail_w;
    let avail = w - indent_left - indent_right;
    let start = match lead_ext {
        // Leading text keeps its own (first-line / bullet) indentation when left aligned.
        Some((a, _)) if pb_align == HAlign::Left || pb_align == HAlign::Justify => a,
        _ => {
            indent_left
                + match pb_align {
                    HAlign::Center => ((avail - total) * 0.5).max(0.0),
                    HAlign::Right => (avail - total).max(0.0),
                    _ => 0.0,
                }
        }
    };
    let mut px = x + start;
    let _ = asc;
    if let (Some(mut l), Some((a, _))) = (lead, lead_ext) {
        let shift = start - a;
        for r in l.lines[0].runs.iter_mut() {
            r.x += shift;
        }
        let top = base - l.lines[0].baseline;
        cmds.push(Cmd::LaidText { x, y: top, layout: Box::new(l) });
        px += lead_w;
    }
    for o in objs {
        let (ow, oh) = (o.w, o.h);
        draw_obj(cmds, o, px, base - oh);
        px += ow;
    }
    if let (Some(mut t), Some((a, _))) = (trail, trail_ext) {
        let shift = (px - x) - a;
        for r in t.lines[0].runs.iter_mut() {
            r.x += shift;
        }
        let top = base - t.lines[0].baseline;
        cmds.push(Cmd::LaidText { x, y: top, layout: Box::new(t) });
    }
}

/// Draw a paragraph at a fixed position (no pagination). Returns its height (without spacing).
pub(crate) fn draw_para(pb: ParaBlock, x: f32, y: f32, w: f32, cmds: &mut Vec<Cmd>) -> f32 {
    let start = cmds.len();
    let mut cy = y + pb.pad_top;
    let mut pb = pb;
    let items = std::mem::take(&mut pb.items);
    let floats = std::mem::take(&mut pb.floats);
    for f in floats {
        let fx = match f.h {
            Pos::Offset(o) => x + o,
            Pos::Align(k) => x + (w - f.obj.w) * 0.5 * k as f32,
        };
        let fy = match f.v {
            Pos::Offset(o) => y + o,
            Pos::Align(_) => y,
        };
        draw_obj(cmds, f.obj, fx, fy);
    }
    for it in items {
        match it {
            Item::Text(lay) => {
                let h = lay.height;
                cmds.push(Cmd::LaidText { x, y: cy, layout: Box::new(lay) });
                cy += h;
            }
            Item::Objs { objs, h, lead, trail } => {
                draw_obj_row(cmds, objs, h, lead, trail, pb.align, pb.indent_left, pb.box_right_inset.max(0.0), x, cy, w);
                cy += h;
            }
            Item::PageBreak => {}
        }
    }
    cy += pb.pad_bottom;
    if pb.has_box() {
        draw_para_box(cmds, start, &pb, x, w, y, cy, true, true);
    }
    cy - y
}

