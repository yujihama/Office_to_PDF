//! WordprocessingML (`.docx`) -> paginated [`Page`] stream.
//!
//! The body is processed in one pass: each paragraph / table is resolved against the
//! style sheet, laid out exactly once and placed on the current page, splitting between
//! lines (paragraphs) or rows (tables) when a page is full. Pages are emitted as soon as
//! they are complete, unless a header or footer needs the total page count (NUMPAGES),
//! in which case they are held back until the end.

mod numbering;
mod para;
mod props;
mod table;

use std::sync::Arc;

use roxmltree::{Document, Node};
use rustc_hash::FxHashMap;

use crate::fonts::FontCtx;
use crate::image::ImageSource;
use crate::ir::{Cmd, Page};
use crate::ooxml::{attr, attr_f64, child, children, elements, local, parse_xml, twips_to_pt, Rels, Theme};
use crate::zip::Zip;
use crate::{EmitFn, Error, Options, ParseCtl};

use numbering::Numbering;
use para::{draw_obj, draw_obj_row, draw_para, draw_para_box, scale_obj, Env, Item, ParaBlock, Pos, Rel};
use props::Styles;
use table::{draw_row, draw_table, TableBlock};

#[derive(Clone)]
pub(crate) enum Block {
    Para(Box<ParaBlock>),
    Table(Box<TableBlock>),
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FieldKind {
    Other,
    Page,
    NumPages,
    Link,
}

/// An open complex field (`w:fldChar begin` ... `end`).
pub(crate) struct Field {
    pub instr: String,
    pub in_result: bool,
    pub kind: FieldKind,
    pub emitted: bool,
    pub link: Option<Arc<str>>,
}

/// Document-wide parsing state.
pub(crate) struct Dx<'a> {
    pub zip: &'a Zip<'a>,
    pub theme: Theme,
    pub styles: Styles,
    pub num: Numbering,
    pub default_tab: f32,
    pub images: FxHashMap<String, Option<Arc<ImageSource>>>,
    pub note_no: u32,
    pub fields: Vec<Field>,
    /// Values substituted for PAGE / NUMPAGES fields.
    pub page_no: i32,
    pub page_fmt: String,
    pub page_total: usize,
    /// Document grid line pitch of the current section (0 = none).
    pub grid_pitch: f32,
    /// Width of one character for `*Chars` indents.
    pub char_unit: f32,
}

pub(crate) fn format_page_number(n: i32, fmt: &str) -> String {
    match fmt {
        "" | "decimal" => n.to_string(),
        "numberInDash" => format!("- {} -", n),
        f => numbering::format_number(n, f),
    }
}

