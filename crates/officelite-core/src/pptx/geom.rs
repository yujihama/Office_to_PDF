//! Shape outlines: preset geometries, custom geometry paths and line-end arrowheads.
//! All paths are produced in shape-local coordinates (`0..w`, `0..h`) in points.

use std::f32::consts::{FRAC_PI_2, PI, TAU};

use rustc_hash::FxHashMap;

use crate::ir::PathSeg;
use crate::ooxml::{attr, attr_bool, attr_f64, child, children, elements, local};

use super::N;

#[derive(Clone, Debug)]
pub(crate) struct GeomPath {
    pub segs: Vec<PathSeg>,
    pub fill: bool,
    pub stroke: bool,
    /// Brightness tweak of the fill for 3-D looking presets (< 0 darker, > 0 lighter).
    pub shade: f32,
}

#[derive(Clone, Debug)]
pub(crate) enum Outline {
    /// Rectangle with a corner radius (0 = sharp).
    Rect(f32),
    Ellipse,
    Paths(Vec<GeomPath>),
}

#[derive(Clone, Debug)]
pub(crate) struct Geom {
    pub outline: Outline,
    /// Text area insets (left, top, right, bottom) in points.
    pub text_inset: [f32; 4],
    /// Open line-like shape: fill is ignored and arrowheads may be attached.
    pub is_line: bool,
}

impl Geom {
    pub(crate) fn rect() -> Geom {
        Geom { outline: Outline::Rect(0.0), text_inset: [0.0; 4], is_line: false }
    }
    fn paths(paths: Vec<GeomPath>) -> Geom {
        Geom { outline: Outline::Paths(paths), text_inset: [0.0; 4], is_line: false }
    }
    fn poly(pts: &[(f32, f32)]) -> Geom {
        Geom::paths(vec![polygon(pts, true)])
    }
    fn inset(mut self, l: f32, t: f32, r: f32, b: f32) -> Geom {
        self.text_inset = [l, t, r, b];
        self
    }
}

fn polygon(pts: &[(f32, f32)], closed: bool) -> GeomPath {
    let mut segs = Vec::with_capacity(pts.len() + 1);
    for (i, p) in pts.iter().enumerate() {
        segs.push(if i == 0 { PathSeg::MoveTo(p.0, p.1) } else { PathSeg::LineTo(p.0, p.1) });
    }
    if closed {
        segs.push(PathSeg::Close);
    }
    GeomPath { segs, fill: closed, stroke: true, shade: 0.0 }
}

fn open_path(segs: Vec<PathSeg>) -> GeomPath {
    GeomPath { segs, fill: false, stroke: true, shade: 0.0 }
}

/// Append an elliptical arc (angles in radians, y axis pointing down, positive sweep = clockwise on screen).
/// The current point must already be at the arc start.
pub(crate) fn arc_to(segs: &mut Vec<PathSeg>, cx: f32, cy: f32, rx: f32, ry: f32, start: f32, sweep: f32) {
    if sweep.abs() < 1e-5 {
        return;
    }
    let n = (sweep.abs() / FRAC_PI_2).ceil().max(1.0) as usize;
    let step = sweep / n as f32;
    let k = 4.0 / 3.0 * (step / 4.0).tan();
    let mut a = start;
    for _ in 0..n {
        let b = a + step;
        let (sa, ca) = a.sin_cos();
        let (sb, cb) = b.sin_cos();
        segs.push(PathSeg::CurveTo(cx + rx * (ca - k * sa), cy + ry * (sa + k * ca), cx + rx * (cb + k * sb), cy + ry * (sb - k * cb), cx + rx * cb, cy + ry * sb));
        a = b;
    }
}

fn ellipse_path(cx: f32, cy: f32, rx: f32, ry: f32, clockwise: bool) -> Vec<PathSeg> {
    let mut segs = vec![PathSeg::MoveTo(cx + rx, cy)];
    arc_to(&mut segs, cx, cy, rx, ry, 0.0, if clockwise { TAU } else { -TAU });
    segs.push(PathSeg::Close);
    segs
}

#[derive(Clone, Copy)]
enum Corner {
    Square,
    Round(f32),
    Snip(f32),
}

/// Rectangle with individually styled corners (top-left, top-right, bottom-right, bottom-left).
fn corner_rect(w: f32, h: f32, c: [Corner; 4]) -> GeomPath {
    let size = |c: Corner| match c {
        Corner::Square => 0.0,
        Corner::Round(r) | Corner::Snip(r) => r,
    };
    let mut s: Vec<PathSeg> = Vec::new();
    s.push(PathSeg::MoveTo(size(c[0]), 0.0));
    s.push(PathSeg::LineTo(w - size(c[1]), 0.0));
    match c[1] {
        Corner::Round(r) if r > 0.0 => arc_to(&mut s, w - r, r, r, r, -FRAC_PI_2, FRAC_PI_2),
        Corner::Snip(r) if r > 0.0 => s.push(PathSeg::LineTo(w, r)),
        _ => {}
    }
    s.push(PathSeg::LineTo(w, h - size(c[2])));
    match c[2] {
        Corner::Round(r) if r > 0.0 => arc_to(&mut s, w - r, h - r, r, r, 0.0, FRAC_PI_2),
        Corner::Snip(r) if r > 0.0 => s.push(PathSeg::LineTo(w - r, h)),
        _ => {}
    }
    s.push(PathSeg::LineTo(size(c[3]), h));
    match c[3] {
        Corner::Round(r) if r > 0.0 => arc_to(&mut s, r, h - r, r, r, FRAC_PI_2, FRAC_PI_2),
        Corner::Snip(r) if r > 0.0 => s.push(PathSeg::LineTo(0.0, h - r)),
        _ => {}
    }
    s.push(PathSeg::LineTo(0.0, size(c[0])));
    match c[0] {
        Corner::Round(r) if r > 0.0 => arc_to(&mut s, r, r, r, r, PI, FRAC_PI_2),
        Corner::Snip(r) if r > 0.0 => s.push(PathSeg::LineTo(r, 0.0)),
        _ => {}
    }
    s.push(PathSeg::Close);
    GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }
}

fn star(w: f32, h: f32, n: usize, inner: f32) -> Geom {
    let (cx, cy) = (w / 2.0, h / 2.0);
    let mut pts = Vec::with_capacity(n * 2);
    for i in 0..n * 2 {
        let a = -FRAC_PI_2 + i as f32 * PI / n as f32;
        let r = if i % 2 == 0 { 1.0 } else { inner };
        pts.push((cx + cx * r * a.cos(), cy + cy * r * a.sin()));
    }
    Geom::poly(&pts).inset(w * 0.25, h * 0.25, w * 0.25, h * 0.25)
}

