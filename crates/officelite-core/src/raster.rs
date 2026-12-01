//! Image output: renders the page description to pixels and encodes PNG or JPEG.
//!
//! Everything except path coverage is done here: paths are turned into 8-bit coverage masks by
//! `zeno` (pure Rust, no dependencies, Apache-2.0 OR MIT), then composited onto an RGB canvas.
//! Glyphs are rendered from their outlines and cached per size and sub-pixel position, embedded
//! pictures are decoded once per document and pre-reduced before resampling, and the PNG / JPEG
//! encoders are self-contained.

use std::rc::Rc;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use zeno::{Command, Fill, Join, Mask, Origin, Placement, Point, Stroke as ZStroke, Style, Transform};

use crate::chart;
use crate::flate::Deflater;
use crate::fonts::{FontCtx, LoadedFace};
use crate::image::{decode_rgba, ImageSource, Rgba};
use crate::ir::{Cmd, Color, Dash, Page, PathSeg, Stroke, TextBox};
use crate::text::{layout_textbox, GlyphRun, LaidLine, ParaLayout};

/// Encoded image format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
        }
    }

    pub fn parse(s: &str) -> Option<ImageFormat> {
        match s.to_ascii_lowercase().as_str() {
            "png" => Some(ImageFormat::Png),
            "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImageOptions {
    pub format: ImageFormat,
    /// Resolution in dots per inch (72 = one pixel per point). Default 150.
    pub dpi: f32,
    /// JPEG quality 1..=100. Default 90.
    pub jpeg_quality: u8,
    /// Deflate level for PNG, 0..=9. Default 3.
    pub compress_level: u8,
    /// Upper bound for the pixels of one page; the resolution is reduced to stay below it.
    pub max_pixels: u64,
    /// Threads used to encode pages while the next ones are drawn (0 = number of CPU cores).
    pub threads: usize,
}

impl Default for ImageOptions {
    fn default() -> Self {
        ImageOptions { format: ImageFormat::Png, dpi: 150.0, jpeg_quality: 90, compress_level: 3, max_pixels: 100_000_000, threads: 0 }
    }
}

/// An RGB page image (3 bytes per pixel, rows top to bottom).
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub dpi: f32,
}

impl RgbImage {
    pub fn encode(&self, opts: &ImageOptions) -> Vec<u8> {
        match opts.format {
            ImageFormat::Png => encode_png(self, opts.compress_level),
            ImageFormat::Jpeg => encode_jpeg(self, opts.jpeg_quality),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    face: u16,
    gid: u16,
    /// Pixels per em, in 1/16 px.
    ppem: u32,
    /// Sub-pixel position, quarters of a pixel.
    fx: u8,
    fy: u8,
    bold: bool,
    italic: bool,
}

struct GlyphMask {
    data: Vec<u8>,
    pl: Placement,
}

/// Per-document renderer state (glyph and image caches). Not shared between threads.
pub struct Rasterizer {
    glyphs: FxHashMap<GlyphKey, Option<Rc<GlyphMask>>>,
    images: FxHashMap<usize, Option<Rc<Rgba>>>,
    reduced: FxHashMap<(usize, u32), Rc<Rgba>>,
    path: Vec<Command>,
    max_image_pixels: u64,
}

impl Default for Rasterizer {
    fn default() -> Self {
        Rasterizer::new()
    }
}

impl Rasterizer {
    pub fn new() -> Rasterizer {
        Rasterizer { glyphs: FxHashMap::default(), images: FxHashMap::default(), reduced: FxHashMap::default(), path: Vec::new(), max_image_pixels: 80_000_000 }
    }

    /// Render one page at `dpi` (capped so the page stays below `max_pixels`).
    #[inline(never)]
    pub fn render(&mut self, page: &Page, ctx: &mut FontCtx, dpi: f32, max_pixels: u64) -> RgbImage {
        let pw = page.width.max(1.0);
        let ph = page.height.max(1.0);
        let mut scale = (dpi.clamp(1.0, 2400.0)) / 72.0;
        let px = (pw * scale) as f64 * (ph * scale) as f64;
        if px > max_pixels as f64 {
            scale *= (max_pixels as f64 / px).sqrt() as f32;
        }
        let w = ((pw * scale).round() as usize).clamp(1, 30_000);
        let h = ((ph * scale).round() as usize).clamp(1, 30_000);
        let bg = page.background.unwrap_or(Color::WHITE);
        let mut data = vec![0u8; w * h * 3];
        let (r, g, b) = (to8(bg.r), to8(bg.g), to8(bg.b));
        for p in data.chunks_exact_mut(3) {
            p[0] = r;
            p[1] = g;
            p[2] = b;
        }
        let mut p = Painter {
            ras: self,
            ctx,
            w,
            h,
            px: data,
            ts: Transform::new(scale, 0.0, 0.0, scale, 0.0, 0.0),
            clip: Clip { x0: 0, y0: 0, x1: w as i32, y1: h as i32, mask: None },
            stack: Vec::new(),
        };
        for cmd in &page.cmds {
            p.cmd(cmd);
        }
        RgbImage { width: w as u32, height: h as u32, data: p.px, dpi: scale * 72.0 }
    }

    fn image(&mut self, src: &Arc<ImageSource>) -> Option<Rc<Rgba>> {
        let key = Arc::as_ptr(src) as usize;
        if let Some(v) = self.images.get(&key) {
            return v.clone();
        }
        let v = decode_rgba(src, self.max_image_pixels).map(Rc::new);
        self.images.insert(key, v.clone());
        v
    }

    /// The image reduced by an integer factor (box filter), cached.
    fn reduced(&mut self, src: &Arc<ImageSource>, img: &Rc<Rgba>, factor: u32) -> Rc<Rgba> {
        if factor <= 1 {
            return img.clone();
        }
        let key = (Arc::as_ptr(src) as usize, factor);
        if let Some(r) = self.reduced.get(&key) {
            return r.clone();
        }
        let r = Rc::new(box_reduce(img, factor));
        self.reduced.insert(key, r.clone());
        r
    }
}

#[inline(always)]
fn blend_px(p: &mut [u8], cr: u32, cg: u32, cb: u32, a: u32) {
    if a >= 255 {
        p[0] = cr as u8;
        p[1] = cg as u8;
        p[2] = cb as u8;
    } else {
        let ia = 255 - a;
        p[0] = ((cr * a + p[0] as u32 * ia + 127) / 255) as u8;
        p[1] = ((cg * a + p[1] as u32 * ia + 127) / 255) as u8;
        p[2] = ((cb * a + p[2] as u32 * ia + 127) / 255) as u8;
    }
}

fn to8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

#[derive(Clone)]
struct Clip {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    /// Full-page coverage for non-rectangular clips (rotated text boxes).
    mask: Option<Rc<Vec<u8>>>,
}

struct Painter<'a> {
    ras: &'a mut Rasterizer,
    ctx: &'a mut FontCtx,
    w: usize,
    h: usize,
    px: Vec<u8>,
    ts: Transform,
    clip: Clip,
    stack: Vec<(Transform, Clip)>,
}

const KAPPA: f32 = 0.552_284_8;

/// Composition: apply `a` first, then `b` (`b(a(p))`), consistent with `Transform::transform_point`
/// (x' = x*xx + y*yx + x0, y' = x*xy + y*yy + y0). `zeno::Transform::then` mixes up the off-diagonal
/// terms for rotations, so it is not used.
fn mul(a: &Transform, b: &Transform) -> Transform {
    Transform::new(
        a.xx * b.xx + a.xy * b.yx,
        a.xx * b.xy + a.xy * b.yy,
        a.yx * b.xx + a.yy * b.yx,
        a.yx * b.xy + a.yy * b.yy,
        a.x * b.xx + a.y * b.yx + b.x,
        a.x * b.xy + a.y * b.yy + b.y,
    )
}

impl<'a> Painter<'a> {
    fn axis_aligned(&self) -> bool {
        self.ts.xy.abs() < 1e-6 && self.ts.yx.abs() < 1e-6 && self.ts.xx > 0.0 && self.ts.yy > 0.0
    }

