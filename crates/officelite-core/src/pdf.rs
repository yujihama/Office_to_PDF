//! Streaming PDF writer.
//!
//! Pages are serialised as soon as they are produced; only fonts (which need to know every
//! glyph used) and the cross-reference table are written at the end. Fonts are embedded as
//! subsetted CID fonts with a ToUnicode map, so the output is self-contained, searchable and
//! renders identically everywhere.

use std::io::{self, Write};
use std::sync::Arc;

use rustc_hash::FxHashMap;
use subsetter::GlyphRemapper;

use crate::chart;
use crate::flate::Deflater;
use crate::fonts::{FontCtx, LoadedFace};
use crate::image::{smask_decode_parms, to_pdf_image, ImageSource};
use crate::ir::{Cmd, Color, Dash, Page, PathSeg, Stroke, TextBox, A4_H, A4_W};
use crate::text::{layout_textbox, GlyphRun, LaidLine, ParaLayout};

#[derive(Clone, Debug)]
pub struct PdfOptions {
    /// Deflate level for page content / fonts / re-encoded images: 0 (store) ..= 9. Default 3.
    pub compress_level: u8,
    pub title: Option<String>,
}

impl Default for PdfOptions {
    fn default() -> Self {
        PdfOptions { compress_level: 3, title: None }
    }
}

struct PdfFont {
    face: Arc<LoadedFace>,
    remap: GlyphRemapper,
    /// Original glyph id for every new glyph id.
    olds: Vec<u16>,
    /// The text each new glyph id stands for (ToUnicode); empty = no mapping.
    chars: Vec<String>,
    obj: u32,
}

pub struct PdfWriter<W: Write> {
    out: io::BufWriter<W>,
    pos: u64,
    offsets: Vec<u64>,
    page_ids: Vec<u32>,
    fonts: Vec<PdfFont>,
    font_by_face: FxHashMap<u16, usize>,
    /// Image XObjects keyed by the address of their (shared) source. `None` = cannot be embedded.
    images: FxHashMap<usize, Option<usize>>,
    image_objs: Vec<u32>,
    gstates: Vec<(u16, u16)>,
    opts: PdfOptions,
    err: Option<io::Error>,
    /// Deflate state reused for every stream (allocating it per page would cost more than
    /// compressing a small page).
    deflater: Deflater,
    zbuf: Vec<u8>,
}

const CATALOG: u32 = 1;
const PAGES: u32 = 2;
const RESOURCES: u32 = 3;
const INFO: u32 = 4;

/// Append a number with at most `decimals` fractional digits, without trailing zeros.
fn put_num(buf: &mut Vec<u8>, v: f32, decimals: u32) {
    if !v.is_finite() {
        buf.push(b'0');
        return;
    }
    const POW: [f32; 6] = [1.0, 10.0, 100.0, 1000.0, 10000.0, 100000.0];
    let decimals = decimals.min(5) as usize;
    let scaled = (v.abs() * POW[decimals]).round();
    if scaled >= 4.0e9 {
        // Out of the fast path's range (never happens for page coordinates).
        buf.extend_from_slice(format!("{:.*}", decimals, v).as_bytes());
        return;
    }
    let mut n = scaled as u32;
    if n == 0 {
        buf.push(b'0');
        return;
    }
    // Digits are produced right to left into a small stack buffer.
    let mut tmp = [0u8; 16];
    let mut i = tmp.len();
    let mut frac_left = decimals;
    let mut seen_nonzero = false;
    while frac_left > 0 {
        let d = (n % 10) as u8;
        n /= 10;
        frac_left -= 1;
        if d != 0 || seen_nonzero {
            seen_nonzero = true;
            i -= 1;
            tmp[i] = b'0' + d;
        }
    }
    if seen_nonzero {
        i -= 1;
        tmp[i] = b'.';
    }
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if v < 0.0 {
        i -= 1;
        tmp[i] = b'-';
    }
    buf.extend_from_slice(&tmp[i..]);
}

fn put(buf: &mut Vec<u8>, v: f32) {
    put_num(buf, v, 2);
    buf.push(b' ');
}

fn put_int(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(v.to_string().as_bytes());
}

fn pdf_string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('(');
    for ch in s.chars() {
        match ch {
            '(' | ')' | '\\' => {
                o.push('\\');
                o.push(ch);
            }
            c if (c as u32) < 0x20 || (c as u32) > 0x7E => {}
            c => o.push(c),
        }
    }
    o.push(')');
    o
}

fn pdf_text_string(s: &str) -> String {
    if s.is_ascii() {
        return pdf_string(s);
    }
    let mut o = String::from("<FEFF");
    for u in s.encode_utf16() {
        o.push_str(&format!("{:04X}", u));
    }
    o.push('>');
    o
}