fn regular(w: f32, h: f32, n: usize) -> Geom {
    let (cx, cy) = (w / 2.0, h / 2.0);
    let pts: Vec<(f32, f32)> = (0..n)
        .map(|i| {
            let a = -FRAC_PI_2 + i as f32 * TAU / n as f32;
            (cx + cx * a.cos(), cy + cy * a.sin())
        })
        .collect();
    Geom::poly(&pts).inset(w * 0.15, h * 0.15, w * 0.15, h * 0.15)
}

/// Adjust values (`a:avLst/a:gd`) of a preset shape, as fractions (value / 100000).
#[derive(Default)]
pub(crate) struct Adj(FxHashMap<String, f32>);

impl Adj {
    pub fn read(prst: N) -> Adj {
        let mut m = FxHashMap::default();
        if let Some(lst) = child(prst, "avLst") {
            for gd in children(lst, "gd") {
                if let (Some(name), Some(f)) = (attr(gd, "name"), attr(gd, "fmla")) {
                    if let Some(v) = f.strip_prefix("val ").and_then(|v| v.trim().parse::<f32>().ok()) {
                        m.insert(name.to_string(), v / 100000.0);
                    }
                }
            }
        }
        Adj(m)
    }

    pub fn get(&self, name: &str, default: f32) -> f32 {
        self.0.get(name).copied().unwrap_or(default)
    }

    /// Raw angle adjust value in degrees (stored as 60000ths of a degree).
    fn angle(&self, name: &str, default_deg: f32) -> f32 {
        self.0.get(name).map(|v| v * 100000.0 / 60000.0).unwrap_or(default_deg)
    }
}

/// Body + pointer for the wedge callouts. `tip` is the pointer target in local coordinates.
fn callout(w: f32, h: f32, tip: (f32, f32), body: GeomPath, elliptical: bool) -> Vec<GeomPath> {
    let (cx, cy) = (w / 2.0, h / 2.0);
    let (dx, dy) = (tip.0 - cx, tip.1 - cy);
    let inside = tip.0 >= 0.0 && tip.0 <= w && tip.1 >= 0.0 && tip.1 <= h;
    if inside {
        return vec![body];
    }
    // Base of the pointer: two points on the body edge facing the tip.
    let (b1, b2, inward): ((f32, f32), (f32, f32), (f32, f32));
    if elliptical {
        let a = (dy * w).atan2(dx * h);
        let d = 0.2;
        b1 = (cx + cx * (a - d).cos(), cy + cy * (a - d).sin());
        b2 = (cx + cx * (a + d).cos(), cy + cy * (a + d).sin());
        inward = (-(a.cos()), -(a.sin()));
    } else if dy.abs() * w >= dx.abs() * h {
        let (x1, x2) = if dx < 0.0 { (w / 6.0, w * 5.0 / 12.0) } else { (w * 7.0 / 12.0, w * 5.0 / 6.0) };
        let y = if dy < 0.0 { 0.0 } else { h };
        b1 = (x1, y);
        b2 = (x2, y);
        inward = (0.0, if dy < 0.0 { 1.0 } else { -1.0 });
    } else {
        let (y1, y2) = if dy < 0.0 { (h / 6.0, h * 5.0 / 12.0) } else { (h * 7.0 / 12.0, h * 5.0 / 6.0) };
        let x = if dx < 0.0 { 0.0 } else { w };
        b1 = (x, y1);
        b2 = (x, y2);
        inward = (if dx < 0.0 { 1.0 } else { -1.0 }, 0.0);
    }
    let pointer = GeomPath { fill: true, ..polygon(&[b1, tip, b2], false) };
    // A fill-only patch hides the body outline between the base points, so body and pointer read as one shape.
    vec![body, pointer, GeomPath { stroke: false, ..shrink_cover(b1, b2, inward) }]
}

fn shrink_cover(b1: (f32, f32), b2: (f32, f32), inward: (f32, f32)) -> GeomPath {
    // Slightly shorter than the base so the pointer's own outline stays intact.
    let t = 0.08;
    let p1 = (b1.0 + (b2.0 - b1.0) * t, b1.1 + (b2.1 - b1.1) * t);
    let p2 = (b2.0 + (b1.0 - b2.0) * t, b2.1 + (b1.1 - b2.1) * t);
    let e = 1.5;
    polygon(&[(p1.0 + inward.0 * e, p1.1 + inward.1 * e), (p1.0 - inward.0 * e, p1.1 - inward.1 * e), (p2.0 - inward.0 * e, p2.1 - inward.1 * e), (p2.0 + inward.0 * e, p2.1 + inward.1 * e)], true)
}