    // ---------------------------------------------------------------- compositing

    /// Blend a coverage mask placed at `pl` with a colour.
    #[inline(never)]
    fn blend(&mut self, mask: &[u8], pl: &Placement, ox: i32, oy: i32, color: Color) {
        let alpha = (color.a.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        if alpha == 0 || pl.width == 0 || pl.height == 0 {
            return;
        }
        let (cr, cg, cb) = (to8(color.r) as u32, to8(color.g) as u32, to8(color.b) as u32);
        let left = pl.left + ox;
        let top = pl.top + oy;
        let x0 = left.max(self.clip.x0);
        let y0 = top.max(self.clip.y0);
        let x1 = (left + pl.width as i32).min(self.clip.x1);
        let y1 = (top + pl.height as i32).min(self.clip.y1);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cmask = self.clip.mask.clone();
        let mw = pl.width as usize;
        let (x0u, x1u) = (x0 as usize, x1 as usize);
        for y in y0..y1 {
            let mrow = &mask[(y - top) as usize * mw + (x0 - left) as usize..];
            let prow = y as usize * self.w;
            let dst = &mut self.px[(prow + x0u) * 3..(prow + x1u) * 3];
            match &cmask {
                None => {
                    for (i, p) in dst.chunks_exact_mut(3).enumerate() {
                        let cov = mrow[i] as u32;
                        if cov != 0 {
                            blend_px(p, cr, cg, cb, cov * alpha / 255);
                        }
                    }
                }
                Some(cm) => {
                    let crow = &cm[prow + x0u..prow + x1u];
                    for (i, p) in dst.chunks_exact_mut(3).enumerate() {
                        let cov = mrow[i] as u32 * crow[i] as u32 / 255;
                        if cov != 0 {
                            blend_px(p, cr, cg, cb, cov * alpha / 255);
                        }
                    }
                }
            }
        }
    }

    /// Fill a device-space rectangle with exact (area) coverage at the edges. Used for the
    /// axis-aligned rectangles and lines that make up most of a document (table rules, cell fills).
    fn fill_device_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Color) {
        let alpha = (color.a.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let (x0, x1) = (x0.min(x1).max(self.clip.x0 as f32), x0.max(x1).min(self.clip.x1 as f32));
        let (y0, y1) = (y0.min(y1).max(self.clip.y0 as f32), y0.max(y1).min(self.clip.y1 as f32));
        if alpha == 0 || x0 >= x1 || y0 >= y1 {
            return;
        }
        let (cr, cg, cb) = (to8(color.r) as u32, to8(color.g) as u32, to8(color.b) as u32);
        let cmask = self.clip.mask.clone();
        let (px0, px1) = (x0.floor() as usize, (x1.ceil() as usize).min(self.w));
        let (py0, py1) = (y0.floor() as usize, (y1.ceil() as usize).min(self.h));
        // Horizontal coverage per column is the same for every row: compute it once.
        let cols: Vec<u32> = (px0..px1).map(|x| (((x as f32 + 1.0).min(x1) - (x as f32).max(x0)).clamp(0.0, 1.0) * 256.0) as u32).collect();
        for y in py0..py1 {
            let cy = (((y as f32 + 1.0).min(y1) - (y as f32).max(y0)).clamp(0.0, 1.0) * 256.0) as u32;
            if cy == 0 {
                continue;
            }
            let prow = y * self.w;
            let dst = &mut self.px[(prow + px0) * 3..(prow + px1) * 3];
            for (i, p) in dst.chunks_exact_mut(3).enumerate() {
                let mut a = ((cols[i] * cy) >> 8) * alpha >> 8;
                if let Some(cm) = &cmask {
                    a = a * cm[prow + px0 + i] as u32 / 255;
                }
                if a > 0 {
                    blend_px(p, cr, cg, cb, a.min(255));
                }
            }
        }
    }

    #[inline(never)]
    fn render_path(&self, path: &[Command], style: Style, ts: &Transform) -> (Vec<u8>, Placement) {
        let mut m = Mask::new(path);
        m.style(style).transform(Some(*ts)).origin(Origin::TopLeft);
        m.render()
    }

    fn fill_path(&mut self, path: &[Command], color: Color) {
        if path.is_empty() || color.a <= 0.0 {
            return;
        }
        let (mask, pl) = self.render_path(path, Style::Fill(Fill::NonZero), &self.ts.clone());
        self.blend(&mask, &pl, 0, 0, color);
    }

    fn stroke_path(&mut self, path: &[Command], s: &Stroke) {
        if path.is_empty() || s.width <= 0.0 || s.color.a <= 0.0 {
            return;
        }
        // Hairlines stay visible at low resolution, like in PDF viewers.
        let device_scale = (self.ts.xx * self.ts.yy - self.ts.xy * self.ts.yx).abs().sqrt().max(1e-6);
        let width = s.width.max(0.5 / device_scale);
        let dashes: [f32; 2] = match s.dash {
            Dash::Solid => [0.0, 0.0],
            Dash::Dashed => [(width * 3.5).max(3.0), (width * 2.2).max(2.0)],
            Dash::Dotted => [(width * 1.1).max(1.0), (width * 1.8).max(1.5)],
        };
        let mut st = ZStroke::new(width);
        st.join(Join::Miter).miter_limit(4.0);
        if s.dash != Dash::Solid {
            st.dash(&dashes, 0.0);
        }
        let (mask, pl) = self.render_path(path, Style::Stroke(st), &self.ts.clone());
        self.blend(&mask, &pl, 0, 0, s.color);
    }

    fn paint(&mut self, path: Vec<Command>, fill: Option<Color>, stroke: Option<Stroke>) {
        if let Some(f) = fill {
            self.fill_path(&path, f);
        }
        if let Some(s) = stroke {
            self.stroke_path(&path, &s);
        }
        self.ras.path = path;
    }

    fn take_path(&mut self) -> Vec<Command> {
        let mut p = std::mem::take(&mut self.ras.path);
        p.clear();
        p
    }

    // ---------------------------------------------------------------- geometry

    fn rect_path(p: &mut Vec<Command>, x: f32, y: f32, w: f32, h: f32, radius: f32) {
        let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
        if r <= 0.1 {
            p.push(Command::MoveTo(Point::new(x, y)));
            p.push(Command::LineTo(Point::new(x + w, y)));
            p.push(Command::LineTo(Point::new(x + w, y + h)));
            p.push(Command::LineTo(Point::new(x, y + h)));
            p.push(Command::Close);
            return;
        }
        let k = r * KAPPA;
        let (x1, y1) = (x + w, y + h);
        let pt = Point::new;
        p.push(Command::MoveTo(pt(x + r, y)));
        p.push(Command::LineTo(pt(x1 - r, y)));
        p.push(Command::CurveTo(pt(x1 - r + k, y), pt(x1, y + r - k), pt(x1, y + r)));
        p.push(Command::LineTo(pt(x1, y1 - r)));
        p.push(Command::CurveTo(pt(x1, y1 - r + k), pt(x1 - r + k, y1), pt(x1 - r, y1)));
        p.push(Command::LineTo(pt(x + r, y1)));
        p.push(Command::CurveTo(pt(x + r - k, y1), pt(x, y1 - r + k), pt(x, y1 - r)));
        p.push(Command::LineTo(pt(x, y + r)));
        p.push(Command::CurveTo(pt(x, y + r - k), pt(x + r - k, y), pt(x + r, y)));
        p.push(Command::Close);
    }

    fn save(&mut self) {
        self.stack.push((self.ts, self.clip.clone()));
    }

    fn restore(&mut self) {
        if let Some((ts, clip)) = self.stack.pop() {
            self.ts = ts;
            self.clip = clip;
        }
    }

    /// Intersect the clip with a rectangle in user space.
    fn clip_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let w = w.max(0.0);
        let h = h.max(0.0);
        if self.axis_aligned() {
            let p0 = self.ts.transform_point(Point::new(x, y));
            let p1 = self.ts.transform_point(Point::new(x + w, y + h));
            self.clip.x0 = self.clip.x0.max(p0.x.min(p1.x).round() as i32);
            self.clip.y0 = self.clip.y0.max(p0.y.min(p1.y).round() as i32);
            self.clip.x1 = self.clip.x1.min(p0.x.max(p1.x).round() as i32);
            self.clip.y1 = self.clip.y1.min(p0.y.max(p1.y).round() as i32);
            return;
        }
        // Rotated clip: rasterise the quad into a full-page mask.
        let mut path = Vec::with_capacity(5);
        Self::rect_path(&mut path, x, y, w, h, 0.0);
        let (mask, pl) = self.render_path(&path, Style::Fill(Fill::NonZero), &self.ts.clone());
        let mut full = vec![0u8; self.w * self.h];
        for my in 0..pl.height as i32 {
            let yy = pl.top + my;
            if yy < 0 || yy >= self.h as i32 {
                continue;
            }
            for mx in 0..pl.width as i32 {
                let xx = pl.left + mx;
                if xx < 0 || xx >= self.w as i32 {
                    continue;
                }
                let i = yy as usize * self.w + xx as usize;
                let mut v = mask[(my as u32 * pl.width + mx as u32) as usize];
                if let Some(old) = &self.clip.mask {
                    v = ((v as u32 * old[i] as u32) / 255) as u8;
                }
                full[i] = v;
            }
        }
        self.clip.x0 = self.clip.x0.max(pl.left);
        self.clip.y0 = self.clip.y0.max(pl.top);
        self.clip.x1 = self.clip.x1.min(pl.left + pl.width as i32);
        self.clip.y1 = self.clip.y1.min(pl.top + pl.height as i32);
        self.clip.mask = Some(Rc::new(full));
    }