impl<W: Write> PdfWriter<W> {
    pub fn new(out: W, opts: PdfOptions) -> PdfWriter<W> {
        let mut w = PdfWriter {
            out: io::BufWriter::with_capacity(1 << 16, out),
            pos: 0,
            // ids 1..=4 are reserved (catalog, page tree, resources, info)
            offsets: vec![0; 5],
            page_ids: Vec::new(),
            fonts: Vec::new(),
            font_by_face: FxHashMap::default(),
            images: FxHashMap::default(),
            image_objs: Vec::new(),
            gstates: Vec::new(),
            deflater: Deflater::new(opts.compress_level),
            zbuf: Vec::new(),
            opts,
            err: None,
        };
        w.raw(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");
        w
    }

    fn raw(&mut self, bytes: &[u8]) {
        if self.err.is_some() {
            return;
        }
        if let Err(e) = self.out.write_all(bytes) {
            self.err = Some(e);
        }
        self.pos += bytes.len() as u64;
    }

    fn alloc(&mut self) -> u32 {
        self.offsets.push(0);
        (self.offsets.len() - 1) as u32
    }

    fn begin_obj(&mut self, id: u32) {
        self.offsets[id as usize] = self.pos;
        let s = format!("{} 0 obj\n", id);
        self.raw(s.as_bytes());
    }

    fn write_obj(&mut self, id: u32, body: &str) {
        self.begin_obj(id);
        self.raw(body.as_bytes());
        self.raw(b"\nendobj\n");
    }

    /// Write a stream object. `dict` must not contain `/Length`.
    fn write_stream(&mut self, id: u32, dict: &str, data: &[u8]) {
        self.begin_obj(id);
        let head = format!("<< {} /Length {} >>\nstream\n", dict, data.len());
        self.raw(head.as_bytes());
        self.raw(data);
        self.raw(b"\nendstream\nendobj\n");
    }

    fn write_flate_stream(&mut self, id: u32, dict: &str, data: &[u8]) {
        if self.opts.compress_level == 0 {
            self.write_stream(id, dict, data);
            return;
        }
        // zlib-compress into the reusable buffer.
        let mut out = std::mem::take(&mut self.zbuf);
        self.deflater.compress_zlib(data, &mut out);
        let d = format!("{} /Filter /FlateDecode", dict);
        self.write_stream(id, &d, &out);
        self.zbuf = out;
    }

    fn font_index(&mut self, face: &Arc<LoadedFace>) -> usize {
        if let Some(&i) = self.font_by_face.get(&face.id) {
            return i;
        }
        let obj = self.alloc();
        self.fonts.push(PdfFont { face: face.clone(), remap: GlyphRemapper::new(), olds: vec![0], chars: vec![String::new()], obj });
        let i = self.fonts.len() - 1;
        self.font_by_face.insert(face.id, i);
        i
    }

    fn gstate_index(&mut self, fill_a: u16, stroke_a: u16) -> usize {
        if let Some(i) = self.gstates.iter().position(|g| *g == (fill_a, stroke_a)) {
            return i;
        }
        self.gstates.push((fill_a, stroke_a));
        self.gstates.len() - 1
    }

    /// Embed an image (once) and return its resource index and pixel size.
    fn image_index(&mut self, src: &Arc<ImageSource>) -> Option<usize> {
        let key = Arc::as_ptr(src) as usize;
        if let Some(v) = self.images.get(&key) {
            return *v;
        }
        let result = match to_pdf_image(src, self.opts.compress_level.clamp(1, 9)) {
            Some(img) => {
                let smask_id = img.smask.as_ref().map(|_| self.alloc());
                let id = self.alloc();
                let mut dict = format!(
                    "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {} /BitsPerComponent {} /Filter {} {}",
                    img.width, img.height, img.colorspace, img.bits, img.filter, img.extra
                );
                if let Some(sid) = smask_id {
                    dict.push_str(&format!(" /SMask {} 0 R", sid));
                }
                self.write_stream(id, &dict, &img.data);
                if let (Some(sid), Some(mask)) = (smask_id, &img.smask) {
                    let d = format!(
                        "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode {}",
                        img.width,
                        img.height,
                        smask_decode_parms(img.width)
                    );
                    self.write_stream(sid, &d, mask);
                }
                self.image_objs.push(id);
                Some(self.image_objs.len() - 1)
            }
            None => None,
        };
        self.images.insert(key, result);
        result
    }

    /// Render one page and write it out.
    pub fn add_page(&mut self, page: &Page, ctx: &mut FontCtx) {
        let w = page.width.max(36.0);
        let h = page.height.max(36.0);
        let mut c = Canvas { w: self, ctx, buf: Vec::with_capacity(4096), st: GState::new(), stack: Vec::new(), links: Vec::new(), page_h: h };
        // Flip the coordinate system so that (0,0) is the top-left corner.
        c.buf.extend_from_slice(b"1 0 0 -1 0 ");
        put(&mut c.buf, h);
        c.buf.extend_from_slice(b"cm\n");
        if let Some(bg) = page.background {
            if !(bg.r >= 0.999 && bg.g >= 0.999 && bg.b >= 0.999) {
                c.rect_path(0.0, 0.0, w, h, 0.0);
                c.paint(Some(bg), None);
            }
        }
        for cmd in &page.cmds {
            c.cmd(cmd);
        }
        while c.stack.pop().is_some() {
            c.buf.extend_from_slice(b"Q\n");
        }
        let Canvas { buf, links, .. } = c;
        let content_id = self.alloc();
        self.write_flate_stream(content_id, "", &buf);
        let page_id = self.alloc();
        let mut body = format!("<< /Type /Page /Parent {} 0 R /MediaBox [0 0 {:.2} {:.2}] /Contents {} 0 R /Resources {} 0 R", PAGES, w, h, content_id, RESOURCES);
        if !links.is_empty() {
            body.push_str(" /Annots [");
            for (r, url) in &links {
                body.push_str(&format!(
                    "<< /Type /Annot /Subtype /Link /Rect [{:.2} {:.2} {:.2} {:.2}] /Border [0 0 0] /A << /S /URI /URI {} >> >> ",
                    r[0],
                    r[1],
                    r[2],
                    r[3],
                    pdf_string(url)
                ));
            }
            body.push(']');
        }
        body.push_str(" >>");
        self.write_obj(page_id, &body);
        self.page_ids.push(page_id);
    }

    pub fn page_count(&self) -> usize {
        self.page_ids.len()
    }

    fn write_fonts(&mut self) {
        let fonts = std::mem::take(&mut self.fonts);
        for f in &fonts {
            let face = &f.face;
            let tag: String = {
                let mut hsh: u32 = 2166136261;
                for g in &f.olds {
                    hsh = (hsh ^ *g as u32).wrapping_mul(16777619);
                }
                (0..6)
                    .map(|i| {
                        let v = (hsh >> (i * 5)) % 26;
                        (b'A' + v as u8) as char
                    })
                    .collect()
            };
            let base_name = format!("{}+{}", tag, face.ps_name);
            let descendant = self.alloc();
            let descriptor = self.alloc();
            let tounicode = self.alloc();
            let mut font_file_ref = String::new();
            let mut subtype = if face.is_cff { "/CIDFontType0" } else { "/CIDFontType2" };
            let mut cid_to_gid = if face.is_cff { String::new() } else { " /CIDToGIDMap /Identity".to_string() };

            match subsetter::subset(face.data, face.index, &f.remap) {
                Ok(sub) => {
                    let file_id = self.alloc();
                    if face.is_cff {
                        match sfnt_table(&sub, b"CFF ") {
                            Some(cff) => {
                                self.write_flate_stream(file_id, "/Subtype /CIDFontType0C", cff);
                            }
                            None => {
                                self.write_flate_stream(file_id, "/Subtype /OpenType", &sub);
                            }
                        }
                        font_file_ref = format!(" /FontFile3 {} 0 R", file_id);
                    } else {
                        let d = format!("/Length1 {}", sub.len());
                        self.write_flate_stream(file_id, &d, &sub);
                        font_file_ref = format!(" /FontFile2 {} 0 R", file_id);
                    }
                }
                Err(_) => {
                    // Could not subset. A standalone TrueType file can still be embedded whole, with an
                    // explicit CID -> original glyph id map. Otherwise the font stays unembedded.
                    let is_collection = face.data.starts_with(b"ttcf");
                    if !face.is_cff && !is_collection {
                        let file_id = self.alloc();
                        let d = format!("/Length1 {}", face.data.len());
                        self.write_flate_stream(file_id, &d, face.data);
                        font_file_ref = format!(" /FontFile2 {} 0 R", file_id);
                        let map_id = self.alloc();
                        let mut map = Vec::with_capacity(f.olds.len() * 2);
                        for g in &f.olds {
                            map.extend_from_slice(&g.to_be_bytes());
                        }
                        self.write_flate_stream(map_id, "", &map);
                        cid_to_gid = format!(" /CIDToGIDMap {} 0 R", map_id);
                    } else {
                        subtype = if face.is_cff { "/CIDFontType0" } else { "/CIDFontType2" };
                    }
                }
            }

            // Glyph widths in 1/1000 em, indexed by new glyph id (= CID).
            let mut widths = String::with_capacity(f.olds.len() * 5);
            for g in &f.olds {
                let wv = (face.advance(*g) as f32 * 1000.0 / face.upem).round() as i32;
                widths.push_str(&wv.to_string());
                widths.push(' ');
            }
            let k = 1000.0 / face.upem;
            let flags = 4 | if face.monospaced { 1 } else { 0 } | if face.italic { 64 } else { 0 };
            self.write_obj(
                descriptor,
                &format!(
                    "<< /Type /FontDescriptor /FontName /{} /Flags {} /FontBBox [{:.0} {:.0} {:.0} {:.0}] /ItalicAngle {:.1} /Ascent {:.0} /Descent {:.0} /CapHeight {:.0} /StemV {}{} >>",
                    base_name,
                    flags,
                    face.bbox[0] as f32 * k,
                    face.bbox[1] as f32 * k,
                    face.bbox[2] as f32 * k,
                    face.bbox[3] as f32 * k,
                    face.italic_angle,
                    face.ascent * 1000.0,
                    -face.descent * 1000.0,
                    face.cap_height * 1000.0,
                    if face.weight >= 600 { 120 } else { 80 },
                    font_file_ref
                ),
            );
            self.write_obj(
                descendant,
                &format!(
                    "<< /Type /Font /Subtype {} /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {} 0 R /DW 1000 /W [0 [{}]]{} >>",
                    subtype, base_name, descriptor, widths, cid_to_gid
                ),
            );
            // ToUnicode
            let mut cmap = String::with_capacity(256 + f.chars.len() * 16);
            cmap.push_str("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
            let entries: Vec<(usize, &str)> = f.chars.iter().enumerate().skip(1).filter(|(_, t)| !t.is_empty()).map(|(i, t)| (i, t.as_str())).collect();
            for chunk in entries.chunks(100) {
                cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
                for (gid, text) in chunk {
                    cmap.push_str(&format!("<{:04X}> <", gid));
                    for u in text.encode_utf16() {
                        cmap.push_str(&format!("{:04X}", u));
                    }
                    cmap.push_str(">\n");
                }
                cmap.push_str("endbfchar\n");
            }
            cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
            self.write_flate_stream(tounicode, "", cmap.as_bytes());
            self.write_obj(
                f.obj,
                &format!("<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /Identity-H /DescendantFonts [{} 0 R] /ToUnicode {} 0 R >>", base_name, descendant, tounicode),
            );
        }
        self.fonts = fonts;
    }

    /// Write fonts, resources, page tree and trailer. Returns the underlying writer.
    pub fn finish(mut self) -> io::Result<W> {
        if self.page_ids.is_empty() {
            let sys = crate::fonts::FontSystem::global();
            let mut ctx = FontCtx::new(sys);
            self.add_page(&Page::new(A4_W, A4_H), &mut ctx);
        }
        self.write_fonts();

        let mut res = String::from("<< /ProcSet [/PDF /Text /ImageB /ImageC /ImageI]");
        if !self.fonts.is_empty() {
            res.push_str(" /Font <<");
            for (i, f) in self.fonts.iter().enumerate() {
                res.push_str(&format!(" /F{} {} 0 R", i, f.obj));
            }
            res.push_str(" >>");
        }
        if !self.image_objs.is_empty() {
            res.push_str(" /XObject <<");
            for (i, id) in self.image_objs.iter().enumerate() {
                res.push_str(&format!(" /Im{} {} 0 R", i, id));
            }
            res.push_str(" >>");
        }
        if !self.gstates.is_empty() {
            res.push_str(" /ExtGState <<");
            for (i, (fa, sa)) in self.gstates.iter().enumerate() {
                res.push_str(&format!(" /G{} << /ca {:.3} /CA {:.3} >>", i, *fa as f32 / 1000.0, *sa as f32 / 1000.0));
            }
            res.push_str(" >>");
        }
        res.push_str(" >>");
        self.write_obj(RESOURCES, &res);

        let mut kids = String::with_capacity(self.page_ids.len() * 8);
        for id in &self.page_ids {
            kids.push_str(&format!("{} 0 R ", id));
        }
        self.write_obj(PAGES, &format!("<< /Type /Pages /Count {} /Kids [{}] >>", self.page_ids.len(), kids));
        self.write_obj(CATALOG, &format!("<< /Type /Catalog /Pages {} 0 R >>", PAGES));
        let mut info = String::from("<< /Producer (officelite-pdf)");
        if let Some(t) = self.opts.title.clone().filter(|t| !t.is_empty()) {
            info.push_str(&format!(" /Title {}", pdf_text_string(&t)));
        }
        info.push_str(" >>");
        self.write_obj(INFO, &info);

        let xref_pos = self.pos;
        let n = self.offsets.len();
        let mut xref = String::with_capacity(n * 20 + 64);
        xref.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", n));
        for off in &self.offsets[1..] {
            xref.push_str(&format!("{:010} 00000 n \n", off));
        }
        xref.push_str(&format!("trailer\n<< /Size {} /Root {} 0 R /Info {} 0 R >>\nstartxref\n{}\n%%EOF\n", n, CATALOG, INFO, xref_pos));
        self.raw(xref.as_bytes());
        if let Some(e) = self.err.take() {
            return Err(e);
        }
        self.out.into_inner().map_err(|e| e.into_error())
    }
}

/// Extract a table from an sfnt (TrueType/OpenType) file.
fn sfnt_table<'a>(data: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    if data.len() < 12 {
        return None;
    }
    let n = u16::from_be_bytes([data[4], data[5]]) as usize;
    for i in 0..n {
        let rec = data.get(12 + i * 16..12 + (i + 1) * 16)?;
        if &rec[0..4] == tag {
            let off = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]) as usize;
            let len = u32::from_be_bytes([rec[12], rec[13], rec[14], rec[15]]) as usize;
            return data.get(off..off.checked_add(len)?);
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq)]
struct GState {
    fill: [f32; 3],
    stroke: [f32; 3],
    lw: f32,
    dash: Dash,
    alpha: (u16, u16),
    font: (usize, f32),
    render_mode: u8,
    char_spacing: f32,
}