/// Outline of a preset shape. Unknown presets fall back to a rectangle.
pub(crate) fn preset(name: &str, w: f32, h: f32, adj: &Adj) -> Geom {
    let ss = w.min(h);
    let line = |segs: Vec<PathSeg>| Geom { outline: Outline::Paths(vec![open_path(segs)]), text_inset: [0.0; 4], is_line: true };
    match name {
        "rect" | "flowChartProcess" | "actionButtonBlank" => Geom::rect(),
        "roundRect" | "flowChartAlternateProcess" => {
            let r = ss * adj.get("adj", 0.16667).clamp(0.0, 0.5);
            let i = r * 0.29289;
            Geom { outline: Outline::Rect(r), text_inset: [i, i, i, i], is_line: false }
        }
        "flowChartTerminator" => {
            let rx = w * 0.1609;
            let ry = h / 2.0;
            let mut s = vec![PathSeg::MoveTo(rx, 0.0), PathSeg::LineTo(w - rx, 0.0)];
            arc_to(&mut s, w - rx, ry, rx, ry, -FRAC_PI_2, PI);
            s.push(PathSeg::LineTo(rx, h));
            arc_to(&mut s, rx, ry, rx, ry, FRAC_PI_2, PI);
            s.push(PathSeg::Close);
            Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }]).inset(rx * 0.3, h * 0.146, rx * 0.3, h * 0.146)
        }
        "round1Rect" => {
            let r = ss * adj.get("adj", 0.16667).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Square, Corner::Round(r), Corner::Square, Corner::Square])])
        }
        "round2SameRect" => {
            let r1 = ss * adj.get("adj1", 0.16667).clamp(0.0, 0.5);
            let r2 = ss * adj.get("adj2", 0.0).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Round(r1), Corner::Round(r1), Corner::Round(r2), Corner::Round(r2)])])
        }
        "round2DiagRect" => {
            let r1 = ss * adj.get("adj1", 0.16667).clamp(0.0, 0.5);
            let r2 = ss * adj.get("adj2", 0.0).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Round(r1), Corner::Round(r2), Corner::Round(r1), Corner::Round(r2)])])
        }
        "snip1Rect" => {
            let r = ss * adj.get("adj", 0.16667).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Square, Corner::Snip(r), Corner::Square, Corner::Square])])
        }
        "snip2SameRect" => {
            let r1 = ss * adj.get("adj1", 0.16667).clamp(0.0, 0.5);
            let r2 = ss * adj.get("adj2", 0.0).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Snip(r1), Corner::Snip(r1), Corner::Snip(r2), Corner::Snip(r2)])])
        }
        "snip2DiagRect" => {
            let r1 = ss * adj.get("adj1", 0.0).clamp(0.0, 0.5);
            let r2 = ss * adj.get("adj2", 0.16667).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Snip(r1), Corner::Snip(r2), Corner::Snip(r1), Corner::Snip(r2)])])
        }
        "snipRoundRect" => {
            let r1 = ss * adj.get("adj1", 0.16667).clamp(0.0, 0.5);
            let r2 = ss * adj.get("adj2", 0.16667).clamp(0.0, 0.5);
            Geom::paths(vec![corner_rect(w, h, [Corner::Round(r1), Corner::Snip(r2), Corner::Square, Corner::Square])])
        }
        "ellipse" | "flowChartConnector" | "flowChartOr" | "flowChartSummingJunction" | "cloud" | "noSmoking" | "sun" | "teardrop" => {
            Geom { outline: Outline::Ellipse, text_inset: [w * 0.14645, h * 0.14645, w * 0.14645, h * 0.14645], is_line: false }
        }
        "triangle" | "flowChartExtract" => {
            let a = if name == "triangle" { adj.get("adj", 0.5).clamp(0.0, 1.0) } else { 0.5 };
            Geom::poly(&[(w * a, 0.0), (w, h), (0.0, h)]).inset(w * a * 0.5, h * 0.5, w * (1.0 - a) * 0.5, 0.0)
        }
        "flowChartMerge" => Geom::poly(&[(0.0, 0.0), (w, 0.0), (w / 2.0, h)]).inset(w * 0.25, 0.0, w * 0.25, h * 0.5),
        "rtTriangle" => Geom::poly(&[(0.0, 0.0), (w, h), (0.0, h)]).inset(w / 12.0, h * 7.0 / 12.0, w * 5.0 / 12.0, h / 12.0),
        "diamond" | "flowChartDecision" => Geom::poly(&[(w / 2.0, 0.0), (w, h / 2.0), (w / 2.0, h), (0.0, h / 2.0)]).inset(w / 4.0, h / 4.0, w / 4.0, h / 4.0),
        "parallelogram" | "flowChartInputOutput" => {
            let x = if name == "parallelogram" { (ss * adj.get("adj", 0.25)).min(w) } else { w / 5.0 };
            Geom::poly(&[(x, 0.0), (w, 0.0), (w - x, h), (0.0, h)]).inset(x * 0.6, 0.0, x * 0.6, 0.0)
        }
        "trapezoid" => {
            let x = (ss * adj.get("adj", 0.25)).min(w / 2.0);
            Geom::poly(&[(x, 0.0), (w - x, 0.0), (w, h), (0.0, h)]).inset(x * 0.7, 0.0, x * 0.7, 0.0)
        }
        "flowChartManualOperation" => Geom::poly(&[(0.0, 0.0), (w, 0.0), (w * 0.8, h), (w * 0.2, h)]).inset(w * 0.2, 0.0, w * 0.2, 0.0),
        "flowChartManualInput" => Geom::poly(&[(0.0, h / 5.0), (w, 0.0), (w, h), (0.0, h)]).inset(0.0, h / 5.0, 0.0, 0.0),
        "pentagon" => Geom::poly(&[(w / 2.0, 0.0), (w, h * 0.382), (w * 0.809, h), (w * 0.191, h), (0.0, h * 0.382)]).inset(w * 0.2, h * 0.25, w * 0.2, h * 0.05),
        "flowChartOffpageConnector" => Geom::poly(&[(0.0, 0.0), (w, 0.0), (w, h * 0.8), (w / 2.0, h), (0.0, h * 0.8)]).inset(0.0, 0.0, 0.0, h * 0.2),
        "hexagon" | "flowChartPreparation" => {
            let x = if name == "hexagon" { (ss * adj.get("adj", 0.25)).min(w / 2.0) } else { w / 5.0 };
            Geom::poly(&[(0.0, h / 2.0), (x, 0.0), (w - x, 0.0), (w, h / 2.0), (w - x, h), (x, h)]).inset(x * 0.6, h * 0.1, x * 0.6, h * 0.1)
        }
        "heptagon" => regular(w, h, 7),
        "octagon" => {
            let x = (ss * adj.get("adj", 0.29289)).min(ss / 2.0);
            Geom::poly(&[(x, 0.0), (w - x, 0.0), (w, x), (w, h - x), (w - x, h), (x, h), (0.0, h - x), (0.0, x)]).inset(x * 0.5, x * 0.5, x * 0.5, x * 0.5)
        }
        "decagon" => regular(w, h, 10),
        "dodecagon" => regular(w, h, 12),
        "chevron" => {
            let x = (ss * adj.get("adj", 0.5)).min(w);
            Geom::poly(&[(0.0, 0.0), (w - x, 0.0), (w, h / 2.0), (w - x, h), (0.0, h), (x, h / 2.0)]).inset(x, 0.0, x, 0.0)
        }
        "homePlate" => {
            let x = (ss * adj.get("adj", 0.5)).min(w);
            Geom::poly(&[(0.0, 0.0), (w - x, 0.0), (w, h / 2.0), (w - x, h), (0.0, h)]).inset(0.0, 0.0, x * 0.5, 0.0)
        }
        "rightArrow" | "leftArrow" | "notchedRightArrow" | "stripedRightArrow" => {
            let y1 = h * (1.0 - adj.get("adj1", 0.5).clamp(0.0, 1.0)) / 2.0;
            let hl = (ss * adj.get("adj2", 0.5)).min(w);
            let mut pts = vec![(0.0, y1), (w - hl, y1), (w - hl, 0.0), (w, h / 2.0), (w - hl, h), (w - hl, h - y1), (0.0, h - y1)];
            if name == "notchedRightArrow" {
                pts.push((hl * (h - 2.0 * y1) / h.max(1.0), h / 2.0));
            }
            if name == "leftArrow" {
                for p in pts.iter_mut() {
                    p.0 = w - p.0;
                }
            }
            Geom::poly(&pts).inset(0.0, y1, 0.0, y1)
        }
        "upArrow" | "downArrow" => {
            let x1 = w * (1.0 - adj.get("adj1", 0.5).clamp(0.0, 1.0)) / 2.0;
            let hl = (ss * adj.get("adj2", 0.5)).min(h);
            let mut pts = vec![(x1, h), (x1, hl), (0.0, hl), (w / 2.0, 0.0), (w, hl), (w - x1, hl), (w - x1, h)];
            if name == "downArrow" {
                for p in pts.iter_mut() {
                    p.1 = h - p.1;
                }
            }
            Geom::poly(&pts).inset(x1, 0.0, x1, 0.0)
        }
        "leftRightArrow" => {
            let y1 = h * (1.0 - adj.get("adj1", 0.5).clamp(0.0, 1.0)) / 2.0;
            let x1 = (ss * adj.get("adj2", 0.5)).min(w / 2.0);
            Geom::poly(&[(0.0, h / 2.0), (x1, 0.0), (x1, y1), (w - x1, y1), (w - x1, 0.0), (w, h / 2.0), (w - x1, h), (w - x1, h - y1), (x1, h - y1), (x1, h)]).inset(x1 * 0.5, y1, x1 * 0.5, y1)
        }
        "upDownArrow" => {
            let x1 = w * (1.0 - adj.get("adj1", 0.5).clamp(0.0, 1.0)) / 2.0;
            let y1 = (ss * adj.get("adj2", 0.5)).min(h / 2.0);
            Geom::poly(&[(w / 2.0, 0.0), (w, y1), (w - x1, y1), (w - x1, h - y1), (w, h - y1), (w / 2.0, h), (0.0, h - y1), (x1, h - y1), (x1, y1), (0.0, y1)]).inset(x1, y1 * 0.5, x1, y1 * 0.5)
        }
        "bentArrow" => {
            // Shaft comes up from the bottom-left and turns right into an arrow head.
            let th = ss * adj.get("adj1", 0.25);
            let hw = ss * adj.get("adj2", 0.25);
            let hl = ss * adj.get("adj3", 0.25);
            let top = hw - th / 2.0;
            Geom::poly(&[(0.0, h), (0.0, top), (w - hl, top), (w - hl, 0.0), (w, hw), (w - hl, 2.0 * hw), (w - hl, top + th), (th, top + th), (th, h)])
        }
        "plus" | "mathPlus" | "flowChartCollate" => {
            let x = (ss * adj.get("adj", if name == "plus" { 0.25 } else { 0.38 })).min(ss / 2.0);
            Geom::poly(&[(x, 0.0), (w - x, 0.0), (w - x, x), (w, x), (w, h - x), (w - x, h - x), (w - x, h), (x, h), (x, h - x), (0.0, h - x), (0.0, x), (x, x)]).inset(x, x, x, x)
        }
        "star4" => star(w, h, 4, adj.get("adj", 0.125) * 2.0),
        "star5" => star(w, h, 5, adj.get("adj", 0.19098) * 2.0),
        "star6" => star(w, h, 6, adj.get("adj", 0.28868) * 2.0),
        "star7" => star(w, h, 7, adj.get("adj", 0.34601) * 2.0),
        "star8" => star(w, h, 8, adj.get("adj", 0.375) * 2.0),
        "star10" => star(w, h, 10, adj.get("adj", 0.42533) * 2.0),
        "star12" => star(w, h, 12, adj.get("adj", 0.375) * 2.0),
        "star16" => star(w, h, 16, adj.get("adj", 0.375) * 2.0),
        "star24" => star(w, h, 24, adj.get("adj", 0.375) * 2.0),
        "star32" => star(w, h, 32, adj.get("adj", 0.375) * 2.0),
        "irregularSeal1" | "irregularSeal2" => star(w, h, 12, 0.6),
        "heart" => {
            let s = vec![
                PathSeg::MoveTo(w / 2.0, h / 4.0),
                PathSeg::CurveTo(w * 0.6, -h * 0.1, w * 1.15, h * 0.1, w / 2.0, h),
                PathSeg::CurveTo(-w * 0.15, h * 0.1, w * 0.4, -h * 0.1, w / 2.0, h / 4.0),
                PathSeg::Close,
            ];
            Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }]).inset(w * 0.2, h * 0.2, w * 0.2, h * 0.35)
        }
        "donut" => {
            let d = (ss * adj.get("adj", 0.25)).min(ss / 2.0);
            let mut segs = ellipse_path(w / 2.0, h / 2.0, w / 2.0, h / 2.0, true);
            segs.extend(ellipse_path(w / 2.0, h / 2.0, (w / 2.0 - d).max(0.0), (h / 2.0 - d).max(0.0), false));
            Geom::paths(vec![GeomPath { segs, fill: true, stroke: true, shade: 0.0 }])
        }
        "frame" => {
            let d = (ss * adj.get("adj1", 0.125)).min(ss / 2.0);
            let mut p = polygon(&[(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)], true);
            p.segs.extend(polygon(&[(d, d), (d, h - d), (w - d, h - d), (w - d, d)], true).segs);
            Geom::paths(vec![p]).inset(d, d, d, d)
        }
        "corner" => {
            let y1 = (ss * adj.get("adj1", 0.5)).min(h);
            let x1 = (ss * adj.get("adj2", 0.5)).min(w);
            Geom::poly(&[(0.0, 0.0), (x1, 0.0), (x1, h - y1), (w, h - y1), (w, h), (0.0, h)])
        }
        "can" | "flowChartMagneticDisk" => {
            let ry = (ss * adj.get("adj", 0.25) / 2.0).min(h / 2.0);
            let (rx, cx) = (w / 2.0, w / 2.0);
            let mut body = vec![PathSeg::MoveTo(0.0, ry)];
            arc_to(&mut body, cx, ry, rx, ry, PI, PI);
            body.push(PathSeg::LineTo(w, h - ry));
            arc_to(&mut body, cx, h - ry, rx, ry, 0.0, PI);
            body.push(PathSeg::Close);
            let mut rim = vec![PathSeg::MoveTo(w, ry)];
            arc_to(&mut rim, cx, ry, rx, ry, 0.0, PI);
            Geom::paths(vec![GeomPath { segs: body, fill: true, stroke: true, shade: 0.0 }, open_path(rim)]).inset(0.0, ry * 2.0, 0.0, ry)
        }
        "cube" => {
            let d = (ss * adj.get("adj", 0.25)).min(ss);
            let front = polygon(&[(0.0, d), (w - d, d), (w - d, h), (0.0, h)], true);
            let mut top = polygon(&[(0.0, d), (d, 0.0), (w, 0.0), (w - d, d)], true);
            top.shade = 0.2;
            let mut side = polygon(&[(w - d, d), (w, 0.0), (w, h - d), (w - d, h)], true);
            side.shade = -0.2;
            Geom::paths(vec![front, top, side]).inset(0.0, d, d, 0.0)
        }
        "flowChartDocument" => {
            let s = vec![
                PathSeg::MoveTo(0.0, 0.0),
                PathSeg::LineTo(w, 0.0),
                PathSeg::LineTo(w, h * 0.82),
                PathSeg::CurveTo(w * 0.75, h * 0.66, w * 0.6, h * 0.78, w * 0.5, h * 0.88),
                PathSeg::CurveTo(w * 0.35, h * 1.02, w * 0.15, h * 1.02, 0.0, h * 0.9),
                PathSeg::Close,
            ];
            Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }]).inset(0.0, 0.0, 0.0, h * 0.2)
        }
        "flowChartPredefinedProcess" => {
            let body = polygon(&[(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)], true);
            let l1 = open_path(vec![PathSeg::MoveTo(w / 8.0, 0.0), PathSeg::LineTo(w / 8.0, h)]);
            let l2 = open_path(vec![PathSeg::MoveTo(w * 7.0 / 8.0, 0.0), PathSeg::LineTo(w * 7.0 / 8.0, h)]);
            Geom::paths(vec![body, l1, l2]).inset(w / 8.0, 0.0, w / 8.0, 0.0)
        }
        "flowChartInternalStorage" => {
            let body = polygon(&[(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)], true);
            let l1 = open_path(vec![PathSeg::MoveTo(w / 8.0, 0.0), PathSeg::LineTo(w / 8.0, h)]);
            let l2 = open_path(vec![PathSeg::MoveTo(0.0, h / 8.0), PathSeg::LineTo(w, h / 8.0)]);
            Geom::paths(vec![body, l1, l2]).inset(w / 8.0, h / 8.0, 0.0, 0.0)
        }
        "flowChartDelay" => {
            let mut s = vec![PathSeg::MoveTo(0.0, 0.0), PathSeg::LineTo(w / 2.0, 0.0)];
            arc_to(&mut s, w / 2.0, h / 2.0, w / 2.0, h / 2.0, -FRAC_PI_2, PI);
            s.push(PathSeg::LineTo(0.0, h));
            s.push(PathSeg::Close);
            Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }]).inset(0.0, 0.0, w * 0.15, 0.0)
        }
        "wedgeRectCallout" => {
            let tip = (w / 2.0 + w * adj.get("adj1", -0.20833), h / 2.0 + h * adj.get("adj2", 0.625));
            Geom::paths(callout(w, h, tip, polygon(&[(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)], true), false))
        }
        "wedgeRoundRectCallout" => {
            let tip = (w / 2.0 + w * adj.get("adj1", -0.20833), h / 2.0 + h * adj.get("adj2", 0.625));
            let r = ss * adj.get("adj3", 0.16667).clamp(0.0, 0.5);
            let i = r * 0.29289;
            Geom::paths(callout(w, h, tip, corner_rect(w, h, [Corner::Round(r); 4]), false)).inset(i, i, i, i)
        }
        "wedgeEllipseCallout" | "cloudCallout" => {
            let tip = (w / 2.0 + w * adj.get("adj1", -0.20833), h / 2.0 + h * adj.get("adj2", 0.625));
            let body = GeomPath { segs: ellipse_path(w / 2.0, h / 2.0, w / 2.0, h / 2.0, true), fill: true, stroke: true, shade: 0.0 };
            Geom::paths(callout(w, h, tip, body, true)).inset(w * 0.14645, h * 0.14645, w * 0.14645, h * 0.14645)
        }
        "bracketPair" => {
            let r = (ss * adj.get("adj", 0.16667)).min(ss / 2.0);
            let mut l = vec![PathSeg::MoveTo(r, h)];
            arc_to(&mut l, r, h - r, r, r, FRAC_PI_2, FRAC_PI_2);
            l.push(PathSeg::LineTo(0.0, r));
            arc_to(&mut l, r, r, r, r, PI, FRAC_PI_2);
            let mut rr = vec![PathSeg::MoveTo(w - r, 0.0)];
            arc_to(&mut rr, w - r, r, r, r, -FRAC_PI_2, FRAC_PI_2);
            rr.push(PathSeg::LineTo(w, h - r));
            arc_to(&mut rr, w - r, h - r, r, r, 0.0, FRAC_PI_2);
            let body = GeomPath { stroke: false, ..corner_rect(w, h, [Corner::Round(r); 4]) };
            Geom::paths(vec![body, open_path(l), open_path(rr)]).inset(r * 0.3, r * 0.3, r * 0.3, r * 0.3)
        }
        "bracePair" => {
            let r = (ss * adj.get("adj", 0.08333)).min(ss / 4.0);
            let left = brace(2.0 * r, r, 0.0, h, r, h / 2.0);
            let right = brace(w - 2.0 * r, w - r, w, h, r, h / 2.0);
            let body = GeomPath { stroke: false, ..polygon(&[(r, 0.0), (w - r, 0.0), (w - r, h), (r, h)], true) };
            Geom::paths(vec![body, open_path(left), open_path(right)]).inset(2.0 * r, 0.0, 2.0 * r, 0.0)
        }
        "leftBrace" | "rightBrace" => {
            let r = (ss * adj.get("adj1", 0.08333)).min(h / 4.0);
            let mid = h * adj.get("adj2", 0.5).clamp(0.0, 1.0);
            let s = if name == "leftBrace" { brace(w, w / 2.0, 0.0, h, r, mid.clamp(r, h - r)) } else { brace(0.0, w / 2.0, w, h, r, mid.clamp(r, h - r)) };
            let mut closed = s.clone();
            closed.push(PathSeg::Close);
            Geom::paths(vec![GeomPath { segs: closed, fill: true, stroke: false, shade: 0.0 }, open_path(s)])
        }
        "leftBracket" | "rightBracket" => {
            let r = (ss * adj.get("adj", 0.08333)).min(h / 2.0);
            let (x0, x1) = if name == "leftBracket" { (w, 0.0) } else { (0.0, w) };
            let k = 0.5523;
            let s = vec![
                PathSeg::MoveTo(x0, h),
                PathSeg::CurveTo(x0 + (x1 - x0) * k, h, x1, h - r + r * k, x1, h - r),
                PathSeg::LineTo(x1, r),
                PathSeg::CurveTo(x1, r - r * k, x0 + (x1 - x0) * k, 0.0, x0, 0.0),
            ];
            let mut closed = s.clone();
            closed.push(PathSeg::Close);
            Geom::paths(vec![GeomPath { segs: closed, fill: true, stroke: false, shade: 0.0 }, open_path(s)])
        }
        "blockArc" => {
            let st = visual_to_param(adj.angle("adj1", 180.0).to_radians(), w / 2.0, h / 2.0);
            let en = visual_to_param(adj.angle("adj2", 0.0).to_radians(), w / 2.0, h / 2.0);
            let mut sweep = en - st;
            if sweep <= 0.0 {
                sweep += TAU;
            }
            let d = (ss * adj.get("adj3", 0.25)).min(ss / 2.0);
            let (cx, cy) = (w / 2.0, h / 2.0);
            let (irx, iry) = ((cx - d).max(0.0), (cy - d).max(0.0));
            let mut s = vec![PathSeg::MoveTo(cx + cx * st.cos(), cy + cy * st.sin())];
            arc_to(&mut s, cx, cy, cx, cy, st, sweep);
            s.push(PathSeg::LineTo(cx + irx * (st + sweep).cos(), cy + iry * (st + sweep).sin()));
            arc_to(&mut s, cx, cy, irx, iry, st + sweep, -sweep);
            s.push(PathSeg::Close);
            Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }])
        }
        "lightningBolt" => {
            const P: [(f32, f32); 11] =
                [(8472.0, 0.0), (12860.0, 6080.0), (11050.0, 6797.0), (16577.0, 12007.0), (14767.0, 12877.0), (21600.0, 21600.0), (10012.0, 14915.0), (12222.0, 13987.0), (5022.0, 9705.0), (7602.0, 8382.0), (0.0, 3890.0)];
            let pts: Vec<(f32, f32)> = P.iter().map(|p| (p.0 * w / 21600.0, p.1 * h / 21600.0)).collect();
            Geom::poly(&pts).inset(w * 0.4, h * 0.3, w * 0.3, h * 0.35)
        }
        "smileyFace" => {
            let face = GeomPath { segs: ellipse_path(w / 2.0, h / 2.0, w / 2.0, h / 2.0, true), fill: true, stroke: true, shade: 0.0 };
            let eye = |x: f32| GeomPath { segs: ellipse_path(w * x, h * 0.36, w * 0.052, h * 0.052, true), fill: true, stroke: true, shade: -0.2 };
            let smile = open_path(vec![PathSeg::MoveTo(w * 0.23, h * 0.67), PathSeg::CurveTo(w * 0.38, h * 0.86, w * 0.62, h * 0.86, w * 0.77, h * 0.67)]);
            Geom::paths(vec![face, eye(0.35), eye(0.65), smile]).inset(w * 0.14645, h * 0.14645, w * 0.14645, h * 0.14645)
        }
        "arc" | "pie" | "chord" => {
            let (d1, d2) = match name {
                "arc" => (270.0, 0.0),
                "pie" => (0.0, 270.0),
                _ => (45.0, 270.0),
            };
            let st = visual_to_param(adj.angle("adj1", d1).to_radians(), w / 2.0, h / 2.0);
            let en = visual_to_param(adj.angle("adj2", d2).to_radians(), w / 2.0, h / 2.0);
            let mut sweep = en - st;
            if sweep <= 0.0 {
                sweep += TAU;
            }
            let (cx, cy) = (w / 2.0, h / 2.0);
            let mut s = vec![PathSeg::MoveTo(cx + cx * st.cos(), cy + cy * st.sin())];
            arc_to(&mut s, cx, cy, cx, cy, st, sweep);
            match name {
                "arc" => Geom::paths(vec![open_path(s)]),
                "pie" => {
                    s.push(PathSeg::LineTo(cx, cy));
                    s.push(PathSeg::Close);
                    Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }])
                }
                _ => {
                    s.push(PathSeg::Close);
                    Geom::paths(vec![GeomPath { segs: s, fill: true, stroke: true, shade: 0.0 }])
                }
            }
        }
        "line" | "straightConnector1" => line(vec![PathSeg::MoveTo(0.0, 0.0), PathSeg::LineTo(w, h)]),
        "lineInv" => line(vec![PathSeg::MoveTo(0.0, h), PathSeg::LineTo(w, 0.0)]),
        "bentConnector2" => line(vec![PathSeg::MoveTo(0.0, 0.0), PathSeg::LineTo(w, 0.0), PathSeg::LineTo(w, h)]),
        "bentConnector3" | "bentConnector4" | "bentConnector5" => {
            let x = w * adj.get("adj1", 0.5);
            line(vec![PathSeg::MoveTo(0.0, 0.0), PathSeg::LineTo(x, 0.0), PathSeg::LineTo(x, h), PathSeg::LineTo(w, h)])
        }
        "curvedConnector2" => line(vec![PathSeg::MoveTo(0.0, 0.0), PathSeg::CurveTo(w * 0.55, 0.0, w, h * 0.45, w, h)]),
        "curvedConnector3" | "curvedConnector4" | "curvedConnector5" => {
            let x = w * adj.get("adj1", 0.5);
            line(vec![PathSeg::MoveTo(0.0, 0.0), PathSeg::CurveTo(x, 0.0, x, h, w, h)])
        }
        _ => Geom::rect(),
    }
}