    // ---------------------------------------------------------------- commands

    fn cmd(&mut self, cmd: &Cmd) {
        match cmd {
            Cmd::Rect { x, y, w, h, fill, stroke, radius } => {
                if *w <= 0.0 || *h <= 0.0 {
                    return;
                }
                if *radius <= 0.1 && self.axis_aligned() && stroke.map(|s| s.dash == Dash::Solid).unwrap_or(true) {
                    let (sx, sy, tx, ty) = (self.ts.xx, self.ts.yy, self.ts.x, self.ts.y);
                    let (dx0, dy0, dx1, dy1) = (x * sx + tx, y * sy + ty, (x + w) * sx + tx, (y + h) * sy + ty);
                    if let Some(f) = fill {
                        self.fill_device_rect(dx0, dy0, dx1, dy1, *f);
                    }
                    if let Some(s) = stroke {
                        if s.width > 0.0 && s.color.a > 0.0 {
                            let hw = (s.width * sx).max(0.5) * 0.5;
                            self.fill_device_rect(dx0 - hw, dy0 - hw, dx1 + hw, dy0 + hw, s.color);
                            self.fill_device_rect(dx0 - hw, dy1 - hw, dx1 + hw, dy1 + hw, s.color);
                            self.fill_device_rect(dx0 - hw, dy0 + hw, dx0 + hw, dy1 - hw, s.color);
                            self.fill_device_rect(dx1 - hw, dy0 + hw, dx1 + hw, dy1 - hw, s.color);
                        }
                    }
                    return;
                }
                let mut p = self.take_path();
                Self::rect_path(&mut p, *x, *y, *w, *h, *radius);
                self.paint(p, *fill, *stroke);
            }
            Cmd::Ellipse { cx, cy, rx, ry, fill, stroke } => {
                if *rx <= 0.0 || *ry <= 0.0 {
                    return;
                }
                let (kx, ky) = (rx * KAPPA, ry * KAPPA);
                let pt = Point::new;
                let mut p = self.take_path();
                p.push(Command::MoveTo(pt(cx + rx, *cy)));
                p.push(Command::CurveTo(pt(cx + rx, cy + ky), pt(cx + kx, cy + ry), pt(*cx, cy + ry)));
                p.push(Command::CurveTo(pt(cx - kx, cy + ry), pt(cx - rx, cy + ky), pt(cx - rx, *cy)));
                p.push(Command::CurveTo(pt(cx - rx, cy - ky), pt(cx - kx, cy - ry), pt(*cx, cy - ry)));
                p.push(Command::CurveTo(pt(cx + kx, cy - ry), pt(cx + rx, cy - ky), pt(cx + rx, *cy)));
                p.push(Command::Close);
                self.paint(p, *fill, *stroke);
            }
            Cmd::Line { x1, y1, x2, y2, stroke } => {
                if self.axis_aligned() && stroke.dash == Dash::Solid && (x1 == x2 || y1 == y2) {
                    if stroke.width <= 0.0 || stroke.color.a <= 0.0 {
                        return;
                    }
                    let (sx, sy, tx, ty) = (self.ts.xx, self.ts.yy, self.ts.x, self.ts.y);
                    let hw = (stroke.width * sx).max(0.5) * 0.5;
                    let (a, b, c, d) = (x1 * sx + tx, y1 * sy + ty, x2 * sx + tx, y2 * sy + ty);
                    if y1 == y2 {
                        self.fill_device_rect(a.min(c), b - hw, a.max(c), b + hw, stroke.color);
                    } else {
                        self.fill_device_rect(a - hw, b.min(d), a + hw, b.max(d), stroke.color);
                    }
                    return;
                }
                let mut p = self.take_path();
                p.push(Command::MoveTo(Point::new(*x1, *y1)));
                p.push(Command::LineTo(Point::new(*x2, *y2)));
                self.paint(p, None, Some(*stroke));
            }
            Cmd::Polygon { points, fill, stroke, closed } => {
                if points.len() < 2 {
                    return;
                }
                let mut p = self.take_path();
                p.push(Command::MoveTo(Point::new(points[0].0, points[0].1)));
                for q in &points[1..] {
                    p.push(Command::LineTo(Point::new(q.0, q.1)));
                }
                if *closed {
                    p.push(Command::Close);
                }
                // An open polygon is never filled (PDF fills it implicitly closed; keep that behaviour).
                self.paint(p, *fill, *stroke);
            }
            Cmd::Path { segs, fill, stroke } => {
                let mut p = self.take_path();
                for s in segs {
                    p.push(match *s {
                        PathSeg::MoveTo(x, y) => Command::MoveTo(Point::new(x, y)),
                        PathSeg::LineTo(x, y) => Command::LineTo(Point::new(x, y)),
                        PathSeg::CurveTo(a, b, c, d, e, f) => Command::CurveTo(Point::new(a, b), Point::new(c, d), Point::new(e, f)),
                        PathSeg::Close => Command::Close,
                    });
                }
                self.paint(p, *fill, *stroke);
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
                let t = Transform::new(m[0], m[1], m[2], m[3], m[4], m[5]);
                self.ts = mul(&t, &self.ts);
            }
            Cmd::PushClip { x, y, w, h } => {
                self.save();
                self.clip_rect(*x, *y, *w, *h);
            }
            Cmd::Pop => self.restore(),
        }
    }