impl GState {
    fn new() -> GState {
        GState { fill: [0.0; 3], stroke: [0.0; 3], lw: 1.0, dash: Dash::Solid, alpha: (1000, 1000), font: (usize::MAX, 0.0), render_mode: 0, char_spacing: 0.0 }
    }
}

struct Canvas<'a, W: Write> {
    w: &'a mut PdfWriter<W>,
    ctx: &'a mut FontCtx,
    buf: Vec<u8>,
    st: GState,
    stack: Vec<GState>,
    links: Vec<([f32; 4], Arc<str>)>,
    page_h: f32,
}

const KAPPA: f32 = 0.552_284_8;

impl<'a, W: Write> Canvas<'a, W> {
    fn op(&mut self, s: &[u8]) {
        self.buf.extend_from_slice(s);
        self.buf.push(b'\n');
    }

    fn save(&mut self) {
        self.stack.push(self.st);
        self.op(b"q");
    }

    fn restore(&mut self) {
        if let Some(s) = self.stack.pop() {
            self.st = s;
            self.op(b"Q");
        }
    }

    fn set_alpha(&mut self, fill_a: Option<f32>, stroke_a: Option<f32>) {
        let q = |a: f32| (a.clamp(0.0, 1.0) * 1000.0).round() as u16;
        let want = (fill_a.map(q).unwrap_or(self.st.alpha.0), stroke_a.map(q).unwrap_or(self.st.alpha.1));
        if want != self.st.alpha {
            let i = self.w.gstate_index(want.0, want.1);
            self.buf.extend_from_slice(b"/G");
            put_int(&mut self.buf, i as u32);
            self.op(b" gs");
            self.st.alpha = want;
        }
    }