/// One curly brace: from `(x_end, h)` along the spine at `x_spine` with its tip at `(x_tip, y_mid)` up to `(x_end, 0)`.
fn brace(x_end: f32, x_spine: f32, x_tip: f32, h: f32, ry: f32, y_mid: f32) -> Vec<PathSeg> {
    let k = 0.5523;
    // Quarter ellipse from p to q whose tangents meet in corner c.
    let q = |p: (f32, f32), c: (f32, f32), q: (f32, f32)| PathSeg::CurveTo(p.0 + (c.0 - p.0) * k, p.1 + (c.1 - p.1) * k, q.0 + (c.0 - q.0) * k, q.1 + (c.1 - q.1) * k, q.0, q.1);
    vec![
        PathSeg::MoveTo(x_end, h),
        q((x_end, h), (x_spine, h), (x_spine, h - ry)),
        PathSeg::LineTo(x_spine, y_mid + ry),
        q((x_spine, y_mid + ry), (x_spine, y_mid), (x_tip, y_mid)),
        q((x_tip, y_mid), (x_spine, y_mid), (x_spine, y_mid - ry)),
        PathSeg::LineTo(x_spine, ry),
        q((x_spine, ry), (x_spine, 0.0), (x_end, 0.0)),
    ]
}

/// OOXML arc angles are measured visually on the ellipse; convert to the parametric angle.
fn visual_to_param(a: f32, rx: f32, ry: f32) -> f32 {
    if rx <= 0.0 || ry <= 0.0 {
        return a;
    }
    let p = (rx * a.sin()).atan2(ry * a.cos());
    // keep the same turn count as the input angle
    let turns = ((a - p) / TAU).round();
    p + turns * TAU
}