    fn text_box(&mut self, tb: &TextBox) {
        let Some(layout) = layout_textbox(self.ctx, tb) else { return };
        if tb.clip {
            self.save();
            self.clip_rect(tb.x, tb.y, tb.w, tb.h);
        }
        let bottom = tb.y + tb.h;
        for (yoff, para) in &layout.paras {
            if tb.clip && tb.y + yoff > bottom {
                break;
            }
            self.para(tb.x, tb.y + yoff, para);
        }
        if tb.clip {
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
        for run in &line.runs {
            if let Some(hl) = run.highlight {
                let mut p = self.take_path();
                Self::rect_path(&mut p, x + run.x, top, run.width, line.height, 0.0);
                self.paint(p, Some(hl), None);
            }
        }
        let baseline = top + line.baseline;
        for run in &line.runs {
            self.run(x, baseline, run);
        }
    }

    fn run(&mut self, x: f32, baseline: f32, run: &GlyphRun) {
        if run.glyphs.is_empty() || run.size <= 0.0 {
            return;
        }
        let face = run.face.clone();
        let rx = x + run.x;
        let ry = baseline - run.rise;
        let upem = face.upem;
        let mut pen = 0.0f32;
        for (i, &g) in run.glyphs.iter().enumerate() {
            let (gx, gy, adv) = match &run.shaped {
                Some(sh) => {
                    let [adv, dx, dy] = sh.pos.get(i).copied().unwrap_or([0.0; 3]);
                    (rx + pen + dx, ry - dy, adv)
                }
                None => (rx + pen, ry, face.advance(g) as f32 * run.size / upem + run.char_spacing),
            };
            self.glyph(&face, g, run.size, gx, gy, run.synth_bold, run.synth_italic, run.color);
            pen += adv;
        }
        if run.underline || run.strike {
            let t = (run.size * 0.055).max(0.4);
            if run.underline {
                let mut p = self.take_path();
                Self::rect_path(&mut p, rx, ry + run.size * 0.1, run.width, t, 0.0);
                self.paint(p, Some(run.color), None);
            }
            if run.strike {
                let mut p = self.take_path();
                Self::rect_path(&mut p, rx, ry - run.size * 0.28, run.width, t, 0.0);
                self.paint(p, Some(run.color), None);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn glyph(&mut self, face: &Arc<LoadedFace>, gid: u16, size: f32, x: f32, y: f32, bold: bool, italic: bool, color: Color) {
        let s = size / face.upem;
        let skew = if italic { 0.21 } else { 0.0 };
        if self.axis_aligned() && (self.ts.xx - self.ts.yy).abs() < 1e-4 {
            // Cached path: glyph rasterised once per pixel size and quarter-pixel position.
            let o = self.ts.transform_point(Point::new(x, y));
            let ppem = size * self.ts.xx;
            if ppem < 0.3 {
                return;
            }
            let (ix, iy) = (o.x.floor(), o.y.floor());
            let fx = ((o.x - ix) * 4.0).floor().clamp(0.0, 3.0) as u8;
            let fy = ((o.y - iy) * 4.0).floor().clamp(0.0, 3.0) as u8;
            let key = GlyphKey { face: face.id, gid, ppem: (ppem * 16.0).round() as u32, fx, fy, bold, italic };
            let cached = match self.ras.glyphs.get(&key) {
                Some(c) => c.clone(),
                None => {
                    let k = ppem / face.upem;
                    let ts = Transform::new(k, 0.0, skew * k, -k, fx as f32 * 0.25, fy as f32 * 0.25);
                    let m = self.glyph_mask(face, gid, &ts, if bold { size * 0.03 * self.ts.xx } else { 0.0 }).map(Rc::new);
                    // Very large glyphs (titles at high resolution) are not worth keeping.
                    if ppem < 300.0 {
                        self.ras.glyphs.insert(key, m.clone());
                    }
                    m
                }
            };
            if let Some(gm) = cached {
                self.blend(&gm.data, &gm.pl, ix as i32, iy as i32, color);
            }
            return;
        }
        // Rotated / skewed context: rasterise with the full transform.
        let local = Transform::new(s, 0.0, skew * s, -s, x, y);
        let ts = mul(&local, &self.ts);
        let det = (self.ts.xx * self.ts.yy - self.ts.xy * self.ts.yx).abs().sqrt();
        if let Some(gm) = self.glyph_mask(face, gid, &ts, if bold { size * 0.03 * det } else { 0.0 }) {
            self.blend(&gm.data, &gm.pl, 0, 0, color);
        }
    }

    /// Coverage of a glyph outline under `ts` (font units -> device pixels). `bold` is an extra
    /// stroke width in device pixels for synthetic bold.
    #[inline(never)]
    fn glyph_mask(&mut self, face: &LoadedFace, gid: u16, ts: &Transform, bold: f32) -> Option<GlyphMask> {
        let mut b = OutlineToPath { cmds: std::mem::take(&mut self.ras.path) };
        b.cmds.clear();
        if !face.outline(gid, &mut b) || b.cmds.is_empty() {
            self.ras.path = b.cmds;
            return None;
        }
        let (mut data, pl) = self.render_path(&b.cmds, Style::Fill(Fill::NonZero), ts);
        if bold > 0.0 {
            // Stroke in font units so it scales with the transform: width = device px / scale.
            let scale = (ts.xx * ts.yy - ts.xy * ts.yx).abs().sqrt().max(1e-6);
            let st = ZStroke::new(bold / scale);
            let mut m = Mask::new(&b.cmds);
            m.style(Style::Stroke(st)).transform(Some(*ts)).origin(Origin::TopLeft);
            let (sd, sp) = m.render();
            // Merge the stroke mask into a buffer covering both.
            let left = pl.left.min(sp.left);
            let top = pl.top.min(sp.top);
            let right = (pl.left + pl.width as i32).max(sp.left + sp.width as i32);
            let bottom = (pl.top + pl.height as i32).max(sp.top + sp.height as i32);
            let (w, h) = ((right - left) as u32, (bottom - top) as u32);
            let mut merged = vec![0u8; (w * h) as usize];
            for (src, p) in [(&data, &pl), (&sd, &sp)] {
                for yy in 0..p.height {
                    for xx in 0..p.width {
                        let v = src[(yy * p.width + xx) as usize];
                        let i = ((yy as i32 + p.top - top) as u32 * w + (xx as i32 + p.left - left) as u32) as usize;
                        merged[i] = merged[i].max(v);
                    }
                }
            }
            data = merged;
            self.ras.path = b.cmds;
            return Some(GlyphMask { data, pl: Placement { left, top, width: w, height: h } });
        }
        self.ras.path = b.cmds;
        Some(GlyphMask { data, pl })
    }

    fn image(&mut self, x: f32, y: f32, w: f32, h: f32, src: &Arc<ImageSource>, crop: Option<[f32; 4]>) {
        if w <= 0.5 || h <= 0.5 {
            return;
        }
        let Some(img) = self.ras.image(src) else {
            // Unsupported format (EMF/WMF/...): the same neutral placeholder as in PDF output.
            let mut p = self.take_path();
            Self::rect_path(&mut p, x, y, w, h, 0.0);
            self.paint(p, Some(Color::rgb(0.95, 0.96, 0.98)), Some(Stroke::solid(Color::rgb(0.78, 0.81, 0.86), 0.6)));
            return;
        };
        let (mut ix, mut iy, mut iw, mut ih) = (x, y, w, h);
        let mut clipped = false;
        if let Some([l, t, r, b]) = crop {
            let vis_w = 1.0 - l - r;
            let vis_h = 1.0 - t - b;
            if vis_w > 0.01 && vis_h > 0.01 && (l.abs() > 0.001 || t.abs() > 0.001 || r.abs() > 0.001 || b.abs() > 0.001) {
                self.save();
                self.clip_rect(x, y, w, h);
                clipped = true;
                iw = w / vis_w;
                ih = h / vis_h;
                ix = x - l * iw;
                iy = y - t * ih;
            }
        }
        // Image pixel (u, v) -> device.
        let (sw, sh) = (img.width as f32, img.height as f32);
        let to_user = Transform::new(iw / sw, 0.0, 0.0, ih / sh, ix, iy);
        let m = mul(&to_user, &self.ts);
        // Source pixels per device pixel: reduce large photos first so sampling does not alias.
        let dev_w = (m.xx * m.xx + m.xy * m.xy).sqrt();
        let dev_h = (m.yx * m.yx + m.yy * m.yy).sqrt();
        let ratio = (1.0 / dev_w.max(1e-6)).min(1.0 / dev_h.max(1e-6));
        let factor = if ratio >= 2.0 { ratio.floor() as u32 } else { 1 };
        let src_img = self.ras.reduced(src, &img, factor);
        let f = factor as f32 * (src_img.width as f32 / (img.width as f32 / factor as f32)).max(1e-6);
        let m = mul(&Transform::new(f, 0.0, 0.0, f, 0.0, 0.0), &m);
        self.draw_rgba(&src_img, &m);
        if clipped {
            self.restore();
        }
    }

    /// Draw premultiplied RGBA with bilinear sampling through the affine map `m` (image px -> device px).
    #[inline(never)]
    fn draw_rgba(&mut self, img: &Rgba, m: &Transform) {
        let (sw, sh) = (img.width as f32, img.height as f32);
        let det = m.xx * m.yy - m.xy * m.yx;
        if det.abs() < 1e-9 {
            return;
        }
        // Inverse transform.
        let inv = Transform::new(m.yy / det, -m.xy / det, -m.yx / det, m.xx / det, (m.yx * m.y - m.yy * m.x) / det, (m.xy * m.x - m.xx * m.y) / det);
        let corners = [(0.0, 0.0), (sw, 0.0), (0.0, sh), (sw, sh)].map(|(u, v)| m.transform_point(Point::new(u, v)));
        let minx = corners.iter().map(|p| p.x).fold(f32::MAX, f32::min).floor().max(self.clip.x0 as f32) as i32;
        let maxx = corners.iter().map(|p| p.x).fold(f32::MIN, f32::max).ceil().min(self.clip.x1 as f32) as i32;
        let miny = corners.iter().map(|p| p.y).fold(f32::MAX, f32::min).floor().max(self.clip.y0 as f32) as i32;
        let maxy = corners.iter().map(|p| p.y).fold(f32::MIN, f32::max).ceil().min(self.clip.y1 as f32) as i32;
        if minx >= maxx || miny >= maxy {
            return;
        }
        let (iw, ih) = (img.width as i32, img.height as i32);
        let d = &img.data;
        let texel = |x: i32, y: i32| -> [u32; 4] {
            let x = x.clamp(0, iw - 1) as usize;
            let y = y.clamp(0, ih - 1) as usize;
            let o = (y * iw as usize + x) * 4;
            [d[o] as u32, d[o + 1] as u32, d[o + 2] as u32, d[o + 3] as u32]
        };
        let cmask = self.clip.mask.clone();
        for py in miny..maxy {
            let prow = py as usize * self.w;
            for px in minx..maxx {
                let s = inv.transform_point(Point::new(px as f32 + 0.5, py as f32 + 0.5));
                if s.x < 0.0 || s.y < 0.0 || s.x >= sw || s.y >= sh {
                    continue;
                }
                let (fx, fy) = (s.x - 0.5, s.y - 0.5);
                let (x0, y0) = (fx.floor() as i32, fy.floor() as i32);
                let (ax, ay) = (((fx - x0 as f32) * 256.0) as u32, ((fy - y0 as f32) * 256.0) as u32);
                let (c00, c10, c01, c11) = (texel(x0, y0), texel(x0 + 1, y0), texel(x0, y0 + 1), texel(x0 + 1, y0 + 1));
                let mut c = [0u32; 4];
                for k in 0..4 {
                    let top = c00[k] * (256 - ax) + c10[k] * ax;
                    let bot = c01[k] * (256 - ax) + c11[k] * ax;
                    c[k] = (top * (256 - ay) + bot * ay + (1 << 15)) >> 16;
                }
                let mut a = c[3];
                if let Some(cm) = &cmask {
                    let cv = cm[prow + px as usize] as u32;
                    a = a * cv / 255;
                    for v in c.iter_mut().take(3) {
                        *v = *v * cv / 255;
                    }
                }
                if a == 0 {
                    continue;
                }
                let o = (prow + px as usize) * 3;
                let p = &mut self.px[o..o + 3];
                let ia = 255 - a.min(255);
                // Premultiplied source over: out = src + dst * (1 - a)
                p[0] = (c[0] + (p[0] as u32 * ia + 127) / 255).min(255) as u8;
                p[1] = (c[1] + (p[1] as u32 * ia + 127) / 255).min(255) as u8;
                p[2] = (c[2] + (p[2] as u32 * ia + 127) / 255).min(255) as u8;
            }
        }
    }
}

/// Box-filter reduction by an integer factor.
#[inline(never)]
fn box_reduce(img: &Rgba, f: u32) -> Rgba {
    let w = (img.width / f).max(1);
    let h = (img.height / f).max(1);
    let mut out = vec![0u8; (w * h * 4) as usize];
    let iw = img.width as usize;
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0u32; 4];
            let mut n = 0u32;
            for yy in (y * f)..((y + 1) * f).min(img.height) {
                for xx in (x * f)..((x + 1) * f).min(img.width) {
                    let o = (yy as usize * iw + xx as usize) * 4;
                    for k in 0..4 {
                        acc[k] += img.data[o + k] as u32;
                    }
                    n += 1;
                }
            }
            let o = ((y * w + x) * 4) as usize;
            for k in 0..4 {
                out[o + k] = (acc[k] / n.max(1)) as u8;
            }
        }
    }
    Rgba { width: w, height: h, data: out }
}

struct OutlineToPath {
    cmds: Vec<Command>,
}

impl ttf_parser::OutlineBuilder for OutlineToPath {
    fn move_to(&mut self, x: f32, y: f32) {
        self.cmds.push(Command::MoveTo(Point::new(x, y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.cmds.push(Command::LineTo(Point::new(x, y)));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.cmds.push(Command::QuadTo(Point::new(x1, y1), Point::new(x, y)));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.cmds.push(Command::CurveTo(Point::new(x1, y1), Point::new(x2, y2), Point::new(x, y)));
    }
    fn close(&mut self) {
        self.cmds.push(Command::Close);
    }
}

// ---------------------------------------------------------------- PNG

fn crc_table() -> &'static [u32; 256] {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (n, e) in t.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    })
}

fn crc32(parts: &[&[u8]]) -> u32 {
    let t = crc_table();
    let mut c = 0xFFFF_FFFFu32;
    for p in parts {
        for &b in *p {
            c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
    }
    c ^ 0xFFFF_FFFF
}

fn png_chunk(out: &mut Vec<u8>, typ: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(body);
    out.extend_from_slice(&crc32(&[typ, body]).to_be_bytes());
}

/// Encode an RGB image as PNG (adaptive row filters, zlib via the shared deflater).
#[inline(never)]
pub fn encode_png(img: &RgbImage, level: u8) -> Vec<u8> {
    let (w, h) = (img.width as usize, img.height as usize);
    let stride = w * 3;
    let mut raw = vec![0u8; (stride + 1) * h];
    let mut sub = vec![0u8; stride];
    for y in 0..h {
        let cur = &img.data[y * stride..(y + 1) * stride];
        let dst = &mut raw[y * (stride + 1)..(y + 1) * (stride + 1)];
        let prev = if y > 0 { Some(&img.data[(y - 1) * stride..y * stride]) } else { None };
        // Rows equal to the previous one (blank margins, table interiors) compress to zeros with "Up".
        if prev == Some(cur) {
            dst[0] = 2;
            continue;
        }
        // Otherwise choose between "Sub" and "Up" by the smaller sum of absolute values (two cheap,
        // vectorisable passes; Average / Paeth rarely win on rendered documents).
        sub[..3.min(stride)].copy_from_slice(&cur[..3.min(stride)]);
        for i in 3..stride {
            sub[i] = cur[i].wrapping_sub(cur[i - 3]);
        }
        let score = |v: &[u8]| -> u64 { v.iter().map(|&b| (b as i8).unsigned_abs() as u64).sum() };
        let s_sub = score(&sub);
        match prev {
            Some(p) => {
                let row = &mut dst[1..];
                for i in 0..stride {
                    row[i] = cur[i].wrapping_sub(p[i]);
                }
                if score(row) <= s_sub {
                    dst[0] = 2;
                } else {
                    dst[0] = 1;
                    dst[1..].copy_from_slice(&sub);
                }
            }
            None => {
                dst[0] = 1;
                dst[1..].copy_from_slice(&sub);
            }
        }
    }
    let mut z = Vec::new();
    Deflater::new(level.max(1)).compress_zlib(&raw, &mut z);
    let mut out = Vec::with_capacity(z.len() + 128);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    let ppm = (img.dpi / 0.0254).round() as u32;
    let mut phys = Vec::with_capacity(9);
    phys.extend_from_slice(&ppm.to_be_bytes());
    phys.extend_from_slice(&ppm.to_be_bytes());
    phys.push(1);
    png_chunk(&mut out, b"pHYs", &phys);
    png_chunk(&mut out, b"IDAT", &z);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

// ---------------------------------------------------------------- JPEG (baseline, 4:2:0)

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const Q_LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120,
    101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const Q_CHROMA: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
];

// Standard Huffman tables (ITU T.81 Annex K.3).
const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62,
    0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57,
    0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
    0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8,
    0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72,
    0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56,
    0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
    0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6,
    0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// Code table: (code, length) per symbol.
fn huff_codes(bits: &[u8; 16], vals: &[u8]) -> [(u16, u8); 256] {
    let mut t = [(0u16, 0u8); 256];
    let mut code = 0u16;
    let mut k = 0usize;
    for (len_minus_1, &n) in bits.iter().enumerate() {
        for _ in 0..n {
            t[vals[k] as usize] = (code, len_minus_1 as u8 + 1);
            code += 1;
            k += 1;
        }
        code <<= 1;
    }
    t
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, code: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.acc = (self.acc << len) | (code & ((1 << len) - 1));
        self.n += len;
        while self.n >= 8 {
            let b = ((self.acc >> (self.n - 8)) & 0xFF) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
            self.n -= 8;
        }
        self.acc &= (1 << self.n) - 1;
    }
    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad);
        }
    }
}

fn scaled_quant(base: &[u16; 64], quality: u8) -> [u16; 64] {
    let q = quality.clamp(1, 100) as u32;
    let s = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut t = [0u16; 64];
    for i in 0..64 {
        t[i] = ((base[i] as u32 * s + 50) / 100).clamp(1, 255) as u16;
    }
    t
}

fn dct_table() -> &'static [[f32; 8]; 8] {
    static T: std::sync::OnceLock<[[f32; 8]; 8]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut c = [[0f32; 8]; 8];
        for (u, row) in c.iter_mut().enumerate() {
            let cu = if u == 0 { (0.125f32).sqrt() } else { 0.5 };
            for (x, v) in row.iter_mut().enumerate() {
                *v = cu * (((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI) / 16.0).cos();
            }
        }
        c
    })
}