    fn set_fill(&mut self, c: Color) {
        self.set_alpha(Some(c.a), None);
        let rgb = [c.r, c.g, c.b];
        if rgb != self.st.fill {
            for v in rgb {
                put_num(&mut self.buf, v, 3);
                self.buf.push(b' ');
            }
            self.op(b"rg");
            self.st.fill = rgb;
        }
    }

    fn set_stroke_color(&mut self, c: Color) {
        self.set_alpha(None, Some(c.a));
        let rgb = [c.r, c.g, c.b];
        if rgb != self.st.stroke {
            for v in rgb {
                put_num(&mut self.buf, v, 3);
                self.buf.push(b' ');
            }
            self.op(b"RG");
            self.st.stroke = rgb;
        }
    }

    fn set_line_width(&mut self, w: f32) {
        if (w - self.st.lw).abs() > 0.001 {
            put(&mut self.buf, w);
            self.op(b"w");
            self.st.lw = w;
        }
    }

    fn set_stroke(&mut self, s: &Stroke) {
        self.set_stroke_color(s.color);
        self.set_line_width(s.width);
        if s.dash != self.st.dash {
            match s.dash {
                Dash::Solid => self.op(b"[] 0 d"),
                Dash::Dashed => {
                    self.buf.push(b'[');
                    put(&mut self.buf, (s.width * 3.5).max(3.0));
                    put_num(&mut self.buf, (s.width * 2.2).max(2.0), 2);
                    self.op(b"] 0 d");
                }
                Dash::Dotted => {
                    self.buf.push(b'[');
                    put(&mut self.buf, (s.width * 1.1).max(1.0));
                    put_num(&mut self.buf, (s.width * 1.8).max(1.5), 2);
                    self.op(b"] 0 d");
                }
            }
            self.st.dash = s.dash;
        }
    }