/// Custom geometry (`a:custGeom/a:pathLst`), scaled into a `w` x `h` box.
/// `emu_scale` = points per EMU after group scaling, used when a path has no own coordinate space.
pub(crate) fn custom(cust: N, w: f32, h: f32, emu_scale: (f32, f32)) -> Geom {
    let mut paths = Vec::new();
    let Some(lst) = child(cust, "pathLst") else { return Geom::rect() };
    for p in children(lst, "path") {
        let pw = attr_f64(p, "w").filter(|v| *v > 0.0);
        let ph = attr_f64(p, "h").filter(|v| *v > 0.0);
        let sx = pw.map(|v| w / v as f32).unwrap_or(emu_scale.0);
        let sy = ph.map(|v| h / v as f32).unwrap_or(emu_scale.1);
        let pt = |n: N| -> (f32, f32) { (attr_f64(n, "x").unwrap_or(0.0) as f32 * sx, attr_f64(n, "y").unwrap_or(0.0) as f32 * sy) };
        let mut segs: Vec<PathSeg> = Vec::new();
        let mut cur = (0.0f32, 0.0f32);
        let mut start = cur;
        for c in elements(p) {
            let pts: Vec<(f32, f32)> = children(c, "pt").map(pt).collect();
            match local(c) {
                "moveTo" if !pts.is_empty() => {
                    cur = pts[0];
                    start = cur;
                    segs.push(PathSeg::MoveTo(cur.0, cur.1));
                }
                "lnTo" if !pts.is_empty() => {
                    cur = pts[0];
                    segs.push(PathSeg::LineTo(cur.0, cur.1));
                }
                "cubicBezTo" if pts.len() >= 3 => {
                    segs.push(PathSeg::CurveTo(pts[0].0, pts[0].1, pts[1].0, pts[1].1, pts[2].0, pts[2].1));
                    cur = pts[2];
                }
                "quadBezTo" if pts.len() >= 2 => {
                    let (q, e) = (pts[0], pts[1]);
                    segs.push(PathSeg::CurveTo(cur.0 + (q.0 - cur.0) * 2.0 / 3.0, cur.1 + (q.1 - cur.1) * 2.0 / 3.0, e.0 + (q.0 - e.0) * 2.0 / 3.0, e.1 + (q.1 - e.1) * 2.0 / 3.0, e.0, e.1));
                    cur = e;
                }
                "arcTo" => {
                    let rx = attr_f64(c, "wR").unwrap_or(0.0) as f32 * sx;
                    let ry = attr_f64(c, "hR").unwrap_or(0.0) as f32 * sy;
                    let st = (attr_f64(c, "stAng").unwrap_or(0.0) / 60000.0) as f32;
                    let sw = (attr_f64(c, "swAng").unwrap_or(0.0) / 60000.0) as f32;
                    if rx > 0.0 && ry > 0.0 && sw != 0.0 {
                        let a0 = visual_to_param(st.to_radians(), rx, ry);
                        let a1 = visual_to_param((st + sw).to_radians(), rx, ry);
                        let (cx, cy) = (cur.0 - rx * a0.cos(), cur.1 - ry * a0.sin());
                        arc_to(&mut segs, cx, cy, rx, ry, a0, a1 - a0);
                        cur = (cx + rx * a1.cos(), cy + ry * a1.sin());
                    }
                }
                "close" => {
                    segs.push(PathSeg::Close);
                    cur = start;
                }
                _ => {}
            }
        }
        if segs.len() < 2 {
            continue;
        }
        let closed = segs.iter().any(|s| matches!(s, PathSeg::Close));
        let fill = attr(p, "fill") != Some("none");
        let stroke = attr_bool(p, "stroke").unwrap_or(true);
        let shade = match attr(p, "fill") {
            Some("darken") => -0.2,
            Some("darkenLess") => -0.1,
            Some("lighten") => 0.2,
            Some("lightenLess") => 0.1,
            _ => 0.0,
        };
        let _ = closed;
        paths.push(GeomPath { segs, fill, stroke, shade });
    }
    if paths.is_empty() {
        return Geom::rect();
    }
    let is_line = paths.len() == 1 && !paths[0].segs.iter().any(|s| matches!(s, PathSeg::Close));
    Geom { outline: Outline::Paths(paths), text_inset: [0.0; 4], is_line: false }.with_line(is_line)
}