/// Forward DCT + quantisation of one 8x8 block (values level-shifted by -128). Output in zigzag order.
fn fdct_quant(block: &[f32; 64], q: &[u16; 64], out: &mut [i32; 64]) {
    // Flat blocks (page margins, filled areas: most of a document) only have a DC term:
    // for this orthonormal DCT, DC = 8 * value.
    let v0 = block[0];
    if block.iter().all(|v| *v == v0) {
        out.fill(0);
        out[0] = (8.0 * v0 / q[0] as f32).round() as i32;
        return;
    }
    let c = dct_table();
    let mut tmp = [0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            let mut s = 0.0;
            for x in 0..8 {
                s += c[u][x] * block[y * 8 + x];
            }
            tmp[y * 8 + u] = s;
        }
    }
    let mut coef = [0f32; 64];
    for u in 0..8 {
        for v in 0..8 {
            let mut s = 0.0;
            for y in 0..8 {
                s += c[v][y] * tmp[y * 8 + u];
            }
            coef[v * 8 + u] = s;
        }
    }
    for (k, &zz) in ZIGZAG.iter().enumerate() {
        out[k] = (coef[zz] / q[zz] as f32).round() as i32;
    }
}

fn bit_size(v: i32) -> u32 {
    32 - v.unsigned_abs().leading_zeros()
}