/// Block-level children of a container (`w:body`, `w:tc`, `w:hdr`, `w:txbxContent`), looking through
/// content controls and similar wrappers.
fn flatten_blocks<'n, 'i>(node: Node<'n, 'i>, out: &mut Vec<Node<'n, 'i>>, depth: u8) {
    for el in elements(node) {
        match local(el) {
            "p" | "tbl" => out.push(el),
            "sdt" => {
                if let Some(c) = child(el, "sdtContent") {
                    if depth < 16 {
                        flatten_blocks(c, out, depth + 1);
                    }
                }
            }
            "customXml" | "ins" | "moveTo" | "smartTag" => {
                if depth < 16 {
                    flatten_blocks(el, out, depth + 1);
                }
            }
            "AlternateContent" => {
                if let Some(c) = elements(el).find(|c| local(*c) == "Choice").or_else(|| child(el, "Fallback")) {
                    if depth < 16 {
                        flatten_blocks(c, out, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Collapse spacing between consecutive same-style paragraphs that request `contextualSpacing`.
fn apply_contextual(blocks: &mut [Block]) {
    for i in 1..blocks.len() {
        let (a, b) = blocks.split_at_mut(i);
        if let (Block::Para(prev), Block::Para(cur)) = (&mut a[i - 1], &mut b[0]) {
            if prev.style_uid == cur.style_uid {
                if cur.contextual {
                    cur.before = 0.0;
                }
                if prev.contextual {
                    prev.after = 0.0;
                }
            }
        }
    }
}

pub(crate) fn blocks_height(blocks: &[Block]) -> f32 {
    blocks
        .iter()
        .map(|b| match b {
            Block::Para(p) => p.before + p.height + p.after,
            Block::Table(t) => t.height,
        })
        .sum()
}

/// Draw blocks top-down at a fixed position (no pagination). Returns the height used.
pub(crate) fn draw_blocks(blocks: Vec<Block>, x: f32, y: f32, w: f32, cmds: &mut Vec<Cmd>) -> f32 {
    let mut cy = y;
    for b in blocks {
        match b {
            Block::Para(p) => {
                cy += p.before;
                let after = p.after;
                cy += draw_para(*p, x, cy, w, cmds);
                cy += after;
            }
            Block::Table(t) => cy += draw_table(*t, x, cy, cmds),
        }
    }
    cy - y
}

impl<'a> Dx<'a> {
    /// Build all blocks of a container for a column of `env.width` points.
    pub(crate) fn build_blocks(&mut self, ctx: &mut FontCtx, container: Node, env: &Env) -> Vec<Block> {
        let mut nodes = Vec::new();
        flatten_blocks(container, &mut nodes, 0);
        let mut out = Vec::with_capacity(nodes.len());
        for n in nodes {
            if local(n) == "p" {
                out.push(Block::Para(Box::new(self.build_para(ctx, n, env))));
            } else {
                out.push(Block::Table(Box::new(self.build_table(ctx, n, env))));
            }
        }
        apply_contextual(&mut out);
        out
    }
}

// ---------------------------------------------------------------- sections

#[derive(Clone, Copy, PartialEq)]
enum BreakKind {
    NextPage,
    Continuous,
}

#[derive(Clone)]
struct Sect {
    w: f32,
    h: f32,
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
    header_dist: f32,
    footer_dist: f32,
    title_pg: bool,
    /// Header / footer part indices: default, first, even.
    hdr: [Option<usize>; 3],
    ftr: [Option<usize>; 3],
    kind: BreakKind,
    grid: f32,
    pg_start: Option<i32>,
    pg_fmt: String,
}

impl Default for Sect {
    fn default() -> Self {
        Sect {
            w: 612.0,
            h: 792.0,
            top: 72.0,
            right: 72.0,
            bottom: 72.0,
            left: 72.0,
            header_dist: 36.0,
            footer_dist: 36.0,
            title_pg: false,
            hdr: [None; 3],
            ftr: [None; 3],
            kind: BreakKind::NextPage,
            grid: 0.0,
            pg_start: None,
            pg_fmt: String::new(),
        }
    }
}

fn parse_sect(sp: Node, prev: Option<&Sect>, hf_index: &FxHashMap<&str, usize>) -> Sect {
    let mut s = Sect::default();
    if let Some(p) = prev {
        // Headers / footers are inherited from the previous section unless redefined.
        s.hdr = p.hdr;
        s.ftr = p.ftr;
    }
    for el in elements(sp) {
        let tw = |a: &str| attr_f64(el, a).map(twips_to_pt);
        match local(el) {
            "pgSz" => {
                if let (Some(w), Some(h)) = (tw("w"), tw("h")) {
                    if w > 36.0 && h > 36.0 {
                        s.w = w;
                        s.h = h;
                    }
                }
            }
            "pgMar" => {
                let gutter = tw("gutter").unwrap_or(0.0);
                s.top = tw("top").unwrap_or(72.0).abs();
                s.bottom = tw("bottom").unwrap_or(72.0).abs();
                s.left = tw("left").unwrap_or(72.0) + gutter;
                s.right = tw("right").unwrap_or(72.0);
                s.header_dist = tw("header").unwrap_or(36.0);
                s.footer_dist = tw("footer").unwrap_or(36.0);
            }
            "headerReference" | "footerReference" => {
                let slot = match attr(el, "type") {
                    Some("first") => 1,
                    Some("even") => 2,
                    _ => 0,
                };
                let idx = attr(el, "id").and_then(|id| hf_index.get(id)).copied();
                if local(el) == "headerReference" {
                    s.hdr[slot] = idx;
                } else {
                    s.ftr[slot] = idx;
                }
            }
            "titlePg" => s.title_pg = !matches!(attr(el, "val"), Some("0") | Some("false") | Some("off")),
            "type" => {
                if attr(el, "val") == Some("continuous") {
                    s.kind = BreakKind::Continuous;
                }
            }
            "docGrid" => {
                if matches!(attr(el, "type"), Some("lines") | Some("linesAndChars") | Some("snapToChars")) {
                    s.grid = tw("linePitch").unwrap_or(0.0);
                }
            }
            "pgNumType" => {
                s.pg_start = attr_f64(el, "start").map(|v| v as i32);
                s.pg_fmt = attr(el, "fmt").unwrap_or("").to_string();
            }
            _ => {}
        }
    }
    if s.left + s.right > s.w - 36.0 {
        s.left = 36.0;
        s.right = 36.0;
    }
    if s.top + s.bottom > s.h - 36.0 {
        s.top = 36.0;
        s.bottom = 36.0;
    }
    s
}

/// One header / footer part.
struct HfPart<'d> {
    doc: Option<Document<'d>>,
    rels: Rels,
}

struct PageMeta {
    sect: usize,
    number: i32,
    first_in_sect: bool,
    physical: usize,
}

/// The pagination engine.
struct Engine<'a, 'd, 'c, 'e> {
    dx: Dx<'a>,
    ctx: &'c mut FontCtx,
    emit: &'c mut EmitFn<'e>,
    ctl: &'c ParseCtl,
    sects: Vec<Sect>,
    hf: Vec<HfPart<'d>>,
    even_odd: bool,
    buffer_all: bool,
    buffered: Vec<(Page, PageMeta)>,
    hf_heights: FxHashMap<(usize, i32), f32>,
    // current page
    cur_sect: usize,
    cmds: Vec<Cmd>,
    page_w: f32,
    page_h: f32,
    content_x: f32,
    content_w: f32,
    body_top: f32,
    body_bottom: f32,
    y: f32,
    at_top: bool,
    /// Page was started by an explicit break (keeps space-before of the first paragraph).
    hard_top: bool,
    pending_after: f32,
    last_style: u32,
    last_contextual: bool,
    last_box: Option<([props::Bdr; 4], f32, f32)>,
    bands: Vec<(f32, f32)>,
    page_number: i32,
    first_in_sect: bool,
    physical: usize,
    page_open: bool,
}

impl<'a, 'd, 'c, 'e> Engine<'a, 'd, 'c, 'e> {
    fn variant(&self, sect: &Sect, first_in_sect: bool, number: i32, footer: bool) -> Option<usize> {
        let slots = if footer { &sect.ftr } else { &sect.hdr };
        if sect.title_pg && first_in_sect {
            slots[1]
        } else if self.even_odd && number % 2 == 0 {
            slots[2].or(slots[0])
        } else {
            slots[0]
        }
    }

    /// Build the blocks of a header / footer part for the given page number.
    fn build_hf(&mut self, idx: usize, width: f32, number: i32, total: usize, fmt: &str) -> Vec<Block> {
        let part = &self.hf[idx];
        let Some(doc) = &part.doc else { return Vec::new() };
        let saved = std::mem::take(&mut self.dx.fields);
        let (old_no, old_total) = (self.dx.page_no, self.dx.page_total);
        let old_fmt = std::mem::replace(&mut self.dx.page_fmt, fmt.to_string());
        self.dx.page_no = number;
        self.dx.page_total = total;
        let env = Env { rels: &part.rels, width, tbl: None, fill: None, depth: 1 };
        let blocks = self.dx.build_blocks(self.ctx, doc.root_element(), &env);
        self.dx.fields = saved;
        self.dx.page_no = old_no;
        self.dx.page_total = old_total;
        self.dx.page_fmt = old_fmt;
        blocks
    }

    fn hf_height(&mut self, idx: usize, width: f32) -> f32 {
        let key = (idx, width as i32);
        if let Some(h) = self.hf_heights.get(&key) {
            return *h;
        }
        let blocks = self.build_hf(idx, width, 1, 1, "");
        let h = blocks_height(&blocks);
        self.hf_heights.insert(key, h);
        h
    }

    fn start_page(&mut self) {
        let s = self.sects[self.cur_sect].clone();
        self.page_w = s.w;
        self.page_h = s.h;
        self.content_x = s.left;
        self.content_w = (s.w - s.left - s.right).max(36.0);
        self.dx.grid_pitch = s.grid;
        let hdr = self.variant(&s, self.first_in_sect, self.page_number, false);
        let ftr = self.variant(&s, self.first_in_sect, self.page_number, true);
        let hh = hdr.map(|i| self.hf_height(i, self.content_w)).unwrap_or(0.0);
        let fh = ftr.map(|i| self.hf_height(i, self.content_w)).unwrap_or(0.0);
        self.body_top = s.top.max(if hh > 0.0 { s.header_dist + hh } else { 0.0 });
        self.body_bottom = (s.h - s.bottom).min(if fh > 0.0 { s.h - s.footer_dist - fh } else { s.h });
        if self.body_bottom - self.body_top < 72.0 {
            // Degenerate geometry (huge header/footer): fall back to the plain margins.
            self.body_top = s.top.min(s.h * 0.4);
            self.body_bottom = (s.h - s.bottom).max(s.h * 0.6);
        }
        self.y = self.body_top;
        self.at_top = true;
        self.pending_after = 0.0;
        self.last_box = None;
        self.bands.clear();
        self.page_open = true;
        self.dx.page_no = self.page_number;
        self.dx.page_fmt = s.pg_fmt.clone();
    }

    /// Add header and footer to a finished page.
    fn decorate(&mut self, mut page: Page, meta: &PageMeta, total: usize) -> Page {
        let s = self.sects[meta.sect].clone();
        let width = (s.w - s.left - s.right).max(36.0);
        let hdr = self.variant(&s, meta.first_in_sect, meta.number, false);
        let ftr = self.variant(&s, meta.first_in_sect, meta.number, true);
        if hdr.is_none() && ftr.is_none() {
            return page;
        }
        let mut cmds: Vec<Cmd> = Vec::new();
        if let Some(i) = hdr {
            let blocks = self.build_hf(i, width, meta.number, total, &s.pg_fmt);
            draw_blocks(blocks, s.left, s.header_dist, width, &mut cmds);
        }
        if let Some(i) = ftr {
            let blocks = self.build_hf(i, width, meta.number, total, &s.pg_fmt);
            let h = blocks_height(&blocks);
            draw_blocks(blocks, s.left, s.h - s.footer_dist - h, width, &mut cmds);
        }
        if !cmds.is_empty() {
            cmds.append(&mut page.cmds);
            page.cmds = cmds;
        }
        page
    }

    fn finish_page(&mut self) {
        if !self.page_open {
            return;
        }
        let mut page = Page::new(self.page_w, self.page_h);
        page.cmds = std::mem::take(&mut self.cmds);
        let meta = PageMeta { sect: self.cur_sect, number: self.page_number, first_in_sect: self.first_in_sect, physical: self.physical };
        if self.buffer_all {
            self.buffered.push((page, meta));
        } else {
            let page = self.decorate(page, &meta, 0);
            (self.emit)(self.ctx, page);
        }
        self.physical += 1;
        self.page_number += 1;
        self.first_in_sect = false;
        self.page_open = false;
    }

    fn stop(&self) -> bool {
        self.ctl.done() || (self.buffer_all && self.ctl.max_pages != 0 && self.physical >= self.ctl.max_pages)
    }

    fn new_page(&mut self, hard: bool) {
        self.finish_page();
        self.start_page();
        self.hard_top = hard;
    }

    fn remaining(&self) -> f32 {
        self.body_bottom - self.y
    }

    /// Move below floating objects that text must not overlap.
    fn skip_bands(&mut self, h: f32) {
        loop {
            let (y0, y1) = (self.y, self.y + h.max(1.0));
            match self.bands.iter().find(|(a, b)| y0 < *b && y1 > *a) {
                Some((_, b)) => self.y = *b,
                None => break,
            }
        }
    }

    /// `next_first`: height the following block needs at least (for keep-with-next).
    fn place_para(&mut self, mut pb: ParaBlock, same_box_next: bool) {
        if pb.page_break_before && !self.at_top {
            self.new_page(true);
        }
        let contextual = pb.style_uid == self.last_style && !self.at_top;
        let mut gap = if self.at_top {
            if self.hard_top {
                pb.before
            } else {
                0.0
            }
        } else {
            (if contextual && self.last_contextual { 0.0 } else { self.pending_after }) + if contextual && pb.contextual { 0.0 } else { pb.before }
        };
        let items = std::mem::take(&mut pb.items);
        let floats = std::mem::take(&mut pb.floats);

        // Decide whether the paragraph has to start on a new page.
        if !self.at_top {
            let first_h = match items.first() {
                Some(Item::Text(l)) => {
                    let n = l.lines.len();
                    let keep = if pb.keep_lines || n <= 1 {
                        n
                    } else if pb.widow && n <= 3 {
                        n
                    } else if pb.widow {
                        2
                    } else {
                        1
                    };
                    l.lines.iter().take(keep).map(|x| x.height).sum::<f32>()
                }
                Some(Item::Objs { h, .. }) => h.min(self.body_bottom - self.body_top),
                _ => 0.0,
            };
            let mut need = gap + pb.pad_top + first_h;
            if pb.keep_next {
                // Keep headings with (at least a line of) what follows.
                let rest: f32 = pb.height - pb.pad_top - first_h;
                need += rest.max(0.0) + first_h.clamp(12.0, 30.0) * 1.3;
            }
            if need > self.remaining() + 0.01 && need < (self.body_bottom - self.body_top) {
                self.new_page(false);
                gap = 0.0;
            }
        }
        self.y += gap;
        let para_top = self.y;

        for f in floats {
            let mut obj = f.obj;
            let max_h = self.body_bottom - self.body_top;
            if obj.h > max_h && f.exclusive {
                let k = max_h / obj.h;
                scale_obj(&mut obj, k);
            }
            let (range_x, range_w) = match f.h_rel {
                Rel::Page => (0.0, self.page_w),
                _ => (self.content_x, self.content_w),
            };
            let fx = match f.h {
                Pos::Offset(o) => range_x + o,
                Pos::Align(k) => range_x + (range_w - obj.w) * 0.5 * k as f32,
            };
            let (range_y, range_h) = match f.v_rel {
                Rel::Page => (0.0, self.page_h),
                Rel::Margin => (self.body_top, self.body_bottom - self.body_top),
                Rel::Para => (para_top, 0.0),
            };
            let mut fy = match f.v {
                Pos::Offset(o) => range_y + o,
                Pos::Align(k) => range_y + (range_h - obj.h).max(0.0) * 0.5 * k as f32,
            };
            if f.exclusive && f.v_rel == Rel::Para && fy + obj.h > self.body_bottom && !self.at_top && obj.h < max_h {
                self.new_page(false);
                fy = self.y;
            }
            let (w, h) = (obj.w, obj.h);
            draw_obj(&mut self.cmds, obj, fx, fy);
            // Narrow objects at the side would need text to flow around them; keep text clear of wide ones.
            if f.exclusive && w > 1.0 {
                self.bands.push((fy, fy + h + f.dist_bottom));
            }
        }

        let has_box = pb.has_box();
        let merge_top = has_box && self.last_box == Some(pb.box_sig()) && !self.at_top;
        let mut frag_top = self.y;
        let mut frag_idx = self.cmds.len();
        let mut first_frag = true;
        self.y += if merge_top { 0.0 } else { pb.pad_top };
        macro_rules! close_frag {
            ($last:expr) => {
                if has_box && self.y > frag_top {
                    let top = first_frag && !merge_top;
                    let bottom = $last && !same_box_next;
                    draw_para_box(&mut self.cmds, frag_idx, &pb, self.content_x, self.content_w, frag_top, self.y, top, bottom);
                }
            };
        }
        let n_items = items.len();
        for (ii, it) in items.into_iter().enumerate() {
            match it {
                Item::PageBreak => {
                    close_frag!(false);
                    self.new_page(true);
                    frag_top = self.y;
                    frag_idx = self.cmds.len();
                    first_frag = false;
                    if ii + 1 == n_items {
                        break;
                    }
                }
                Item::Objs { mut objs, mut h, lead, trail } => {
                    let max_h = (self.body_bottom - self.body_top - pb.pad_top - pb.pad_bottom).max(36.0);
                    if h > max_h {
                        let k = max_h / h;
                        for o in objs.iter_mut() {
                            scale_obj(o, k);
                        }
                        h = max_h;
                    }
                    self.skip_bands(h);
                    if h > self.remaining() + 0.5 && !self.at_top {
                        close_frag!(false);
                        self.new_page(false);
                        frag_top = self.y;
                        frag_idx = self.cmds.len();
                        first_frag = false;
                    }
                    draw_obj_row(&mut self.cmds, objs, h, lead, trail, pb.align, pb.indent_left, pb.box_right_inset.max(0.0), self.content_x, self.y, self.content_w);
                    self.y += h;
                    self.at_top = false;
                }
                Item::Text(lay) => {
                    let n = lay.lines.len();
                    if !self.bands.is_empty() {
                        self.skip_bands(lay.lines.first().map(|l| l.height).unwrap_or(0.0));
                    }
                    if lay.height <= self.remaining() + 0.01 && self.bands.is_empty() {
                        let h = lay.height;
                        self.cmds.push(Cmd::LaidText { x: self.content_x, y: self.y, layout: Box::new(lay) });
                        self.y += h;
                        self.at_top = false;
                        continue;
                    }
                    let mut i = 0usize;
                    while i < n {
                        if !self.bands.is_empty() {
                            self.skip_bands(lay.lines[i].height);
                        }
                        let avail = self.remaining();
                        let (mut k, mut h) = (0usize, 0.0f32);
                        while i + k < n && h + lay.lines[i + k].height <= avail + 0.01 {
                            h += lay.lines[i + k].height;
                            k += 1;
                            if !self.bands.is_empty() {
                                break; // re-check exclusion bands line by line
                            }
                        }
                        let fits = k;
                        if i + k < n && self.bands.is_empty() {
                            if pb.keep_lines && i == 0 {
                                k = 0;
                            } else if pb.widow {
                                if i == 0 && k == 1 {
                                    k = 0; // orphan
                                } else if n - i - k == 1 {
                                    k = if k >= 3 || i > 0 && k >= 2 { k - 1 } else { 0 }; // widow
                                }
                            }
                        }
                        if k == 0 {
                            if self.at_top {
                                k = fits.max(1);
                            } else {
                                close_frag!(false);
                                self.new_page(false);
                                frag_top = self.y;
                                frag_idx = self.cmds.len();
                                first_frag = false;
                                continue;
                            }
                        }
                        let part = lay.slice(i..i + k);
                        let ph = part.height;
                        self.cmds.push(Cmd::LaidText { x: self.content_x, y: self.y, layout: Box::new(part) });
                        self.y += ph;
                        self.at_top = false;
                        i += k;
                        if i < n && self.bands.is_empty() {
                            close_frag!(false);
                            self.new_page(false);
                            frag_top = self.y;
                            frag_idx = self.cmds.len();
                            first_frag = false;
                        }
                    }
                }
            }
        }
        self.y += if same_box_next { 0.0 } else { pb.pad_bottom };
        close_frag!(true);
        self.pending_after = pb.after;
        self.last_style = pb.style_uid;
        self.last_contextual = pb.contextual;
        self.last_box = if has_box { Some(pb.box_sig()) } else { None };
        self.hard_top = false;
    }

    fn place_table(&mut self, mut tb: TableBlock) {
        let n = tb.rows.len();
        if n == 0 {
            return;
        }
        if !self.at_top {
            self.y += self.pending_after;
        }
        self.pending_after = 0.0;
        self.last_style = 0;
        self.last_box = None;
        let header_h: f32 = tb.rows.iter().take(tb.header_rows).map(|r| r.h).sum();
        let page_h = self.body_bottom - self.body_top;
        // Header rows are drawn again on continuation pages, so keep a pristine copy.
        let header_copy: Option<TableBlock> =
            if tb.header_rows > 0 && header_h < page_h * 0.5 && tb.height > self.remaining() { Some(TableBlock { rows: tb.rows[..tb.header_rows].to_vec(), ..tb.clone_shell() }) } else { None };
        let mut top_edge = true;
        for r in 0..n {
            let h = tb.rows[r].h;
            self.skip_bands(h);
            // Keep header rows together with the first body row.
            let need = if r < tb.header_rows { tb.rows[r..=tb.header_rows.min(n - 1)].iter().map(|x| x.h).sum() } else { h };
            if need > self.remaining() + 0.01 && !self.at_top {
                self.new_page(false);
                top_edge = true;
                if r >= tb.header_rows {
                    if let Some(hc) = &header_copy {
                        let mut hc = hc.clone();
                        let hn = hc.rows.len();
                        for hr in 0..hn {
                            let hx = self.content_x + hc.x_off;
                            draw_row(&mut hc, hr, hx, self.y, hr == 0, false, &mut self.cmds);
                            self.y += hc.rows[hr].h;
                        }
                        top_edge = false;
                        // The repeated header's bottom edge is this row's top edge.
                    }
                }
            }
            let next_breaks = r + 1 == n || {
                let nh = tb.rows[r + 1].h;
                self.y + h + nh > self.body_bottom + 0.01
            };
            let tx = self.content_x + tb.x_off;
            // A row taller than the space left (only possible at the top of a page) is clipped to the page body.
            let clip = h > self.remaining() + 0.01;
            if clip {
                self.cmds.push(Cmd::PushClip { x: 0.0, y: self.body_top - 1.0, w: self.page_w, h: self.body_bottom - self.body_top + 2.0 });
            }
            draw_row(&mut tb, r, tx, self.y, top_edge, next_breaks, &mut self.cmds);
            if clip {
                self.cmds.push(Cmd::Pop);
            }
            self.y += h;
            self.at_top = false;
            top_edge = false;
            if self.stop() {
                break;
            }
        }
        self.hard_top = false;
    }
}

impl TableBlock {
    fn clone_shell(&self) -> TableBlock {
        TableBlock { x_off: self.x_off, col_x: self.col_x.clone(), rows: Vec::new(), header_rows: self.header_rows, height: 0.0 }
    }
}

/// East Asian language of the document defaults (`w:docDefaults//w:lang/@w:eastAsia`, e.g. `ja-JP`, `zh-CN`, `ko-KR`).
pub fn east_asian_lang(zip: &Zip) -> Option<String> {
    let root_rels = Rels::load(zip, "");
    let main = root_rels.first_of_type("/officeDocument").filter(|p| zip.contains(p)).unwrap_or("word/document.xml").to_string();
    let rels = Rels::load(zip, &main);
    let dir = main.rsplit_once('/').map(|(d, _)| d).unwrap_or("word");
    let styles_part = rels.first_of_type("/styles").map(|s| s.to_string()).unwrap_or_else(|| format!("{}/styles.xml", dir));
    let text = zip.read_text(&styles_part)?;
    let doc = parse_xml(&text)?;
    let dd = child(doc.root_element(), "docDefaults")?;
    let lang = dd.descendants().find(|n| n.is_element() && local(*n) == "lang")?;
    attr(lang, "eastAsia").map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn convert(zip: &Zip, ctx: &mut FontCtx, _opts: &Options, ctl: &ParseCtl, emit: &mut EmitFn) -> Result<(), Error> {
    let root_rels = Rels::load(zip, "");
    let main = root_rels.first_of_type("/officeDocument").filter(|p| zip.contains(p)).unwrap_or("word/document.xml").to_string();
    let text = zip.read_text(&main).ok_or_else(|| Error::Malformed("word/document.xml is missing".into()))?;
    let doc = parse_xml(&text).ok_or_else(|| Error::Malformed("word/document.xml is not well-formed XML".into()))?;
    let body = child(doc.root_element(), "body").ok_or_else(|| Error::Malformed("document has no body".into()))?;
    let rels = Rels::load(zip, &main);
    let dir = main.rsplit_once('/').map(|(d, _)| d).unwrap_or("word");
    let part = |suffix: &str, default: &str| -> Option<String> { zip.read_text(rels.first_of_type(suffix).unwrap_or(&format!("{}/{}", dir, default))) };

    let theme = part("/theme", "theme/theme1.xml").map(|t| Theme::parse(&t)).unwrap_or_default();
    let styles = part("/styles", "styles.xml").map(|t| Styles::parse(&t, ctx, &theme)).unwrap_or_default();
    let num = part("/numbering", "numbering.xml").map(|t| Numbering::parse(&t, ctx, &theme)).unwrap_or_default();
    let mut default_tab = 36.0;
    let mut even_odd = false;
    if let Some(t) = part("/settings", "settings.xml") {
        if let Some(sd) = parse_xml(&t) {
            let r = sd.root_element();
            if let Some(v) = child(r, "defaultTabStop").and_then(|n| attr_f64(n, "val")) {
                if v > 20.0 {
                    default_tab = twips_to_pt(v);
                }
            }
            even_odd = child(r, "evenAndOddHeaders").map(|n| !matches!(attr(n, "val"), Some("0") | Some("false"))).unwrap_or(false);
        }
    }

    // Header / footer parts referenced anywhere in the document.
    let mut hf_texts: Vec<(String, String, String)> = Vec::new();
    for (id, rel) in rels.iter() {
        if !rel.external && (rel.rel_type.ends_with("/header") || rel.rel_type.ends_with("/footer")) {
            if let Some(t) = zip.read_text(&rel.target) {
                hf_texts.push((id.to_string(), rel.target.clone(), t));
            }
        }
    }
    hf_texts.sort();
    let mut hf_index: FxHashMap<&str, usize> = FxHashMap::default();
    let mut hf: Vec<HfPart> = Vec::with_capacity(hf_texts.len());
    let mut uses_total = false;
    for (i, (id, target, text)) in hf_texts.iter().enumerate() {
        hf_index.insert(id.as_str(), i);
        uses_total |= text.contains("NUMPAGES") || text.contains("SECTIONPAGES");
        hf.push(HfPart { doc: parse_xml(text), rels: Rels::load(zip, target) });
    }

    // Body blocks and section boundaries.
    let mut blocks: Vec<Node> = Vec::new();
    flatten_blocks(body, &mut blocks, 0);
    let mut sects: Vec<Sect> = Vec::new();
    let mut sect_ends: Vec<usize> = Vec::new();
    for (i, n) in blocks.iter().enumerate() {
        if local(*n) == "p" {
            if let Some(sp) = child(*n, "pPr").and_then(|p| child(p, "sectPr")) {
                let s = parse_sect(sp, sects.last(), &hf_index);
                sects.push(s);
                sect_ends.push(i);
            }
        }
    }
    let last = match children(body, "sectPr").last() {
        Some(sp) => parse_sect(sp, sects.last(), &hf_index),
        None => {
            let mut s = Sect::default();
            if let Some(p) = sects.last() {
                s = p.clone();
            }
            s
        }
    };
    sects.push(last);
    sect_ends.push(usize::MAX);

    let char_unit = styles.doc_r.merged(&styles.para(None).rpr).size.unwrap_or(10.5);
    let dx = Dx {
        zip,
        theme,
        styles,
        num,
        default_tab,
        images: FxHashMap::default(),
        note_no: 0,
        fields: Vec::new(),
        page_no: 1,
        page_fmt: String::new(),
        page_total: 0,
        grid_pitch: 0.0,
        char_unit,
    };
    let first_number = sects[0].pg_start.unwrap_or(1);
    let mut eng = Engine {
        dx,
        ctx,
        emit,
        ctl,
        sects,
        hf,
        even_odd,
        buffer_all: uses_total,
        buffered: Vec::new(),
        hf_heights: FxHashMap::default(),
        cur_sect: 0,
        cmds: Vec::new(),
        page_w: 0.0,
        page_h: 0.0,
        content_x: 0.0,
        content_w: 0.0,
        body_top: 0.0,
        body_bottom: 0.0,
        y: 0.0,
        at_top: true,
        hard_top: true,
        pending_after: 0.0,
        last_style: 0,
        last_contextual: false,
        last_box: None,
        bands: Vec::new(),
        page_number: first_number,
        first_in_sect: true,
        physical: 0,
        page_open: false,
    };
    eng.start_page();
    eng.hard_top = true;

    let n_blocks = blocks.len();
    for i in 0..n_blocks {
        if eng.stop() {
            break;
        }
        let node = blocks[i];
        if local(node) == "p" {
            let env = Env { rels: &rels, width: eng.content_w, tbl: None, fill: None, depth: 0 };
            let pb = eng.dx.build_para(eng.ctx, node, &env);
            // Adjacent paragraphs with identical borders share one box: peek at the next paragraph.
            let mut same_next = false;
            if pb.has_box() && i + 1 < n_blocks && local(blocks[i + 1]) == "p" && sect_ends[eng.cur_sect] != i {
                same_next = peek_box_sig(&eng.dx, blocks[i + 1], &pb);
            }
            eng.place_para(pb, same_next);
        } else {
            let env = Env { rels: &rels, width: eng.content_w, tbl: None, fill: None, depth: 0 };
            let tb = eng.dx.build_table(eng.ctx, node, &env);
            eng.place_table(tb);
        }
        // Section boundary after this block?
        if sect_ends[eng.cur_sect] == i && eng.cur_sect + 1 < eng.sects.len() {
            let prev = eng.sects[eng.cur_sect].clone();
            let next = eng.sects[eng.cur_sect + 1].clone();
            let same_page = next.kind == BreakKind::Continuous && (next.w - prev.w).abs() < 0.5 && (next.h - prev.h).abs() < 0.5;
            if same_page {
                eng.cur_sect += 1;
                eng.content_x = next.left;
                eng.content_w = (next.w - next.left - next.right).max(36.0);
                eng.dx.grid_pitch = next.grid;
            } else {
                // The finished page still belongs to the section that just ended.
                eng.finish_page();
                eng.cur_sect += 1;
                eng.first_in_sect = true;
                if let Some(start) = next.pg_start {
                    eng.page_number = start;
                }
                eng.start_page();
                eng.hard_top = true;
            }
        }
    }
    eng.finish_page();

    if eng.buffer_all {
        let total = eng.physical;
        let pages = std::mem::take(&mut eng.buffered);
        for (page, meta) in pages {
            let _ = meta.physical;
            let page = eng.decorate(page, &meta, total);
            (eng.emit)(eng.ctx, page);
        }
    }
    Ok(())
}

/// Would the next paragraph draw the same border box as `cur`? (Cheap property-only resolution.)
fn peek_box_sig(dx: &Dx, next: Node, cur: &ParaBlock) -> bool {
    let ppr_node = child(next, "pPr");
    let style_id = ppr_node.and_then(|n| child(n, "pStyle")).and_then(|n| attr(n, "val"));
    let style = dx.styles.para(style_id);
    let mut pp = dx.styles.doc_p.clone();
    pp.merge(&style.ppr);
    if let Some(n) = ppr_node {
        pp.merge(&props::parse_ppr(n, &dx.theme, 12.0, dx.char_unit));
    }
    if pp.borders != cur.borders || pp.shd.flatten() != cur.shd {
        return false;
    }
    let pad = |b: props::Bdr| match b {
        props::Bdr::Line { width, space, .. } => width + space,
        _ => 0.0,
    };
    let left = pp.ind_left.unwrap_or(0.0) + pp.first_line.unwrap_or(0.0).min(0.0) - pad(pp.borders[1]);
    let right = pp.ind_right.unwrap_or(0.0) - pad(pp.borders[3]);
    (left - cur.box_left).abs() < 0.5 && (right - cur.box_right_inset).abs() < 0.5
}