impl Geom {
    fn with_line(mut self, open: bool) -> Geom {
        // Open freeform paths keep their fill (PowerPoint closes them implicitly for filling)
        // but can carry arrowheads like a line.
        self.is_line = open && matches!(&self.outline, Outline::Paths(p) if p.iter().all(|g| !g.fill));
        self
    }
}

fn seg_end(s: &PathSeg) -> Option<(f32, f32)> {
    match *s {
        PathSeg::MoveTo(x, y) | PathSeg::LineTo(x, y) => Some((x, y)),
        PathSeg::CurveTo(_, _, _, _, x, y) => Some((x, y)),
        PathSeg::Close => None,
    }
}

/// End points of an open path with outward unit directions: `((start, dir), (end, dir))`.
pub(crate) fn path_ends(segs: &[PathSeg]) -> Option<(((f32, f32), (f32, f32)), ((f32, f32), (f32, f32)))> {
    if segs.len() < 2 || segs.iter().any(|s| matches!(s, PathSeg::Close)) {
        return None;
    }
    let p0 = seg_end(&segs[0])?;
    let n1 = match segs[1] {
        PathSeg::CurveTo(a, b, c, d, e, f) => [(a, b), (c, d), (e, f)].into_iter().find(|p| dist(*p, p0) > 0.01)?,
        ref s => seg_end(s)?,
    };
    let last = segs.len() - 1;
    let pe = seg_end(&segs[last])?;
    let prev = match segs[last] {
        PathSeg::CurveTo(a, b, c, d, _, _) => {
            let before = seg_end(&segs[last - 1])?;
            [(c, d), (a, b), before].into_iter().find(|p| dist(*p, pe) > 0.01)?
        }
        _ => seg_end(&segs[last - 1])?,
    };
    Some(((p0, unit(p0.0 - n1.0, p0.1 - n1.1)), (pe, unit(pe.0 - prev.0, pe.1 - prev.1))))
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn unit(dx: f32, dy: f32) -> (f32, f32) {
    let l = (dx * dx + dy * dy).sqrt();
    if l < 1e-6 {
        (1.0, 0.0)
    } else {
        (dx / l, dy / l)
    }
}

/// Line-end decoration (`a:headEnd` / `a:tailEnd`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct LineEnd {
    pub kind: EndKind,
    pub width: f32,
    pub length: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EndKind {
    Triangle,
    Stealth,
    Diamond,
    Oval,
    Arrow,
}

impl LineEnd {
    pub fn read(n: Option<N>) -> Option<LineEnd> {
        let n = n?;
        let kind = match attr(n, "type")? {
            "triangle" => EndKind::Triangle,
            "stealth" => EndKind::Stealth,
            "diamond" => EndKind::Diamond,
            "oval" => EndKind::Oval,
            "arrow" => EndKind::Arrow,
            _ => return None,
        };
        let size = |a: &str| match attr(n, a) {
            Some("sm") => 2.0,
            Some("lg") => 5.0,
            _ => 3.0,
        };
        Some(LineEnd { kind, width: size("w"), length: size("len") })
    }

    /// How far the line itself should be pulled back so it does not poke through the head.
    pub fn setback(&self, lw: f32) -> f32 {
        let base = lw.max(1.0);
        match self.kind {
            EndKind::Triangle | EndKind::Stealth => self.length * base * 0.8,
            _ => 0.0,
        }
    }

    /// Outline of the decoration at `tip`, pointing along the outward direction `dir`.
    /// Returns `(path, filled)`.
    pub fn path(&self, tip: (f32, f32), dir: (f32, f32), lw: f32) -> (Vec<PathSeg>, bool) {
        let base = lw.max(1.0);
        let len = self.length * base;
        let half = self.width * base / 2.0;
        let (dx, dy) = dir;
        let (nx, ny) = (-dy, dx);
        let at = |along: f32, across: f32| (tip.0 - dx * along + nx * across, tip.1 - dy * along + ny * across);
        let poly = |pts: &[(f32, f32)], close: bool| {
            let mut v: Vec<PathSeg> = pts.iter().enumerate().map(|(i, p)| if i == 0 { PathSeg::MoveTo(p.0, p.1) } else { PathSeg::LineTo(p.0, p.1) }).collect();
            if close {
                v.push(PathSeg::Close);
            }
            v
        };
        match self.kind {
            EndKind::Triangle => (poly(&[tip, at(len, half), at(len, -half)], true), true),
            EndKind::Stealth => (poly(&[tip, at(len, half), at(len * 0.6, 0.0), at(len, -half)], true), true),
            EndKind::Diamond => (poly(&[at(-len / 2.0, 0.0), at(0.0, half), at(len / 2.0, 0.0), at(0.0, -half)], true), true),
            EndKind::Oval => (ellipse_path(tip.0, tip.1, len / 2.0, half, true), true),
            EndKind::Arrow => (poly(&[at(len, half), tip, at(len, -half)], false), false),
        }
    }
}

/// Move the first / last point of an open path inwards along the path direction.
pub(crate) fn shorten_ends(segs: &mut [PathSeg], start_by: f32, end_by: f32) {
    let Some(((_, d0), (_, d1))) = path_ends(segs) else { return };
    if start_by > 0.0 {
        if let PathSeg::MoveTo(x, y) = &mut segs[0] {
            *x -= d0.0 * start_by;
            *y -= d0.1 * start_by;
        }
    }
    if end_by > 0.0 {
        let last = segs.len() - 1;
        match &mut segs[last] {
            PathSeg::LineTo(x, y) | PathSeg::CurveTo(_, _, _, _, x, y) => {
                *x -= d1.0 * end_by;
                *y -= d1.1 * end_by;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arc_ends_where_expected() {
        let mut segs = vec![PathSeg::MoveTo(10.0, 0.0)];
        arc_to(&mut segs, 0.0, 0.0, 10.0, 5.0, 0.0, PI);
        match segs.last().unwrap() {
            PathSeg::CurveTo(_, _, _, _, x, y) => {
                assert!((x + 10.0).abs() < 1e-3 && y.abs() < 1e-3);
            }
            _ => panic!("expected a curve"),
        }
        assert_eq!(segs.len(), 3);
    }

    #[test]
    fn line_presets_are_open_and_have_ends() {
        let g = preset("straightConnector1", 100.0, 0.0, &Adj::default());
        assert!(g.is_line);
        let Outline::Paths(p) = &g.outline else { panic!() };
        let ((s, sd), (e, ed)) = path_ends(&p[0].segs).unwrap();
        assert_eq!(s, (0.0, 0.0));
        assert_eq!(e, (100.0, 0.0));
        assert!((sd.0 + 1.0).abs() < 1e-5 && (ed.0 - 1.0).abs() < 1e-5);
    }

    #[test]
    fn unknown_preset_falls_back_to_rect() {
        assert!(matches!(preset("doesNotExist", 10.0, 10.0, &Adj::default()).outline, Outline::Rect(r) if r == 0.0));
    }
}