struct Enc {
    dc: [(u16, u8); 256],
    ac: [(u16, u8); 256],
}

fn encode_block(bw: &mut BitWriter, coefs: &[i32; 64], prev_dc: &mut i32, t: &Enc) {
    let diff = coefs[0] - *prev_dc;
    *prev_dc = coefs[0];
    let n = bit_size(diff);
    let (code, len) = t.dc[n as usize];
    bw.put(code as u32, len as u32);
    if n > 0 {
        let v = if diff < 0 { diff - 1 } else { diff };
        bw.put(v as u32, n);
    }
    let mut run = 0u32;
    for &c in &coefs[1..] {
        if c == 0 {
            run += 1;
            continue;
        }
        while run >= 16 {
            let (code, len) = t.ac[0xF0];
            bw.put(code as u32, len as u32);
            run -= 16;
        }
        let n = bit_size(c);
        let (code, len) = t.ac[((run << 4) | n) as usize];
        bw.put(code as u32, len as u32);
        let v = if c < 0 { c - 1 } else { c };
        bw.put(v as u32, n);
        run = 0;
    }
    if run > 0 {
        let (code, len) = t.ac[0x00];
        bw.put(code as u32, len as u32);
    }
}

/// Encode an RGB image as a baseline JPEG (YCbCr 4:2:0, standard tables).
#[inline(never)]
pub fn encode_jpeg(img: &RgbImage, quality: u8) -> Vec<u8> {
    let (w, h) = (img.width as usize, img.height as usize);
    let ql = scaled_quant(&Q_LUMA, quality);
    let qc = scaled_quant(&Q_CHROMA, quality);
    let mut out: Vec<u8> = Vec::with_capacity(w * h / 4 + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]);
    // JFIF with the resolution.
    let dpi = img.dpi.round().clamp(1.0, 65535.0) as u16;
    out.extend_from_slice(&[0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 1, 1]);
    out.extend_from_slice(&dpi.to_be_bytes());
    out.extend_from_slice(&dpi.to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    for (id, q) in [(0u8, &ql), (1u8, &qc)] {
        out.extend_from_slice(&[0xFF, 0xDB, 0, 67, id]);
        for &zz in ZIGZAG.iter() {
            out.push(q[zz] as u8);
        }
    }
    out.extend_from_slice(&[0xFF, 0xC0, 0, 17, 8]);
    out.extend_from_slice(&(h as u16).to_be_bytes());
    out.extend_from_slice(&(w as u16).to_be_bytes());
    out.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    for (class_id, bits, vals) in [(0x00u8, &DC_LUMA_BITS, &DC_VALS[..]), (0x10, &AC_LUMA_BITS, &AC_LUMA_VALS[..]), (0x01, &DC_CHROMA_BITS, &DC_VALS[..]), (0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS[..])] {
        let len = 2 + 1 + 16 + vals.len();
        out.extend_from_slice(&[0xFF, 0xC4]);
        out.extend_from_slice(&(len as u16).to_be_bytes());
        out.push(class_id);
        out.extend_from_slice(bits);
        out.extend_from_slice(vals);
    }
    out.extend_from_slice(&[0xFF, 0xDA, 0, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let luma = Enc { dc: huff_codes(&DC_LUMA_BITS, &DC_VALS), ac: huff_codes(&AC_LUMA_BITS, &AC_LUMA_VALS) };
    let chroma = Enc { dc: huff_codes(&DC_CHROMA_BITS, &DC_VALS), ac: huff_codes(&AC_CHROMA_BITS, &AC_CHROMA_VALS) };
    let mut bw = BitWriter { out, acc: 0, n: 0 };
    let (mut dy, mut dcb, mut dcr) = (0i32, 0i32, 0i32);
    let px = |x: usize, y: usize| -> (f32, f32, f32) {
        let x = x.min(w - 1);
        let y = y.min(h - 1);
        let o = (y * w + x) * 3;
        let (r, g, b) = (img.data[o] as f32, img.data[o + 1] as f32, img.data[o + 2] as f32);
        (0.299 * r + 0.587 * g + 0.114 * b, -0.168_736 * r - 0.331_264 * g + 0.5 * b + 128.0, 0.5 * r - 0.418_688 * g - 0.081_312 * b + 128.0)
    };
    let mut yb = [[0f32; 64]; 4];
    let mut cb = [0f32; 64];
    let mut cr = [0f32; 64];
    let mut coefs = [0i32; 64];
    for my in (0..h).step_by(16) {
        for mx in (0..w).step_by(16) {
            cb.fill(0.0);
            cr.fill(0.0);
            for yy in 0..16 {
                for xx in 0..16 {
                    let (y, u, v) = px(mx + xx, my + yy);
                    let bi = (yy / 8) * 2 + xx / 8;
                    yb[bi][(yy % 8) * 8 + xx % 8] = y - 128.0;
                    let ci = (yy / 2) * 8 + xx / 2;
                    cb[ci] += (u - 128.0) * 0.25;
                    cr[ci] += (v - 128.0) * 0.25;
                }
            }
            for b in &yb {
                fdct_quant(b, &ql, &mut coefs);
                encode_block(&mut bw, &coefs, &mut dy, &luma);
            }
            fdct_quant(&cb, &qc, &mut coefs);
            encode_block(&mut bw, &coefs, &mut dcb, &chroma);
            fdct_quant(&cr, &qc, &mut coefs);
            encode_block(&mut bw, &coefs, &mut dcr, &chroma);
        }
    }
    bw.flush();
    let mut out = bw.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_composition_matches_point_mapping() {
        let a = Transform::new(0.866, 0.5, -0.5, 0.866, 10.0, 20.0);
        let b = Transform::new(2.0, 0.3, -0.2, 1.5, -5.0, 7.0);
        let p = Point::new(3.0, -4.0);
        let expect = b.transform_point(a.transform_point(p));
        let got = mul(&a, &b).transform_point(p);
        assert!((expect.x - got.x).abs() < 1e-4 && (expect.y - got.y).abs() < 1e-4);
    }

    #[test]
    fn huffman_tables_are_complete() {
        assert_eq!(AC_LUMA_BITS.iter().map(|b| *b as usize).sum::<usize>(), AC_LUMA_VALS.len());
        assert_eq!(AC_CHROMA_BITS.iter().map(|b| *b as usize).sum::<usize>(), AC_CHROMA_VALS.len());
        assert_eq!(DC_LUMA_BITS.iter().map(|b| *b as usize).sum::<usize>(), 12);
        assert_eq!(DC_CHROMA_BITS.iter().map(|b| *b as usize).sum::<usize>(), 12);
    }

    fn gradient(w: u32, h: u32) -> RgbImage {
        let mut data = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) % 256) as u8]);
            }
        }
        RgbImage { width: w, height: h, data, dpi: 96.0 }
    }

    #[test]
    fn png_round_trip() {
        let img = gradient(37, 21);
        let png = encode_png(&img, 3);
        let src = ImageSource::new(png);
        let back = decode_rgba(&src, u64::MAX).expect("our PNG decodes");
        assert_eq!((back.width, back.height), (37, 21));
        for i in 0..(37 * 21) as usize {
            assert_eq!(&back.data[i * 4..i * 4 + 3], &img.data[i * 3..i * 3 + 3]);
        }
    }

    #[test]
    fn jpeg_round_trip_is_close() {
        let img = gradient(53, 29);
        let jpg = encode_jpeg(&img, 92);
        let back = decode_rgba(&ImageSource::new(jpg), u64::MAX).expect("our JPEG decodes");
        assert_eq!((back.width, back.height), (53, 29));
        let mut err = 0f64;
        for i in 0..(53 * 29) as usize {
            for k in 0..3 {
                err += (back.data[i * 4 + k] as f64 - img.data[i * 3 + k] as f64).abs();
            }
        }
        let mean = err / (53.0 * 29.0 * 3.0);
        assert!(mean < 6.0, "mean abs error {}", mean);
    }
}