    /// Set colours and emit the painting operator for the current path.
    fn paint(&mut self, fill: Option<Color>, stroke: Option<Stroke>) {
        let stroke = stroke.filter(|s| s.width > 0.0 && s.color.a > 0.0);
        let fill = fill.filter(|f| f.a > 0.0);
        if let Some(f) = fill {
            self.set_fill(f);
        }
        if let Some(s) = &stroke {
            self.set_stroke(s);
        }
        match (fill.is_some(), stroke.is_some()) {
            (true, true) => self.op(b"B"),
            (true, false) => self.op(b"f"),
            (false, true) => self.op(b"S"),
            (false, false) => self.op(b"n"),
        }
    }

    fn rect_path(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32) {
        let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
        if r <= 0.1 {
            put(&mut self.buf, x);
            put(&mut self.buf, y);
            put(&mut self.buf, w);
            put(&mut self.buf, h);
            self.op(b"re");
            return;
        }
        let k = r * KAPPA;
        let (x1, y1) = (x + w, y + h);
        self.move_to(x + r, y);
        self.line_to(x1 - r, y);
        self.curve_to(x1 - r + k, y, x1, y + r - k, x1, y + r);
        self.line_to(x1, y1 - r);
        self.curve_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
        self.line_to(x + r, y1);
        self.curve_to(x + r - k, y1, x, y1 - r + k, x, y1 - r);
        self.line_to(x, y + r);
        self.curve_to(x, y + r - k, x + r - k, y, x + r, y);
        self.op(b"h");
    }

    fn move_to(&mut self, x: f32, y: f32) {
        put(&mut self.buf, x);
        put(&mut self.buf, y);
        self.op(b"m");
    }
    fn line_to(&mut self, x: f32, y: f32) {
        put(&mut self.buf, x);
        put(&mut self.buf, y);
        self.op(b"l");
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
        for v in [x1, y1, x2, y2, x3, y3] {
            put(&mut self.buf, v);
        }
        self.op(b"c");
    }

    fn cmd(&mut self, cmd: &Cmd) {
        match cmd {
            Cmd::Rect { x, y, w, h, fill, stroke, radius } => {
                if *w <= 0.0 || *h <= 0.0 || (fill.is_none() && stroke.is_none()) {
                    return;
                }
                self.rect_path(*x, *y, *w, *h, *radius);
                self.paint(*fill, *stroke);
            }
            Cmd::Ellipse { cx, cy, rx, ry, fill, stroke } => {
                if *rx <= 0.0 || *ry <= 0.0 {
                    return;
                }
                let (kx, ky) = (rx * KAPPA, ry * KAPPA);
                self.move_to(cx + rx, *cy);
                self.curve_to(cx + rx, cy + ky, cx + kx, cy + ry, *cx, cy + ry);
                self.curve_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, *cy);
                self.curve_to(cx - rx, cy - ky, cx - kx, cy - ry, *cx, cy - ry);
                self.curve_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, *cy);
                self.op(b"h");
                self.paint(*fill, *stroke);
            }
            Cmd::Line { x1, y1, x2, y2, stroke } => {
                if stroke.width <= 0.0 {
                    return;
                }
                self.move_to(*x1, *y1);
                self.line_to(*x2, *y2);
                self.paint(None, Some(*stroke));
            }
            Cmd::Polygon { points, fill, stroke, closed } => {
                if points.len() < 2 {
                    return;
                }
                self.move_to(points[0].0, points[0].1);
                for p in &points[1..] {
                    self.line_to(p.0, p.1);
                }
                if *closed {
                    self.op(b"h");
                }
                self.paint(*fill, *stroke);
            }
            Cmd::Path { segs, fill, stroke } => {
                if segs.is_empty() {
                    return;
                }
                for s in segs {
                    match *s {
                        PathSeg::MoveTo(x, y) => self.move_to(x, y),
                        PathSeg::LineTo(x, y) => self.line_to(x, y),
                        PathSeg::CurveTo(a, b, c, d, e, f) => self.curve_to(a, b, c, d, e, f),
                        PathSeg::Close => self.op(b"h"),
                    }
                }
                self.paint(*fill, *stroke);
            }
            Cmd::TextBox(tb) => self.text_box(tb),
            Cmd::LaidText { x, y, layout } => self.para(*x, *y, layout),
            Cmd::Image { x, y, w, h, image, crop } => self.image(*x, *y, *w, *h, image, *crop),
            Cmd::Chart(ch) => {
                for sub in chart::decompose(ch) {
                    self.cmd(&sub);
                }
            }
            Cmd::PushTransform(m) => {
                self.save();
                for v in m.iter().take(4) {
                    put_num(&mut self.buf, *v, 5);
                    self.buf.push(b' ');
                }
                put(&mut self.buf, m[4]);
                put(&mut self.buf, m[5]);
                self.op(b"cm");
            }
            Cmd::PushClip { x, y, w, h } => {
                self.save();
                self.rect_path(*x, *y, w.max(0.0), h.max(0.0), 0.0);
                self.op(b"W n");
            }
            Cmd::Pop => self.restore(),
        }
    }

    fn image(&mut self, x: f32, y: f32, w: f32, h: f32, image: &Arc<ImageSource>, crop: Option<[f32; 4]>) {
        if w <= 0.5 || h <= 0.5 {
            return;
        }
        let Some(idx) = self.w.image_index(image) else {
            // Unsupported format (EMF/WMF/...): keep the layout visible with a neutral placeholder.
            self.rect_path(x, y, w, h, 0.0);
            self.paint(Some(Color::rgb(0.95, 0.96, 0.98)), Some(Stroke::solid(Color::rgb(0.78, 0.81, 0.86), 0.6)));
            return;
        };
        self.save();
        self.set_alpha(Some(1.0), None);
        let (mut ix, mut iy, mut iw, mut ih) = (x, y, w, h);
        if let Some([l, t, r, b]) = crop {
            let vis_w = 1.0 - l - r;
            let vis_h = 1.0 - t - b;
            if vis_w > 0.01 && vis_h > 0.01 && (l.abs() > 0.001 || t.abs() > 0.001 || r.abs() > 0.001 || b.abs() > 0.001) {
                self.rect_path(x, y, w, h, 0.0);
                self.op(b"W n");
                iw = w / vis_w;
                ih = h / vis_h;
                ix = x - l * iw;
                iy = y - t * ih;
            }
        }
        put(&mut self.buf, iw);
        self.buf.extend_from_slice(b"0 0 ");
        put(&mut self.buf, -ih);
        put(&mut self.buf, ix);
        put(&mut self.buf, iy + ih);
        self.buf.extend_from_slice(b"cm /Im");
        put_int(&mut self.buf, idx as u32);
        self.op(b" Do");
        self.restore();
    }

    fn text_box(&mut self, tb: &TextBox) {
        let Some(layout) = layout_textbox(self.ctx, tb) else { return };
        // Clipping costs a save/restore pair (and resets the cached graphics state), so only clip
        // when some text actually sticks out of the box.
        let clip = tb.clip && {
            let top = layout.paras.first().map(|(y, _)| *y).unwrap_or(0.0);
            let bottom = layout.paras.last().map(|(y, l)| *y + l.height).unwrap_or(0.0);
            top < -0.01
                || bottom > tb.h + 0.01
                || layout.paras.iter().any(|(_, l)| l.lines.iter().any(|ln| ln.runs.iter().any(|r| r.x < -0.01 || r.x + r.width > tb.w + 0.01)))
        };
        if clip {
            self.save();
            self.rect_path(tb.x, tb.y, tb.w.max(0.0), tb.h.max(0.0), 0.0);
            self.op(b"W n");
        }
        let bottom = tb.y + tb.h;
        for (yoff, para) in &layout.paras {
            if clip && tb.y + yoff > bottom {
                break;
            }
            self.para(tb.x, tb.y + yoff, para);
        }
        if clip {
            self.restore();
        }
    }

    fn para(&mut self, x: f32, y: f32, layout: &ParaLayout) {
        let mut top = y;
        for line in &layout.lines {
            self.line(x, top, line);
            top += line.height;
        }
    }

    fn line(&mut self, x: f32, top: f32, line: &LaidLine) {
        let baseline = top + line.baseline;
        for run in &line.runs {
            if let Some(hl) = run.highlight {
                self.rect_path(x + run.x, top, run.width, line.height, 0.0);
                self.paint(Some(hl), None);
            }
        }
        for run in &line.runs {
            self.run(x, baseline, run);
            if let Some(url) = &run.link {
                let (l, r) = (x + run.x, x + run.x + run.width);
                self.links.push(([l, self.page_h - (top + line.height), r, self.page_h - top], url.clone()));
            }
        }
    }

    fn run(&mut self, x: f32, baseline: f32, run: &GlyphRun) {
        if run.glyphs.is_empty() || run.size <= 0.0 {
            return;
        }
        let fi = self.w.font_index(&run.face);
        self.set_fill(run.color);
        let rx = x + run.x;
        let ry = baseline - run.rise;
        let mode = if run.synth_bold { 2 } else { 0 };
        if run.synth_bold {
            self.set_stroke_color(run.color);
            self.set_line_width(run.size * 0.03);
            if self.st.dash != Dash::Solid {
                self.op(b"[] 0 d");
                self.st.dash = Dash::Solid;
            }
        }
        // Left-to-right complex scripts (Indic, Thai, ...) may reorder or merge characters: give
        // readers the exact reading-order text. Right-to-left runs are left alone: PDF readers
        // apply the bidi algorithm to visually ordered glyphs themselves (as with LibreOffice output),
        // and tagging them would reverse the text a second time.
        let actual_text = run.shaped.as_ref().map(|s| !s.rtl).unwrap_or(false);
        if actual_text {
            self.buf.extend_from_slice(b"/Span << /ActualText ");
            self.buf.extend_from_slice(pdf_text_string(&run.text).as_bytes());
            self.buf.extend_from_slice(b" >> BDC ");
        }
        self.buf.extend_from_slice(b"BT ");
        if self.st.font != (fi, run.size) {
            self.buf.extend_from_slice(b"/F");
            put_int(&mut self.buf, fi as u32);
            self.buf.push(b' ');
            put(&mut self.buf, run.size);
            self.buf.extend_from_slice(b"Tf ");
            self.st.font = (fi, run.size);
        }
        if self.st.render_mode != mode {
            self.buf.push(b'0' + mode);
            self.buf.extend_from_slice(b" Tr ");
            self.st.render_mode = mode;
        }
        if (self.st.char_spacing - run.char_spacing).abs() > 0.001 {
            put_num(&mut self.buf, run.char_spacing, 3);
            self.buf.extend_from_slice(b" Tc ");
            self.st.char_spacing = run.char_spacing;
        }
        // Text space is flipped back (d = -1); a positive c component slants glyphs for synthetic italics.
        self.buf.extend_from_slice(if run.synth_italic { b"1 0 0.21 -1 " } else { b"1 0 0 -1 " });
        put(&mut self.buf, rx);
        put(&mut self.buf, ry);
        self.buf.extend_from_slice(b"Tm ");
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let font = &mut self.w.fonts[fi];
        let hex = |buf: &mut Vec<u8>, new: u16| {
            buf.push(b'<');
            buf.extend_from_slice(&[HEX[(new >> 12) as usize & 15], HEX[(new >> 8) as usize & 15], HEX[(new >> 4) as usize & 15], HEX[new as usize & 15]]);
            buf.push(b'>');
        };
        let record = |font: &mut PdfFont, g: u16, text: &str| -> u16 {
            let new = font.remap.remap(g);
            if new as usize == font.olds.len() {
                font.olds.push(g);
                font.chars.push(text.to_string());
            } else if font.chars[new as usize].is_empty() && !text.is_empty() {
                font.chars[new as usize] = text.to_string();
            }
            new
        };
        match &run.shaped {
            None => {
                // Simple text: one glyph per character, advances straight from the font.
                let mut chars = run.text.chars();
                let mut tmp = [0u8; 4];
                self.buf.push(b'<');
                for &g in &run.glyphs {
                    let ch = chars.next().unwrap_or('\u{FFFD}');
                    let new = record(font, g, ch.encode_utf8(&mut tmp));
                    self.buf.extend_from_slice(&[HEX[(new >> 12) as usize & 15], HEX[(new >> 8) as usize & 15], HEX[(new >> 4) as usize & 15], HEX[new as usize & 15]]);
                }
                self.buf.extend_from_slice(b"> Tj ET\n");
            }
            Some(sh) => {
                // Shaped text: place every glyph where the shaping engine put it. Horizontal
                // corrections go into the TJ array, vertical ones (marks) use the text rise.
                let upem = run.face.upem;
                let size = run.size;
                let (mut pen, mut cur, mut rise) = (0.0f32, 0.0f32, 0.0f32);
                self.buf.push(b'[');
                for (i, &g) in run.glyphs.iter().enumerate() {
                    let [adv, dx, dy] = sh.pos.get(i).copied().unwrap_or([0.0; 3]);
                    let (a, b) = sh.map.get(i).copied().unwrap_or((0, 0));
                    let text = run.text.get(a as usize..b as usize).unwrap_or("");
                    // PDF readers reverse right-to-left text character by character, so a ligature
                    // (e.g. lam-alef) must map to its characters in visual order.
                    let rev: String;
                    let text = if sh.rtl && text.chars().nth(1).is_some() {
                        rev = text.chars().rev().collect();
                        rev.as_str()
                    } else {
                        text
                    };
                    let new = record(font, g, text);
                    if (dy - rise).abs() > 0.01 {
                        self.buf.extend_from_slice(b"] TJ ");
                        put(&mut self.buf, dy);
                        self.buf.extend_from_slice(b"Ts [");
                        rise = dy;
                    }
                    let target = pen + dx;
                    let delta = target - cur;
                    if delta.abs() > 0.005 {
                        put_num(&mut self.buf, -delta * 1000.0 / size, 1);
                    }
                    hex(&mut self.buf, new);
                    // Advance the viewer will apply: the width written to the font's /W array.
                    let w1000 = (run.face.advance(g) as f32 * 1000.0 / upem).round();
                    cur = target + w1000 * size / 1000.0;
                    pen += adv;
                }
                self.buf.extend_from_slice(b"] TJ ");
                if rise != 0.0 {
                    self.buf.extend_from_slice(b"0 Ts ");
                }
                self.buf.extend_from_slice(b"ET\n");
            }
        }
        if actual_text {
            self.buf.extend_from_slice(b"EMC\n");
        }

        if run.underline || run.strike {
            let t = (run.size * 0.055).max(0.4);
            if run.underline {
                self.rect_path(rx, ry + run.size * 0.1, run.width, t, 0.0);
                self.op(b"f");
            }
            if run.strike {
                self.rect_path(rx, ry - run.size * 0.28, run.width, t, 0.0);
                self.op(b"f");
            }
        }
    }
}
