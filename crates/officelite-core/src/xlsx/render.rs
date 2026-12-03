//! Print layout for worksheets: geometry, scaling, pagination and drawing.

use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::drawing::{load_drawings, Anchor, Content, Drawing, Marker};
use super::sheet::{Cell, Rect, Row, SheetData, Val};
use super::styles::{Border, CellStyle, Edge, B_DASHED, B_DOTTED, B_DOUBLE, B_HAIR, B_MEDIUM, B_MEDIUM_DASHED, B_THICK, HA, VA};
use super::layout;
use super::Wb;
use crate::fonts::FontCtx;
use crate::formula::Value;
use crate::image::ImageSource;
use crate::ir::{Cmd, Color, Dash, FontSpec, HAlign, Page, Paragraph, Stroke, TextBox, TextDir, TextSpan, VAlign};
use crate::numfmt::format_general;
use crate::text::layout_paragraph;
use crate::sheet_rules::{settings_for, CellRange, PageReport, SheetReport};
use crate::{EmitFn, Options, ParseCtl, SheetLayout};
use layout::Split;

/// Horizontal cell padding in points.
const PAD_X: f32 = 1.8;
/// Width of one indent level.
const INDENT: f32 = 6.75;
const GRID_COLOR: Color = Color::rgb(0.75, 0.75, 0.75);

struct Geom {
    page_w: f32,
    page_h: f32,
    /// left, right, top, bottom, header, footer (points)
    m: [f32; 6],
    scale: f32,
    h_center: bool,
    v_center: bool,
    header_footer: bool,
    colw: Vec<f32>,
    colx: Vec<f64>,
    rowh: Vec<f32>,
    rowy: Vec<f64>,
}

#[derive(Clone, Copy)]
struct PageDef {
    r1: u32,
    r2: u32,
    c1: u32,
    c2: u32,
}

struct Plan {
    si: u32,
    data: Rc<SheetData>,
    g: Geom,
    pages: Vec<PageDef>,
    title_rows: Option<(u32, u32)>,
    title_cols: Option<(u32, u32)>,
    /// Every cell that belongs to a merged range -> index of that range.
    merge_of: FxHashMap<(u32, u32), u32>,
    /// Drawings with their rectangle in sheet coordinates (points from the top-left of A1).
    drawings: Vec<(Drawing, [f64; 4])>,
    gridlines: bool,
    /// What was done with the sheet (see [`SheetReport::pattern`]).
    pattern: &'static str,
    /// Typical text size of the sheet before zooming (automatic layouts; 0 = not measured).
    base_font: f32,
}

/// Effective settings of one sheet: the global options with the matching per-sheet rules applied.
pub(crate) struct SheetCfg {
    layout: SheetLayout,
    min_font: f32,
    range: Option<CellRange>,
    repeat_rows: Option<Option<(u32, u32)>>,
    repeat_cols: Option<Option<(u32, u32)>>,
    overlap: Option<f32>,
    skip: bool,
}

fn sheet_cfg(wb: &Wb, si: u32, opts: &Options) -> SheetCfg {
    let s = settings_for(&opts.sheet_rules, si + 1, &wb.sheets[si as usize].name);
    SheetCfg {
        layout: s.layout.unwrap_or(opts.sheet_layout),
        min_font: s.min_font.unwrap_or(opts.sheet_min_font),
        range: s.range,
        repeat_rows: s.repeat_rows,
        repeat_cols: s.repeat_cols,
        overlap: s.overlap,
        skip: s.skip.unwrap_or(false),
    }
}

fn paper_size(code: u32) -> (f32, f32) {
    match code {
        1 => (612.0, 792.0),
        3 => (792.0, 1224.0),
        5 => (612.0, 1008.0),
        7 => (522.0, 756.0),
        8 => (841.89, 1190.55),
        11 => (419.53, 595.28),
        12 => (728.5, 1031.8),
        13 => (515.9, 728.5),
        _ => (595.28, 841.89),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Number,
    Text,
    Centered,
}

/// Display text of a cell after number formatting.
fn display<'s>(wb: &'s Wb, si: u32, r: u32, cell: &'s Cell, data: &'s SheetData, st: &CellStyle) -> (Cow<'s, str>, Kind, Option<Color>) {
    let fmt = &wb.styles.fmts[st.fmt as usize];
    let text_of = |s: Cow<'s, str>| -> (Cow<'s, str>, Kind, Option<Color>) {
        if fmt.is_general() || s.is_empty() {
            (s, Kind::Text, None)
        } else {
            let f = fmt.format_text(&s);
            (Cow::Owned(f.text), Kind::Text, f.color)
        }
    };
    let num = |v: f64| -> (Cow<'s, str>, Kind, Option<Color>) {
        if fmt.is_general() {
            (Cow::Owned(format_general(v)), Kind::Number, None)
        } else {
            let f = fmt.format(v, wb.date1904);
            (Cow::Owned(f.text), if fmt.is_text() { Kind::Text } else { Kind::Number }, f.color)
        }
    };
    match &cell.val {
        Val::None => (Cow::Borrowed(""), Kind::Text, None),
        Val::Num(v) => num(*v),
        Val::Sst(i) => text_of(Cow::Borrowed(wb.sst.get(*i))),
        Val::Text(t) => text_of(Cow::Borrowed(t)),
        Val::Bool(b) => (Cow::Borrowed(if *b { "TRUE" } else { "FALSE" }), Kind::Centered, None),
        Val::Err(e) => (Cow::Borrowed(e), Kind::Centered, None),
        Val::Formula(_) => match wb.eval_cell(si, r, cell, data) {
            Value::Num(v) => num(v),
            Value::Str(s) => text_of(Cow::Owned(s)),
            Value::Bool(b) => (Cow::Borrowed(if b { "TRUE" } else { "FALSE" }), Kind::Centered, None),
            Value::Err(e) => (Cow::Borrowed(e.as_str()), Kind::Centered, None),
            Value::Empty => (Cow::Borrowed(""), Kind::Text, None),
        },
    }
}

fn val_has_newline(wb: &Wb, v: &Val) -> bool {
    match v {
        Val::Sst(i) => wb.sst.get(*i).contains('\n'),
        Val::Text(t) => t.contains('\n'),
        _ => false,
    }
}

fn marker_pos(g: &Geom, m: &Marker) -> (f64, f64) {
    let c = (m.col as usize + 1).min(g.colx.len() - 1);
    let r = (m.row as usize + 1).min(g.rowy.len() - 1);
    (g.colx[c] + m.col_off as f64, g.rowy[r] + m.row_off as f64)
}

/// Split `start..=end` into runs that fit `avail`, honouring manual breaks and repeated titles.
fn slices(start: u32, end: u32, sizes: &[f32], avail: f32, title: Option<(u32, u32)>, title_size: f32, breaks: &[u32]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut s = start;
    let mut acc = 0.0f32;
    for i in start..=end {
        let sz = sizes[i as usize];
        let lim = if title.map(|t| s > t.1).unwrap_or(false) { (avail - title_size).max(avail * 0.2) } else { avail };
        if i > s && ((sz > 0.0 && acc + sz > lim + 0.05) || breaks.binary_search(&(i - 1)).is_ok()) {
            out.push((s, i - 1));
            s = i;
            acc = 0.0;
        }
        acc += sz;
    }
    out.push((s, end));
    out
}

fn build_plan(wb: &Wb, si: u32, ctx: &mut FontCtx, opts: &Options, cfg: &SheetCfg, images: &mut FxHashMap<String, Arc<ImageSource>>) -> Option<Plan> {
    let data = wb.sheet_data(si);
    let info = &wb.sheets[si as usize];
    let styles = &wb.styles;
    let raw_drawings = match &data.drawing_rid {
        Some(rid) => load_drawings(wb, si, rid, FontSpec { size: 10.0, ..styles.default_font }, images, ctx),
        None => Vec::new(),
    };

    // ---- extents
    let (mut max_r, mut max_c) = data.used.map(|u| (u.r2, u.c2)).unwrap_or((0, 0));
    for a in &info.print_areas {
        max_r = max_r.max(a.r2);
        max_c = max_c.max(a.c2);
    }
    for d in &raw_drawings {
        match d.anchor {
            Anchor::TwoCell(_, t) => {
                max_r = max_r.max(t.row + 1);
                max_c = max_c.max(t.col + 1);
            }
            Anchor::OneCell(f, _, _) => {
                max_r = max_r.max(f.row + 1);
                max_c = max_c.max(f.col + 1);
            }
            Anchor::Absolute(..) => {
                max_r = max_r.max(1);
                max_c = max_c.max(1);
            }
        }
    }
    if max_r == 0 || max_c == 0 {
        return None;
    }
    max_r = max_r.min(crate::formula::MAX_ROW);
    max_c = max_c.min(crate::formula::MAX_COL);

    // ---- column widths
    let mdw = styles.max_digit_width_px();
    let width_pt = |chars: f32| -> f32 { (((256.0 * chars + (128.0 / mdw).floor()) / 256.0) * mdw).floor().max(0.0) * 0.75 };
    let default_w = match data.default_col_width {
        Some(w) => width_pt(w),
        None => ((data.base_col_width * mdw + 5.0) / 8.0).ceil() * 8.0 * 0.75,
    };
    let col_width = |c: u32| -> f32 {
        // later definitions win, like in Excel
        for cd in data.cols.iter().rev() {
            if c >= cd.min && c <= cd.max {
                return if cd.hidden { 0.0 } else { cd.width.map(width_pt).unwrap_or(default_w) };
            }
        }
        default_w
    };
    let mut colw: Vec<f32> = vec![default_w; max_c as usize + 1];
    colw[0] = 0.0;
    for cd in &data.cols {
        for c in cd.min..=cd.max.min(max_c) {
            colw[c as usize] = if cd.hidden { 0.0 } else { cd.width.map(width_pt).unwrap_or(default_w) };
        }
    }

    // ---- merged cells lookup
    let mut merge_of: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    let mut budget = 2_000_000u64;
    for (i, m) in data.merges.iter().enumerate() {
        let n = (m.r2 - m.r1 + 1) as u64 * (m.c2 - m.c1 + 1) as u64;
        if n > budget {
            continue;
        }
        budget -= n;
        for r in m.r1..=m.r2 {
            for c in m.c1..=m.c2 {
                merge_of.insert((r, c), i as u32);
            }
        }
    }

    // ---- row heights
    let default_h = data.default_row_height.unwrap_or(15.0);
    let lh_default = ctx.line_metrics(&styles.default_font).2.max(1.0);
    let k = default_h / lh_default;
    let mut style_lh: Vec<f32> = vec![0.0; styles.xfs.len()];
    let mut rowh: Vec<f32> = vec![default_h; max_r as usize + 1];
    rowh[0] = 0.0;
    for row in &data.rows {
        if row.r > max_r {
            break;
        }
        if row.hidden {
            rowh[row.r as usize] = 0.0;
            continue;
        }
        if row.ht > 0.0 {
            rowh[row.r as usize] = row.ht;
            continue;
        }
        let mut h = default_h;
        for cell in data.row_cells(row) {
            if !cell.has_value() {
                continue;
            }
            let st = styles.get(cell.style);
            let multi = st.wrap || val_has_newline(wb, &cell.val);
            if !multi && st.font.size <= styles.default_font.size + 0.01 {
                continue;
            }
            if st.rotation != 0 || (!merge_of.is_empty() && merge_of.contains_key(&(row.r, cell.col))) {
                continue;
            }
            let ch = if multi {
                let (text, _, _) = display(wb, si, row.r, cell, &data, st);
                if text.is_empty() {
                    continue;
                }
                let w = (colw.get(cell.col as usize).copied().unwrap_or(default_w) - 2.0 * PAD_X - st.indent as f32 * INDENT).max(4.0);
                let para = Paragraph::simple(text.into_owned(), st.font, HAlign::Left);
                // Excel grows a row by one "font line" per wrapped line; the line pitch follows the font
                // size, not the (possibly taller) fallback glyphs.
                let lines = layout_paragraph(ctx, &para, w, 1.0, true).lines.len().max(1) as f32;
                lines * default_h * (st.font.size / styles.default_font.size.max(1.0)).max(0.5) + 0.75
            } else {
                let idx = (cell.style as usize).min(style_lh.len() - 1);
                if style_lh[idx] == 0.0 {
                    style_lh[idx] = ctx.line_metrics(&st.font).2;
                }
                style_lh[idx] * k
            };
            h = h.max(ch);
        }
        rowh[row.r as usize] = h.min(409.5);
    }

    let prefix = |v: &[f32]| -> Vec<f64> {
        let mut out = Vec::with_capacity(v.len() + 1);
        let mut acc = 0.0f64;
        out.push(0.0);
        for (i, x) in v.iter().enumerate() {
            if i > 0 {
                out.push(acc);
                acc += *x as f64;
            }
        }
        out.push(acc);
        out
    };
    // colx[c] = left edge of column c (1-based); colx[max_c + 1] = right edge of the last column
    let mut g = Geom { page_w: 0.0, page_h: 0.0, m: [0.0; 6], scale: 1.0, h_center: false, v_center: false, header_footer: true, colx: prefix(&colw), rowy: prefix(&rowh), colw, rowh };

    // ---- drawings in sheet coordinates; grow the grid so they are fully covered
    let mut drawings: Vec<(Drawing, [f64; 4])> = Vec::new();
    for d in raw_drawings {
        let rect = match d.anchor {
            Anchor::TwoCell(f, t) => {
                let (x1, y1) = marker_pos(&g, &f);
                let (x2, y2) = marker_pos(&g, &t);
                [x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0)]
            }
            Anchor::OneCell(f, w, h) => {
                let (x1, y1) = marker_pos(&g, &f);
                [x1, y1, w as f64, h as f64]
            }
            Anchor::Absolute(x, y, w, h) => [x as f64, y as f64, w as f64, h as f64],
        };
        // Lines and connectors may be zero-width or zero-height; other content needs an area.
        let is_shape = matches!(d.content, Content::Shapes(..));
        if (!is_shape && (rect[2] < 1.0 || rect[3] < 1.0)) || (is_shape && rect[2] < 0.0 && rect[3] < 0.0) {
            continue;
        }
        while *g.colx.last().unwrap() < rect[0] + rect[2] - 0.5 && g.colw.len() <= crate::formula::MAX_COL as usize {
            let w = col_width(g.colw.len() as u32).max(1.0);
            g.colw.push(w);
            let last = *g.colx.last().unwrap();
            g.colx.push(last + w as f64);
        }
        while *g.rowy.last().unwrap() < rect[1] + rect[3] - 0.5 && g.rowh.len() < 200_000 {
            g.rowh.push(default_h);
            let last = *g.rowy.last().unwrap();
            g.rowy.push(last + default_h as f64);
        }
        drawings.push((d, rect));
    }
    let max_c = g.colw.len() as u32 - 1;
    let max_r = g.rowh.len() as u32 - 1;

    // ---- page geometry
    let ps = &data.page;
    let (pw, ph) = paper_size(ps.paper);
    (g.page_w, g.page_h) = if ps.landscape { (ph, pw) } else { (pw, ph) };
    for i in 0..6 {
        g.m[i] = ps.margins[i] * 72.0;
    }
    if g.page_w - g.m[0] - g.m[1] < 36.0 {
        g.m[0] = 50.4;
        g.m[1] = 50.4;
    }
    if g.page_h - g.m[2] - g.m[3] < 36.0 {
        g.m[2] = 54.0;
        g.m[3] = 54.0;
    }

    let mut layout_mode = cfg.layout;
    let auto = layout_mode != SheetLayout::Print;
    g.h_center = ps.h_center;
    g.v_center = ps.v_center;
    let areas: Vec<Rect> = if let Some(r) = cfg.range {
        // The range the caller asked for, limited to what the sheet has.
        let (r1, c1) = (r.r1.min(max_r), r.c1.min(max_c));
        vec![Rect { r1, c1, r2: r.r2.min(max_r).max(r1), c2: r.c2.min(max_c).max(c1) }]
    } else if info.print_areas.is_empty() {
        if auto {
            vec![content_rect(&data, &drawings, &g, max_r, max_c)]
        } else {
            vec![Rect { r1: 1, c1: 1, r2: max_r, c2: max_c }]
        }
    } else {
        info.print_areas.iter().map(|a| Rect { r1: a.r1.min(max_r), c1: a.c1.min(max_c), r2: a.r2.min(max_r), c2: a.c2.min(max_c) }).collect()
    };
    let area_w = |a: &Rect| (g.colx[a.c2 as usize + 1] - g.colx[a.c1 as usize]) as f32;
    let area_h = |a: &Rect| (g.rowy[a.r2 as usize + 1] - g.rowy[a.r1 as usize]) as f32;
    let total_w = areas.iter().map(area_w).fold(0.0, f32::max);
    let total_h = areas.iter().map(area_h).fold(0.0, f32::max);
    if total_w <= 0.0 || total_h <= 0.0 {
        return None;
    }
    // A sheet that is mostly shapes is laid out as a diagram.
    if layout_mode == SheetLayout::Auto && looks_like_flow(&data, &drawings, &areas[0]) {
        layout_mode = SheetLayout::Flow;
    }
    let table_mode = matches!(layout_mode, SheetLayout::Auto | SheetLayout::Rows | SheetLayout::Columns);
    // Repeated titles: the print titles, or (automatic table layouts only) the frozen panes.
    let mut title_rows = info.title_rows.filter(|t| t.0 <= max_r).map(|t| (t.0, t.1.min(max_r)));
    let mut title_cols = info.title_cols.filter(|t| t.0 <= max_c).map(|t| (t.0, t.1.min(max_c)));
    if layout_mode == SheetLayout::Flow {
        (title_rows, title_cols) = (None, None);
    }
    if table_mode {
        let a = &areas[0];
        if title_rows.is_none() && data.frozen_rows > 0 && data.frozen_rows >= a.r1 && data.frozen_rows < a.r2 {
            let t = (a.r1, data.frozen_rows);
            if (g.rowy[t.1 as usize + 1] - g.rowy[t.0 as usize]) as f32 <= total_h * 0.25 {
                title_rows = Some(t);
            }
        }
        if title_cols.is_none() && data.frozen_cols > 0 && data.frozen_cols >= a.c1 && data.frozen_cols < a.c2 {
            let t = (a.c1, data.frozen_cols);
            if (g.colx[t.1 as usize + 1] - g.colx[t.0 as usize]) as f32 <= total_w * 0.25 {
                title_cols = Some(t);
            }
        }
        // Tables without frozen panes: repeat a heading first row, and an index-like first column
        // (narrow, filled on most rows) so every page of a split table can be read on its own.
        let (heading_row, key_col) = table_titles(wb, &data, a);
        if title_rows.is_none() && heading_row && a.r2 > a.r1 && g.rowh[a.r1 as usize] <= total_h * 0.25 {
            title_rows = Some((a.r1, a.r1));
        }
        if title_cols.is_none() && key_col && drawings.is_empty() && a.c2 > a.c1 && g.colw[a.c1 as usize] <= 150.0 {
            title_cols = Some((a.c1, a.c1));
        }
        // A long table is never split by columns, a wide one never by rows.
        match layout_mode {
            SheetLayout::Rows => title_cols = None,
            SheetLayout::Columns => title_rows = None,
            _ => {}
        }
    }
    // Headings the caller named win over everything else.
    if let Some(t) = cfg.repeat_rows {
        title_rows = t.filter(|t| t.0 <= max_r).map(|t| (t.0, t.1.min(max_r)));
    }
    if let Some(t) = cfg.repeat_cols {
        title_cols = t.filter(|t| t.0 <= max_c).map(|t| (t.0, t.1.min(max_c)));
    }
    let title_h = title_rows.map(|t| (g.rowy[t.1 as usize + 1] - g.rowy[t.0 as usize]) as f32).unwrap_or(0.0);
    let title_w = title_cols.map(|t| (g.colx[t.1 as usize + 1] - g.colx[t.0 as usize]) as f32).unwrap_or(0.0);

    let mut sizing: Option<layout::Sizing> = None;
    let mut base_font = 0.0f32;
    if auto {
        let base = base_font_size(wb, &data, &drawings, &areas[0]);
        base_font = base;
        let sz = layout::choose(layout_mode, total_w, total_h, base, cfg.min_font, (title_h, title_w), opts.max_page_side);
        (g.page_w, g.page_h, g.m, g.scale, g.header_footer) = (sz.page_w, sz.page_h, sz.margins, sz.scale, sz.header_footer);
        if sz.split == Split::None {
            g.h_center = true;
            g.v_center = false;
        }
        sizing = Some(sz);
    }
    let (avail_w0, avail_h0) = (g.page_w - g.m[0] - g.m[1], g.page_h - g.m[2] - g.m[3]);
    let mut scale = 1.0f32;
    if let Some(sz) = sizing {
        scale = sz.scale;
    } else if ps.fit_to_page {
        if ps.fit_w > 0 {
            scale = scale.min(avail_w0 * ps.fit_w as f32 / total_w);
        }
        if ps.fit_h > 0 {
            scale = scale.min(avail_h0 * ps.fit_h as f32 / total_h);
        }
        scale = ((scale * 100.0 + 1e-3).floor() / 100.0).clamp(0.1, 1.0);
    } else if let Some(s) = ps.scale {
        scale = s / 100.0;
    } else if opts.sheet_fit_width && total_w > avail_w0 {
        scale = ((avail_w0 / total_w * 100.0 + 1e-3).floor() / 100.0).clamp(0.1, 1.0);
    }
    g.scale = scale;
    let avail_w = avail_w0 / scale;
    let avail_h = avail_h0 / scale;

    // Costs of ending a page after each row / column (automatic split layouts only).
    // Diagrams overlap their tiles a little so a shape cut at one edge is whole on the next page.
    let overlap = cfg.overlap.unwrap_or(if layout_mode == SheetLayout::Flow { 0.1 } else { 0.0 });
    // With overlapping pages a cut through a shape costs less (the shape is whole on the next page),
    // so pages are filled more instead of ending early at a gap.
    let soften = |mut c: (Vec<f32>, Vec<f32>)| {
        if overlap > 0.0 {
            let k = (1.0 - overlap * 6.0).max(0.25);
            c.0.iter_mut().chain(c.1.iter_mut()).for_each(|v| *v *= k);
        }
        c
    };
    let costs = match sizing {
        Some(sz) if sz.split != Split::None => Some(soften(break_costs(wb, &data, &drawings, &g, &merge_of, &areas[0], (avail_w, avail_h)))),
        _ => None,
    };
    let over_then_down = sizing.map(|s| s.over_then_down).unwrap_or(ps.over_then_down);
    let split = sizing.map(|s| s.split);

    let mut pages: Vec<PageDef> = Vec::new();
    for a in &areas {
        if area_w(a) <= 0.0 || area_h(a) <= 0.0 {
            continue;
        }
        let (cs, rs) = match (&sizing, &costs) {
            (Some(sz), _) if sz.split == Split::None => (vec![(a.c1, a.c2)], vec![(a.r1, a.r2)]),
            (Some(sz), Some((rc, cc))) => (
                if sz.split == Split::Rows { vec![(a.c1, a.c2)] } else { layout::smart_slices(a.c1, a.c2, &g.colw, avail_w, title_cols, title_w, &data.col_breaks, cc, avail_w * overlap) },
                if sz.split == Split::Cols { vec![(a.r1, a.r2)] } else { layout::smart_slices(a.r1, a.r2, &g.rowh, avail_h, title_rows, title_h, &data.row_breaks, rc, avail_h * overlap) },
            ),
            _ => (
                slices(a.c1, a.c2, &g.colw, avail_w, title_cols, title_w, &data.col_breaks),
                slices(a.r1, a.r2, &g.rowh, avail_h, title_rows, title_h, &data.row_breaks),
            ),
        };
        // Diagrams split across: each band of rows gets its own column cuts, fitted to what is
        // drawn in that band, so a flow that wanders from lane to lane does not produce pages that
        // show only empty lanes.
        if layout_mode == SheetLayout::Flow && matches!(split, Some(Split::Both) | Some(Split::Cols)) {
            let rs = if split == Some(Split::Cols) { vec![(a.r1, a.r2)] } else { rs };
            let headers = lane_headers(&drawings, (avail_w, avail_h));
            for band in &rs {
                let band_area = Rect { r1: band.0, c1: a.c1, r2: band.1, c2: a.c2 };
                let cc = soften(break_costs(wb, &data, &drawings, &g, &merge_of, &band_area, (avail_w, avail_h))).1;
                let (y1, y2) = (g.rowy[band.0 as usize], g.rowy[band.1 as usize + 1]);
                // Columns that hold something in this band (cells with a value, real shapes).
                let mut marks: Vec<(u32, u32)> = Vec::new();
                let lo = data.row_lower_bound(band.0);
                for row in &data.rows[lo..] {
                    if row.r > band.1 {
                        break;
                    }
                    if row.hidden {
                        continue;
                    }
                    for c in data.row_cells(row).iter().filter(|c| c.has_value() && c.col >= a.c1 && c.col <= a.c2) {
                        marks.push((c.col, c.col));
                    }
                }
                for (k, (d, r)) in drawings.iter().enumerate() {
                    if headers[k] || is_backdrop(d, r, (avail_w, avail_h)) {
                        continue;
                    }
                    let o = (r[1] + r[3]).min(y2) - r[1].max(y1);
                    if r[1] < y2 && r[1] + r[3] > y1 && o >= (r[3] * 0.25).min(12.0) {
                        let c1 = index_at(&g.colx, r[0], max_c).max(a.c1);
                        let c2 = index_at(&g.colx, (r[0] + r[2] - 0.01).max(r[0]), max_c).min(a.c2);
                        if c1 <= c2 {
                            marks.push((c1, c2));
                        }
                    }
                }
                if marks.is_empty() {
                    continue;
                }
                let lo_c = marks.iter().map(|m| m.0).min().unwrap_or(a.c1);
                let hi_c = marks.iter().map(|m| m.1).max().unwrap_or(a.c2);
                let band_cuts = FlowBand { colw: &g.colw, colx: &g.colx, breaks: &data.col_breaks, cost: &cc, avail: avail_w, overlap, title: title_cols, title_w };
                for cs in band_cuts.slices(lo_c, hi_c) {
                    // Pages in a gap of the drawing (nothing on them, not even in the overlap) are left out.
                    if marks.iter().any(|m| m.1 >= cs.0 && m.0 <= cs.1) && g.colx[cs.1 as usize + 1] > g.colx[cs.0 as usize] {
                        pages.push(PageDef { r1: band.0, r2: band.1, c1: cs.0, c2: cs.1 });
                    }
                }
            }
            continue;
        }
        // Find the non-empty (row slice, column slice) pairs in one pass over the cells, so huge
        // sparse sheets do not have to test every page of the grid.
        let slice_of = |sl: &[(u32, u32)], n: u32| -> usize { sl.partition_point(|s| s.1 < n) };
        let mut used: rustc_hash::FxHashSet<(usize, usize)> = rustc_hash::FxHashSet::default();
        let lo = data.row_lower_bound(a.r1);
        for row in &data.rows[lo..] {
            if row.r > a.r2 {
                break;
            }
            if row.hidden {
                continue;
            }
            let ri = slice_of(&rs, row.r);
            let cells = data.row_cells(row);
            let st = cells.partition_point(|c| c.col < a.c1);
            for cell in &cells[st..] {
                if cell.col > a.c2 {
                    break;
                }
                used.insert((ri, slice_of(&cs, cell.col)));
            }
        }
        // Automatic layouts: a drawing makes a page worth keeping only when a real part of it is
        // there (not a backdrop, not just an edge sticking in from the neighbouring page).
        let enough = |o: f64, size: f64| !auto || o >= (size * 0.25).min(12.0);
        for (d, r) in &drawings {
            if auto && is_backdrop(d, r, (avail_w, avail_h)) {
                continue;
            }
            for (ri, rsl) in rs.iter().enumerate() {
                let (y1, y2) = (g.rowy[rsl.0 as usize], g.rowy[rsl.1 as usize + 1]);
                if !(r[1] < y2 && r[1] + r[3] > y1) || !enough((r[1] + r[3]).min(y2) - r[1].max(y1), r[3]) {
                    continue;
                }
                for (ci, csl) in cs.iter().enumerate() {
                    let (x1, x2) = (g.colx[csl.0 as usize], g.colx[csl.1 as usize + 1]);
                    if r[0] < x2 && r[0] + r[2] > x1 && enough((r[0] + r[2]).min(x2) - r[0].max(x1), r[2]) {
                        used.insert((ri, ci));
                    }
                }
            }
        }
        let mut keys: Vec<(usize, usize)> = used
            .into_iter()
            .filter(|(ri, ci)| {
                let (r, c) = (rs[*ri], cs[*ci]);
                g.colx[c.1 as usize + 1] - g.colx[c.0 as usize] > 0.0 && g.rowy[r.1 as usize + 1] - g.rowy[r.0 as usize] > 0.0
            })
            .collect();
        if over_then_down {
            keys.sort_unstable();
        } else {
            keys.sort_unstable_by_key(|(r, c)| (*c, *r));
        }
        for (ri, ci) in keys {
            pages.push(PageDef { r1: rs[ri].0, r2: rs[ri].1, c1: cs[ci].0, c2: cs[ci].1 });
        }
    }
    if pages.is_empty() {
        return None;
    }
    let gridlines = opts.sheet_gridlines.unwrap_or(ps.gridlines);
    let pattern = match (layout_mode, split) {
        (SheetLayout::Print, _) => "print",
        (SheetLayout::Flow, _) => "flow",
        (SheetLayout::Content, _) => "content",
        (_, Some(Split::Rows)) => "rows",
        (_, Some(Split::Cols)) => "columns",
        (_, Some(Split::Both)) => "grid",
        _ => "one-page",
    };
    Some(Plan { si, data: data.clone(), g, pages, title_rows, title_cols, merge_of, drawings, gridlines, pattern, base_font })
}

/// Column cuts of one band of rows of a diagram (see [`FlowBand::slices`]).
struct FlowBand<'a> {
    colw: &'a [f32],
    colx: &'a [f64],
    breaks: &'a [u32],
    cost: &'a [f32],
    /// Usable page width in sheet points.
    avail: f32,
    /// Overlap between neighbouring pages, share of the page width.
    overlap: f32,
    title: Option<(u32, u32)>,
    title_w: f32,
}

impl FlowBand<'_> {
    fn width(&self, c1: u32, c2: u32) -> f32 {
        (self.colx[c2 as usize + 1] - self.colx[c1 as usize]).max(0.0) as f32
    }

    fn cut(&self, lo: u32, hi: u32, lim: f32) -> Vec<(u32, u32)> {
        layout::smart_slices(lo, hi, self.colw, lim, self.title, self.title_w, self.breaks, self.cost, self.avail * self.overlap)
    }

    /// Thin pages among `cuts`: the new part (what the page before did not show) is narrower
    /// than [`layout::THIN_FILL`] of the usable width.
    fn thin(&self, cuts: &[(u32, u32)]) -> usize {
        if cuts.len() < 2 {
            return 0;
        }
        let mut n = 0;
        for (i, c) in cuts.iter().enumerate() {
            let from = if i > 0 && cuts[i - 1].1 >= c.0 { cuts[i - 1].1 + 1 } else { c.0 };
            let w = if from > c.1 { 0.0 } else { self.width(from, c.1) };
            n += (w < self.avail * layout::THIN_FILL) as usize;
        }
        n
    }

    /// Cuts for the columns `lo..=hi`. Pages are first filled from the left (each ending at a
    /// cheap boundary). Filling leaves the remainder on the last page, which can be a sliver
    /// with one or two boxes; then the same number of pages is cut again aiming at equal widths
    /// (plus some slack so cuts can still land between shapes), and the try with the fewest thin
    /// pages wins. The overlap between pages stays as it was, so nothing is cut off.
    fn slices(&self, lo: u32, hi: u32) -> Vec<(u32, u32)> {
        let first = self.cut(lo, hi, self.avail);
        let mut best = (self.thin(&first), first);
        if best.0 == 0 {
            return best.1;
        }
        let n = best.1.len();
        let o = self.avail * self.overlap;
        let even = (self.width(lo, hi) + (n as f32 - 1.0) * o) / n as f32;
        for slack in layout::BALANCE_SLACK {
            let lim = (even * (1.0 + slack)).min(self.avail);
            let cuts = self.cut(lo, hi, lim);
            let thin = self.thin(&cuts);
            if cuts.len() <= n && thin < best.0 {
                best = (thin, cuts);
                if thin == 0 {
                    break;
                }
            }
        }
        best.1
    }
}

/// A sheet that is mostly shapes (a flow chart, an org chart, a layout sketch) rather than a table:
/// at least four shapes, and at least one shape for every four filled cells. Text boxes inside a
/// group count one by one; lines and pictures do not count.
fn looks_like_flow(data: &SheetData, drawings: &[(Drawing, [f64; 4])], a: &Rect) -> bool {
    let mut shapes = 0usize;
    for (d, _) in drawings {
        if let Content::Shapes(cmds, _, _) = &d.content {
            if !d.line {
                shapes += cmds.iter().filter(|c| matches!(c, Cmd::TextBox(_))).count().max(1);
            }
        }
    }
    if shapes < 4 {
        return false;
    }
    let mut cells = 0usize;
    let lo = data.row_lower_bound(a.r1);
    for row in &data.rows[lo..] {
        if row.r > a.r2 || cells > shapes * 4 {
            break;
        }
        cells += data.row_cells(row).iter().filter(|c| c.has_value() && c.col >= a.c1 && c.col <= a.c2).count();
    }
    cells <= shapes * 4
}

/// Whether a drawing shows text (a shape with text, or any picture / chart).
fn drawing_has_text(d: &Drawing) -> bool {
    match &d.content {
        Content::Shapes(cmds, _, _) => cmds.iter().any(|c| matches!(c, Cmd::TextBox(tb) if tb.paragraphs.iter().any(|p| p.spans.iter().any(|s| !s.text.trim().is_empty())))),
        _ => true,
    }
}

/// A plain shape without text larger than the page (a swimlane or band background), or a line:
/// on its own it does not make a page worth printing in the automatic layouts.
fn is_backdrop(d: &Drawing, r: &[f64; 4], avail: (f32, f32)) -> bool {
    matches!(d.content, Content::Shapes(..)) && (d.line || ((r[2] > avail.0 as f64 || r[3] > avail.1 as f64) && !drawing_has_text(d)))
}

/// Title boxes of swimlanes: a labelled shape as wide as a lane background and sitting at its top.
/// Such a box alone does not make a page worth printing.
fn lane_headers(drawings: &[(Drawing, [f64; 4])], avail: (f32, f32)) -> Vec<bool> {
    let lanes: Vec<&[f64; 4]> = drawings.iter().filter(|(d, r)| !d.line && is_backdrop(d, r, avail)).map(|(_, r)| r).collect();
    drawings
        .iter()
        .map(|(d, r)| {
            !d.line
                && matches!(d.content, Content::Shapes(..))
                && lanes.iter().any(|b| {
                    let tol = (b[2] * 0.05).max(6.0);
                    b[3] > r[3] * 3.0 && (r[0] - b[0]).abs() <= tol && (r[0] + r[2] - b[0] - b[2]).abs() <= tol && r[1] + r[3] >= b[1] - 2.0 && r[1] <= b[1] + b[3] * 0.1
                })
        })
        .collect()
}

/// `(first row is a heading, first column is an index column)` for a table in `a`: the heading
/// row is mostly bold or filled; the index column has a value on at least 80 % of the rows.
fn table_titles(wb: &Wb, data: &SheetData, a: &Rect) -> (bool, bool) {
    let lo = data.row_lower_bound(a.r1);
    let (mut rows, mut keyed) = (0u32, 0u32);
    let mut heading = false;
    for row in data.rows[lo..].iter().take(5000) {
        if row.r > a.r2 {
            break;
        }
        let cells = data.row_cells(row);
        let in_area = cells.iter().filter(|c| c.has_value() && c.col >= a.c1 && c.col <= a.c2);
        if row.r == a.r1 {
            let (mut n, mut strong) = (0, 0);
            for c in in_area {
                let st = wb.styles.get(c.style);
                n += 1;
                if st.font.bold || st.fill.is_some() {
                    strong += 1;
                }
            }
            heading = n >= 2 && strong * 2 >= n;
            continue;
        }
        if in_area.count() == 0 {
            continue;
        }
        rows += 1;
        if cells.iter().any(|c| c.col == a.c1 && c.has_value()) {
            keyed += 1;
        }
    }
    (heading, rows >= 3 && keyed * 5 >= rows * 4)
}

/// Index of the column (or row) whose span contains coordinate `v` in a prefix-sum table.
fn index_at(pos: &[f64], v: f64, max: u32) -> u32 {
    (pos.partition_point(|p| *p <= v) as u32).saturating_sub(1).clamp(1, max.max(1))
}

/// Bounding range of what is actually drawn: cells with a value or a visible style, plus drawings.
fn content_rect(data: &SheetData, drawings: &[(Drawing, [f64; 4])], g: &Geom, max_r: u32, max_c: u32) -> Rect {
    let mut r = data.used.map(|u| Rect { r1: u.r1.max(1), c1: u.c1.max(1), r2: u.r2.min(max_r), c2: u.c2.min(max_c) });
    for (_, d) in drawings {
        let dr = Rect {
            r1: index_at(&g.rowy, d[1], max_r),
            c1: index_at(&g.colx, d[0], max_c),
            r2: index_at(&g.rowy, (d[1] + d[3] - 0.01).max(d[1]), max_r),
            c2: index_at(&g.colx, (d[0] + d[2] - 0.01).max(d[0]), max_c),
        };
        r = Some(match r {
            None => dr,
            Some(a) => Rect { r1: a.r1.min(dr.r1), c1: a.c1.min(dr.c1), r2: a.r2.max(dr.r2), c2: a.c2.max(dr.c2) },
        });
    }
    let r = r.unwrap_or(Rect { r1: 1, c1: 1, r2: max_r, c2: max_c });
    Rect { r1: r.r1.min(r.r2), c1: r.c1.min(r.c2), r2: r.r2, c2: r.c2 }
}

/// Typical text size of a sheet (points): the median over cells with a value and text in shapes.
fn base_font_size(wb: &Wb, data: &SheetData, drawings: &[(Drawing, [f64; 4])], area: &Rect) -> f32 {
    let mut sizes: Vec<f32> = Vec::new();
    let lo = data.row_lower_bound(area.r1);
    'rows: for row in &data.rows[lo..] {
        if row.r > area.r2 {
            break;
        }
        if row.hidden {
            continue;
        }
        for cell in data.row_cells(row) {
            if cell.has_value() && cell.col >= area.c1 && cell.col <= area.c2 {
                sizes.push(wb.styles.get(cell.style).font.size);
                if sizes.len() >= 50_000 {
                    break 'rows;
                }
            }
        }
    }
    fn shape_text(cmds: &[Cmd], out: &mut Vec<f32>) {
        for c in cmds {
            if let Cmd::TextBox(tb) = c {
                for p in &tb.paragraphs {
                    for sp in &p.spans {
                        if !sp.text.trim().is_empty() {
                            out.push(sp.font.size);
                        }
                    }
                }
            }
        }
    }
    for (d, _) in drawings {
        if let Content::Shapes(cmds, _, _) = &d.content {
            shape_text(cmds, &mut sizes);
        }
    }
    if sizes.is_empty() {
        return wb.styles.default_font.size;
    }
    let mid = sizes.len() / 2;
    *sizes.select_nth_unstable_by(mid, |a, b| a.total_cmp(b)).1
}

/// Cost of ending a page after each row and after each column of `area` (index = row / column).
/// Free: blank rows / columns, the line before a heading, the edges of large shapes and long lines.
/// Costly: inside a table, splitting a heading from its rows, spilled text; very costly: through a
/// merged cell or a shape that would fit on one page.
fn break_costs(wb: &Wb, data: &SheetData, drawings: &[(Drawing, [f64; 4])], g: &Geom, merge_of: &FxHashMap<(u32, u32), u32>, area: &Rect, avail: (f32, f32)) -> (Vec<f32>, Vec<f32>) {
    let (nr, nc) = (g.rowh.len(), g.colw.len());
    let mut rc = vec![0.0f32; nr + 1];
    let mut cc = vec![0.0f32; nc + 1];
    let styles = &wb.styles;
    // Per-row facts.
    let mut filled = vec![false; nr + 1];
    let mut heading = vec![false; nr + 1];
    let mut top_border = vec![false; nr + 1];
    let mut bottom_border = vec![false; nr + 1];
    let mut col_joined = vec![false; nc + 1];
    let lo = data.row_lower_bound(area.r1);
    for row in &data.rows[lo..] {
        if row.r > area.r2 {
            break;
        }
        let r = row.r as usize;
        let cells = data.row_cells(row);
        let (mut values, mut strong) = (0u32, 0u32);
        let mut prev: Option<u32> = None;
        for (k, cell) in cells.iter().enumerate() {
            if cell.col < area.c1 || cell.col > area.c2 {
                continue;
            }
            let st = styles.get(cell.style);
            let visible = cell.has_value() || st.visible;
            if !visible {
                continue;
            }
            filled[r] = true;
            top_border[r] |= st.border.top.is_some();
            bottom_border[r] |= st.border.bottom.is_some();
            if let Some(p) = prev {
                if p + 1 == cell.col {
                    col_joined[p as usize] = true;
                }
            }
            prev = Some(cell.col);
            if cell.has_value() {
                values += 1;
                if st.font.bold || st.fill.is_some() {
                    strong += 1;
                }
                // Text spilling into empty neighbours: do not cut through it.
                let text = match &cell.val {
                    Val::Sst(i) => Some(wb.sst.get(*i)),
                    Val::Text(t) => Some(&**t),
                    _ => None,
                };
                if let (Some(t), false) = (text, st.wrap || st.shrink) {
                    let est: f32 = t.chars().take(400).map(|ch| if ch.is_ascii() { 0.55 } else { 1.0 }).sum::<f32>() * st.font.size;
                    let mut c = cell.col;
                    let mut covered = g.colw.get(c as usize).copied().unwrap_or(0.0);
                    let next_col = cells.get(k + 1).map(|n| n.col).unwrap_or(u32::MAX);
                    while covered < est && c + 1 < next_col && (c as usize + 1) < nc {
                        cc[c as usize] += 20.0;
                        c += 1;
                        covered += g.colw[c as usize];
                    }
                }
            }
        }
        heading[r] = values > 0 && strong * 2 >= values;
    }
    for r in area.r1..area.r2 {
        let (a, b) = (r as usize, r as usize + 1);
        let mut c = 0.0;
        if filled[a] && filled[b] {
            c = if bottom_border[a] || top_border[b] { 10.0 } else { 6.0 };
            if heading[b] && !heading[a] {
                c = 1.0;
            }
            if heading[a] && !heading[b] {
                c += 10.0;
            }
        }
        rc[a] += c;
    }
    for c in area.c1..area.c2 {
        if col_joined[c as usize] {
            cc[c as usize] += 6.0;
        }
    }
    // Merged cells.
    let mut seen = rustc_hash::FxHashSet::default();
    for idx in merge_of.values() {
        if !seen.insert(*idx) {
            continue;
        }
        let m = &data.merges[*idx as usize];
        for r in m.r1..m.r2.min(nr as u32 - 1) {
            rc[r as usize] += 100.0;
        }
        for c in m.c1..m.c2.min(nc as u32 - 1) {
            cc[c as usize] += 100.0;
        }
    }
    // Drawings: do not cut through one that fits on a page; cut along the edges of large ones.
    let (aw, ah) = (avail.0 as f64, avail.1 as f64);
    let cw = (g.colx[area.c2 as usize + 1] - g.colx[area.c1 as usize]).max(1.0);
    let ch = (g.rowy[area.r2 as usize + 1] - g.rowy[area.r1 as usize]).max(1.0);
    let nearest = |pos: &[f64], v: f64, lo: u32, hi: u32| -> u32 {
        // Boundary after entry i sits at pos[i + 1].
        let i = (pos.partition_point(|p| *p < v) as u32).clamp(lo + 1, hi + 1);
        let below = i - 1;
        if i <= hi && (pos[i as usize + 1] - v).abs() < (pos[i as usize] - v).abs() {
            i
        } else {
            below
        }
    };
    let (ax1, ax2) = (g.colx[area.c1 as usize], g.colx[area.c2 as usize + 1]);
    let (ay1, ay2) = (g.rowy[area.r1 as usize], g.rowy[area.r2 as usize + 1]);
    for (d, r) in drawings {
        // Only drawings beside the area matter: a shape further down does not make a column
        // boundary of this band of rows expensive, and vice versa.
        let in_rows = r[1] < ay2 && r[1] + r[3] > ay1;
        let in_cols = r[0] < ax2 && r[0] + r[2] > ax1;
        let line = d.line || r[2] < 2.5 || r[3] < 2.5;
        let text = drawing_has_text(d);
        // Cutting a picture, chart or labelled shape is bad; cutting a line or a plain background is not.
        let crossing = if line {
            4.0
        } else if text {
            40.0
        } else {
            8.0
        };
        // The deeper the cut, the worse: slicing a sliver off an edge costs little, except for
        // shapes with text (their outline and text would be clipped).
        let depth_cost = |v: f64, lo: f64, size: f64| -> f32 {
            let d = (v - lo).min(lo + size - v).max(0.0);
            let frac = (2.0 * d / size.max(1.0)).min(1.0) as f32;
            crossing * if text { frac.max(0.5) } else { frac }
        };
        if r[3] <= ah && in_cols {
            for i in area.r1..area.r2 {
                let y = g.rowy[i as usize + 1];
                if y > r[1] + 1.0 && y < r[1] + r[3] - 1.0 {
                    rc[i as usize] += depth_cost(y, r[1], r[3]);
                }
            }
        }
        if r[2] <= aw && in_rows {
            for i in area.c1..area.c2 {
                let x = g.colx[i as usize + 1];
                if x > r[0] + 1.0 && x < r[0] + r[2] - 1.0 {
                    cc[i as usize] += depth_cost(x, r[0], r[2]);
                }
            }
        }
        if r[2] >= cw * 0.5 && in_cols {
            for y in [r[1], r[1] + r[3]] {
                let i = nearest(&g.rowy, y, area.r1, area.r2);
                if i >= area.r1 && i < area.r2 {
                    rc[i as usize] -= 2.0;
                }
            }
        }
        if r[3] >= ch * 0.5 && in_rows {
            for x in [r[0], r[0] + r[2]] {
                let i = nearest(&g.colx, x, area.c1, area.c2);
                if i >= area.c1 && i < area.c2 {
                    cc[i as usize] -= 2.0;
                }
            }
        }
    }
    (rc, cc)
}

/// One direction (columns or rows) of the grid drawn on a page: optional repeated titles
/// followed by the body range. Entries are dense, so index arithmetic finds a column/row.
struct Axis {
    num: Vec<u32>,
    /// Physical left edge of each entry (mirrored for right-to-left sheets).
    pos: Vec<f32>,
    /// Left edge in left-to-right order (before mirroring).
    lpos: Vec<f32>,
    size: Vec<f32>,
    title: Option<(u32, u32)>,
    body: (u32, u32),
    body_start: usize,
    total: f32,
    rtl: bool,
}

impl Axis {
    fn build(sizes: &[f32], body: (u32, u32), title: Option<(u32, u32)>, rtl: bool) -> Axis {
        let title = title.filter(|t| body.0 > t.1);
        let mut a = Axis { num: Vec::new(), pos: Vec::new(), lpos: Vec::new(), size: Vec::new(), title, body, body_start: 0, total: 0.0, rtl };
        let mut p = 0.0f32;
        if let Some((t1, t2)) = title {
            for n in t1..=t2 {
                a.num.push(n);
                a.lpos.push(p);
                a.size.push(sizes[n as usize]);
                p += sizes[n as usize];
            }
        }
        a.body_start = a.num.len();
        for n in body.0..=body.1 {
            a.num.push(n);
            a.lpos.push(p);
            a.size.push(sizes[n as usize]);
            p += sizes[n as usize];
        }
        a.total = p;
        a.pos = if rtl { a.lpos.iter().zip(&a.size).map(|(l, w)| p - l - w).collect() } else { a.lpos.clone() };
        a
    }

    /// Mirror a left-to-right x coordinate range `[x, x + w)` into physical coordinates.
    fn phys(&self, x: f32, w: f32) -> f32 {
        if self.rtl {
            self.total - x - w
        } else {
            x
        }
    }

    #[inline]
    fn find(&self, n: u32) -> Option<usize> {
        if n >= self.body.0 && n <= self.body.1 {
            return Some(self.body_start + (n - self.body.0) as usize);
        }
        match self.title {
            Some((t1, t2)) if n >= t1 && n <= t2 => Some((n - t1) as usize),
            _ => None,
        }
    }

    /// Physical extent (lo, hi) of the group (title or body) that entry `i` belongs to.
    fn group_bounds(&self, i: usize) -> (f32, f32) {
        let split = self.lpos.get(self.body_start).copied().unwrap_or(self.total);
        let (lo, hi) = if i >= self.body_start { (split, self.total) } else { (0.0, split) };
        if self.rtl {
            (self.total - hi, self.total - lo)
        } else {
            (lo, hi)
        }
    }

    /// Where the sheet range `n1..=n2` lands on this page: one entry per group it intersects,
    /// `(x, w, visible_lo, visible_hi)` in physical coordinates. The range may extend beyond the
    /// page (a merged cell continued from a previous page); the visible part is `lo..hi`.
    fn place(&self, prefix: &[f64], n1: u32, n2: u32) -> Vec<(f32, f32, f32, f32)> {
        let mut out = Vec::new();
        let last = prefix.len().saturating_sub(2) as u32;
        let n2 = n2.min(last);
        if n1 > n2 {
            return out;
        }
        let groups = [self.title.map(|t| (t, 0usize)), Some((self.body, self.body_start))];
        for (a, b, start) in groups.into_iter().flatten().map(|((a, b), st)| (a, b, st)) {
            if n2 < a || n1 > b || start >= self.lpos.len() {
                continue;
            }
            let gl = self.lpos[start];
            let lx = gl + (prefix[n1 as usize] - prefix[a as usize]) as f32;
            let w = (prefix[n2 as usize + 1] - prefix[n1 as usize]) as f32;
            let ghi = gl + (prefix[b as usize + 1] - prefix[a as usize]) as f32;
            let (lo, hi) = if self.rtl { (self.total - ghi, self.total - gl) } else { (gl, ghi) };
            out.push((self.phys(lx, w), w, lo, hi));
        }
        out
    }
}

fn edge_stroke(e: Edge) -> Stroke {
    let (width, dash) = match e.style {
        B_HAIR => (0.25, Dash::Solid),
        B_DOTTED => (0.5, Dash::Dotted),
        B_DASHED => (0.5, Dash::Dashed),
        B_MEDIUM => (1.25, Dash::Solid),
        B_MEDIUM_DASHED => (1.25, Dash::Dashed),
        B_THICK => (2.0, Dash::Solid),
        B_DOUBLE => (0.5, Dash::Solid),
        _ => (0.5, Dash::Solid),
    };
    Stroke { color: e.color(), width, dash }
}

fn push_edge(cmds: &mut Vec<Cmd>, e: Edge, x1: f32, y1: f32, x2: f32, y2: f32) {
    let stroke = edge_stroke(e);
    if e.style == B_DOUBLE {
        let (dx, dy) = if (y1 - y2).abs() < 0.01 { (0.0, 0.75) } else { (0.75, 0.0) };
        cmds.push(Cmd::Line { x1: x1 - dx, y1: y1 - dy, x2: x2 - dx, y2: y2 - dy, stroke });
        cmds.push(Cmd::Line { x1: x1 + dx, y1: y1 + dy, x2: x2 + dx, y2: y2 + dy, stroke });
    } else {
        cmds.push(Cmd::Line { x1, y1, x2, y2, stroke });
    }
}

struct TextJob<'t> {
    text: &'t str,
    kind: Kind,
    font: FontSpec,
    st: &'t CellStyle,
    /// cell (or merged range) box
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    /// how far non-wrapped text may spill to the left / right
    ext_l: f32,
    ext_r: f32,
}

/// True when the first strong character of `s` is right-to-left (Hebrew, Arabic, ...).
fn starts_rtl(s: &str) -> bool {
    for ch in s.chars() {
        let cp = ch as u32;
        if (0x0590..=0x08FF).contains(&cp) || (0xFB1D..=0xFDFF).contains(&cp) || (0xFE70..=0xFEFC).contains(&cp) {
            return true;
        }
        if ch.is_alphabetic() {
            return false;
        }
    }
    false
}

fn draw_text(cmds: &mut Vec<Cmd>, ctx: &mut FontCtx, job: TextJob) {
    let st = job.st;
    let dir = match st.reading {
        1 => TextDir::Ltr,
        2 => TextDir::Rtl,
        _ => TextDir::Auto,
    };
    // Physical alignment of the text inside the cell.
    let halign = match st.halign {
        HA::General => match job.kind {
            Kind::Number => HAlign::Right,
            Kind::Centered => HAlign::Center,
            Kind::Text => {
                // General text aligns to the start of its reading order.
                let rtl_text = match st.reading {
                    2 => true,
                    1 => false,
                    _ => starts_rtl(job.text),
                };
                if rtl_text {
                    HAlign::Right
                } else {
                    HAlign::Left
                }
            }
        },
        HA::Left | HA::Fill | HA::Justify => HAlign::Left,
        HA::Center | HA::Distributed => HAlign::Center,
        HA::Right => HAlign::Right,
    };
    // Alignment as the paragraph sees it (start/end for right-to-left paragraphs).
    let logical = |h: HAlign| -> HAlign {
        match (dir, h) {
            (TextDir::Rtl, HAlign::Left) => HAlign::Right,
            (TextDir::Rtl, HAlign::Right) => HAlign::Left,
            _ => h,
        }
    };
    let indent = st.indent as f32 * INDENT;
    let (pad_l, pad_r) = match halign {
        HAlign::Right => (PAD_X, PAD_X + indent),
        HAlign::Center => (PAD_X, PAD_X),
        _ => (PAD_X + indent, PAD_X),
    };
    let wrap = (st.wrap || job.text.contains('\n')) && st.rotation == 0;
    let v_off = |text_h: f32| -> f32 {
        match st.valign {
            VA::Top => 0.5,
            VA::Center => (job.h - text_h) * 0.5,
            VA::Bottom => job.h - text_h - 0.5,
        }
    };

    if st.rotation != 0 && st.rotation != 255 {
        // Rotated text: lay out on one line and rotate around the cell centre.
        let para = Paragraph::simple(job.text, job.font, HAlign::Left);
        let lay = layout_paragraph(ctx, &para, 1.0e7, 1.0, false);
        let tw = lay.max_width();
        let th = lay.height;
        let (cx, cy) = (job.x + job.w * 0.5, job.y + job.h * 0.5);
        cmds.push(Cmd::PushClip { x: job.x, y: job.y, w: job.w, h: job.h });
        cmds.push(Cmd::rotate_flip(-(st.rotation as f32), false, false, cx, cy));
        cmds.push(Cmd::LaidText { x: cx - tw * 0.5, y: cy - th * 0.5, layout: Box::new(lay) });
        cmds.push(Cmd::Pop);
        cmds.push(Cmd::Pop);
        return;
    }

    if wrap {
        let inner = (job.w - pad_l - pad_r).max(4.0);
        let mut para = Paragraph::simple(job.text, job.font, logical(halign));
        para.dir = dir;
        let mut lay = layout_paragraph(ctx, &para, inner, 1.0, true);
        if st.shrink && lay.height > job.h && lay.height > 0.0 {
            let s = (job.h / lay.height).clamp(0.3, 1.0);
            para.spans[0].font.size *= s;
            lay = layout_paragraph(ctx, &para, inner, 1.0, true);
        }
        let clip = lay.height > job.h + 0.5 || lay.max_width() > inner + 0.5;
        let y = job.y + if clip { v_off(lay.height).max(0.0).min((job.h - lay.height).max(0.0)) } else { v_off(lay.height) };
        // top-align text that does not fit, like Excel shows the first lines
        let y = if lay.height > job.h { job.y } else { y };
        if clip {
            cmds.push(Cmd::PushClip { x: job.x, y: job.y, w: job.w, h: job.h });
        }
        cmds.push(Cmd::LaidText { x: job.x + pad_l, y, layout: Box::new(lay) });
        if clip {
            cmds.push(Cmd::Pop);
        }
        return;
    }

    // ---- single line
    let avail = (job.w - pad_l - pad_r).max(0.0);
    let mut para = Paragraph { spans: vec![TextSpan::new(job.text, job.font)], ..Default::default() };
    let mut lay = layout_paragraph(ctx, &para, 1.0e7, 1.0, false);
    let mut tw = lay.max_width();
    if tw > avail + 0.3 {
        if st.shrink && tw > 0.0 {
            para.spans[0].font.size *= (avail / tw).clamp(0.2, 1.0);
            lay = layout_paragraph(ctx, &para, 1.0e7, 1.0, false);
            tw = lay.max_width();
        } else if job.kind == Kind::Number {
            // Numbers never spill into neighbours: Excel and LibreOffice show ### instead.
            let hash_w = ctx.measure("#", &job.font).max(0.1);
            let n = (avail / hash_w).floor() as usize;
            if n == 0 {
                return;
            }
            para.spans[0].text = "#".repeat(n.min(255));
            lay = layout_paragraph(ctx, &para, 1.0e7, 1.0, false);
            tw = lay.max_width();
        }
    }
    let x = match halign {
        HAlign::Right => job.x + job.w - pad_r - tw,
        HAlign::Center => job.x + (job.w - tw) * 0.5,
        _ => job.x + pad_l,
    };
    if dir == TextDir::Rtl && job.kind != Kind::Number {
        // Re-lay out right-to-left in a box exactly as wide as the text, so the run order follows
        // the paragraph direction while the position computed here stays valid.
        para.dir = dir;
        para.align = HAlign::Left;
        lay = layout_paragraph(ctx, &para, tw + 0.01, 1.0, false);
    }
    let th = lay.height;
    let y = job.y + v_off(th);
    // Text may spill over empty neighbours, limited by `ext_l` / `ext_r`.
    let (lim_l, lim_r) = match halign {
        HAlign::Right => (job.ext_l, job.x + job.w),
        HAlign::Center => (job.ext_l, job.ext_r),
        _ => (job.x, job.ext_r),
    };
    let clip = x < lim_l - 0.2 || x + tw > lim_r + 0.2 || th > job.h + 1.5;
    if clip {
        cmds.push(Cmd::PushClip { x: lim_l, y: job.y, w: (lim_r - lim_l).max(0.0), h: job.h });
    }
    cmds.push(Cmd::LaidText { x, y, layout: Box::new(lay) });
    if clip {
        cmds.push(Cmd::Pop);
    }
}

/// Cells of a row that fall into the page's title and body column ranges, with their axis index.
fn page_cells<'c>(cells: &'c [Cell], ax: &'c Axis) -> impl Iterator<Item = (usize, usize, &'c Cell)> + 'c {
    let ranges = [ax.title, Some(ax.body)];
    ranges.into_iter().flatten().flat_map(move |(a, b)| {
        let start = cells.partition_point(|c| c.col < a);
        cells[start..].iter().enumerate().take_while(move |(_, c)| c.col <= b).filter_map(move |(k, c)| ax.find(c.col).map(|i| (i, start + k, c)))
    })
}

struct HeaderCtx<'a> {
    page: usize,
    pages: usize,
    sheet: &'a str,
    date: &'a str,
    time: &'a str,
}

/// Split an Excel header/footer string into its left / centre / right sections, resolving `&` codes.
fn parse_header_footer(src: &str, h: &HeaderCtx) -> [String; 3] {
    let mut out = [String::new(), String::new(), String::new()];
    let mut sec = 1usize;
    let c: Vec<char> = src.chars().collect();
    let mut i = 0;
    while i < c.len() {
        if c[i] != '&' {
            out[sec].push(c[i]);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&code) = c.get(i) else { break };
        i += 1;
        match code {
            'L' | 'l' => sec = 0,
            'C' | 'c' => sec = 1,
            'R' | 'r' => sec = 2,
            'P' | 'p' => out[sec].push_str(&h.page.to_string()),
            'N' | 'n' => out[sec].push_str(&h.pages.to_string()),
            'A' | 'a' => out[sec].push_str(h.sheet),
            'D' | 'd' => out[sec].push_str(h.date),
            'T' | 't' => out[sec].push_str(h.time),
            '&' => out[sec].push('&'),
            '"' => {
                // &"font,style"
                while i < c.len() && c[i] != '"' {
                    i += 1;
                }
                i += 1;
            }
            'K' | 'k' => i = (i + 6).min(c.len()),
            '0'..='9' => {
                while i < c.len() && c[i].is_ascii_digit() {
                    i += 1;
                }
            }
            // &F file name, &Z path, &G picture and the font toggles (&B &I &U &S &E &X &Y) produce nothing
            _ => {}
        }
    }
    out
}

fn now_strings() -> (String, String) {
    let secs = crate::now_unix_secs();
    let (y, m, d, _) = crate::numfmt::serial_to_ymd((secs / 86400) as i64 + 25569, false);
    let t = secs % 86400;
    (format!("{}/{}/{}", y, m, d), format!("{}:{:02}", t / 3600, (t / 60) % 60))
}

fn render_page(wb: &Wb, plan: &Plan, pd: &PageDef, ctx: &mut FontCtx, page_no: usize, total_pages: usize, now: &(String, String)) -> Page {
    let g = &plan.g;
    let data = &*plan.data;
    let styles = &wb.styles;
    let si = plan.si;
    let ax = Axis::build(&g.colw, (pd.c1, pd.c2), plan.title_cols, data.rtl);
    let ay = Axis::build(&g.rowh, (pd.r1, pd.r2), plan.title_rows, false);
    let mut page = Page::new(g.page_w, g.page_h);
    let cmds = &mut page.cmds;
    let has_merges = !plan.merge_of.is_empty();

    let avail_w = g.page_w - g.m[0] - g.m[1];
    let avail_h = g.page_h - g.m[2] - g.m[3];
    let ps = &data.page;
    let scale = g.scale;
    let free_w = (avail_w - ax.total * scale).max(0.0);
    let ox = g.m[0] + if g.h_center { free_w * 0.5 } else if ax.rtl { free_w } else { 0.0 };
    let oy = g.m[2] + if g.v_center { ((avail_h - ay.total * scale) * 0.5).max(0.0) } else { 0.0 };
    cmds.push(Cmd::PushTransform([scale, 0.0, 0.0, scale, ox, oy]));
    cmds.push(Cmd::PushClip { x: -1.0, y: -1.0, w: ax.total.min(avail_w / scale + 0.5) + 2.0, h: ay.total.min(avail_h / scale + 0.5) + 2.0 });

    // Row lookups for this page.
    let rows: Vec<Option<&Row>> = ay.num.iter().zip(&ay.size).map(|(n, h)| if *h > 0.0 { data.find_row(*n) } else { None }).collect();

    // ---- gridlines (painted first so fills and borders cover them)
    if plan.gridlines {
        let stroke = Stroke::solid(GRID_COLOR, 0.35);
        for i in 0..ay.num.len() {
            if ay.size[i] > 0.0 || i == 0 {
                cmds.push(Cmd::Line { x1: 0.0, y1: ay.pos[i], x2: ax.total, y2: ay.pos[i], stroke });
            }
        }
        cmds.push(Cmd::Line { x1: 0.0, y1: ay.total, x2: ax.total, y2: ay.total, stroke });
        for i in 0..ax.num.len() {
            if ax.size[i] > 0.0 || i == 0 {
                cmds.push(Cmd::Line { x1: ax.pos[i], y1: 0.0, x2: ax.pos[i], y2: ay.total, stroke });
            }
        }
        cmds.push(Cmd::Line { x1: ax.total, y1: 0.0, x2: ax.total, y2: ay.total, stroke });
    }

    // Merged ranges touching this page (including ones continued from a previous page).
    let mut page_merges: Vec<(u32, [f32; 4], [f32; 4])> = Vec::new();
    if has_merges {
        for (mi, m) in data.merges.iter().enumerate() {
            if !plan.merge_of.contains_key(&(m.r1, m.c1)) {
                continue;
            }
            let xs = ax.place(&g.colx, m.c1, m.c2);
            if xs.is_empty() {
                continue;
            }
            let ys = ay.place(&g.rowy, m.r1, m.r2);
            for &(x, w, xlo, xhi) in &xs {
                for &(y, h, ylo, yhi) in &ys {
                    let (cx1, cx2) = (x.max(xlo), (x + w).min(xhi));
                    let (cy1, cy2) = (y.max(ylo), (y + h).min(yhi));
                    if cx2 - cx1 > 0.01 && cy2 - cy1 > 0.01 {
                        page_merges.push((mi as u32, [x, y, w, h], [cx1, cy1, cx2 - cx1, cy2 - cy1]));
                    }
                }
            }
        }
    }

    // ---- fills
    for &(mi, _, vis) in &page_merges {
        let m = &data.merges[mi as usize];
        let fill = data.find_cell(m.r1, m.c1).and_then(|c| styles.get(c.style).fill);
        match fill {
            Some(c) => cmds.push(Cmd::Rect { x: vis[0], y: vis[1], w: vis[2], h: vis[3], fill: Some(c), stroke: None, radius: 0.0 }),
            None if plan.gridlines => cmds.push(Cmd::Rect { x: vis[0] + 0.3, y: vis[1] + 0.3, w: vis[2] - 0.6, h: vis[3] - 0.6, fill: Some(Color::WHITE), stroke: None, radius: 0.0 }),
            None => {}
        }
    }
    for (ri, row) in rows.iter().enumerate() {
        let Some(row) = row else { continue };
        let (y, h) = (ay.pos[ri], ay.size[ri]);
        let mut run: Option<(Color, f32, f32)> = None;
        let flush = |run: &mut Option<(Color, f32, f32)>, cmds: &mut Vec<Cmd>| {
            if let Some((c, x1, x2)) = run.take() {
                cmds.push(Cmd::Rect { x: x1, y, w: x2 - x1, h, fill: Some(c), stroke: None, radius: 0.0 });
            }
        };
        for (ci, _, cell) in page_cells(data.row_cells(row), &ax) {
            let st = styles.get(cell.style);
            let merged = if has_merges { plan.merge_of.get(&(row.r, cell.col)).map(|m| &data.merges[*m as usize]) } else { None };
            if merged.is_some() {
                flush(&mut run, cmds);
                continue;
            }
            let (x, w) = (ax.pos[ci], ax.size[ci]);
            match st.fill {
                Some(c) if w > 0.0 => match &mut run {
                    Some((rc, x1, x2)) if *rc == c && ((*x2 - x).abs() < 0.01 || (*x1 - (x + w)).abs() < 0.01) => {
                        *x1 = x1.min(x);
                        *x2 = x2.max(x + w);
                    }
                    _ => {
                        flush(&mut run, cmds);
                        run = Some((c, x, x + w));
                    }
                },
                Some(_) => {}
                None => flush(&mut run, cmds),
            }
        }
        flush(&mut run, cmds);
    }

    // ---- borders: every shared edge is drawn once, using the heavier of the two candidates
    let merge_rect = |r: u32, c: u32| -> Option<&Rect> {
        if has_merges {
            plan.merge_of.get(&(r, c)).map(|m| &data.merges[*m as usize])
        } else {
            None
        }
    };
    // bordered cells per page row: (axis col index, col number, border)
    let mut brow: Vec<Vec<(usize, u32, Border)>> = Vec::with_capacity(rows.len());
    let mut any_border = false;
    for row in rows.iter() {
        let mut v = Vec::new();
        if let Some(row) = row {
            for (ci, _, cell) in page_cells(data.row_cells(row), &ax) {
                let mut b = styles.get(cell.style).border;
                if b.any() && ax.size[ci] > 0.0 {
                    if let Some(m) = merge_rect(row.r, cell.col) {
                        // edges inside a merged range are not drawn
                        if row.r > m.r1 {
                            b.top = Edge::default();
                        }
                        if row.r < m.r2 {
                            b.bottom = Edge::default();
                        }
                        if cell.col > m.c1 {
                            b.left = Edge::default();
                        }
                        if cell.col < m.c2 {
                            b.right = Edge::default();
                        }
                    }
                    if ax.rtl {
                        std::mem::swap(&mut b.left, &mut b.right);
                    }
                    if b.any() {
                        v.push((ci, cell.col, b));
                    }
                }
            }
        }
        if ax.rtl {
            // keep entries in physical left-to-right order
            v.reverse();
        }
        any_border |= !v.is_empty();
        brow.push(v);
    }
    if any_border {
        // horizontal edges on boundary j (between page rows j-1 and j)
        let mut hrun: Option<(Edge, f32, f32)> = None;
        // previous visible row index for each boundary
        let visible: Vec<usize> = (0..rows.len()).filter(|i| ay.size[*i] > 0.0).collect();
        for vi in 0..=visible.len() {
            let upper = if vi > 0 { Some(visible[vi - 1]) } else { None };
            let lower = visible.get(vi).copied();
            let y = match (lower, upper) {
                (Some(l), _) => ay.pos[l],
                (None, Some(u)) => ay.pos[u] + ay.size[u],
                _ => continue,
            };
            let up: &[(usize, u32, Border)] = upper.map(|u| brow[u].as_slice()).unwrap_or(&[]);
            let lo: &[(usize, u32, Border)] = lower.map(|l| brow[l].as_slice()).unwrap_or(&[]);
            // A title row block is not adjacent to the body rows below it in the sheet, but it is on the page.
            let (mut a, mut b) = (0usize, 0usize);
            // entries are in physical order: ascending index, or descending when mirrored
            let key = |ci: usize| if ax.rtl { usize::MAX - 1 - ci } else { ci };
            while a < up.len() || b < lo.len() {
                let ka = up.get(a).map(|e| key(e.0)).unwrap_or(usize::MAX);
                let kb = lo.get(b).map(|e| key(e.0)).unwrap_or(usize::MAX);
                let kmin = ka.min(kb);
                let ci = if ka == kmin { up[a].0 } else { lo[b].0 };
                let mut e = Edge::default();
                if ka == kmin {
                    e = e.stronger(up[a].2.bottom);
                    a += 1;
                }
                if kb == kmin {
                    e = e.stronger(lo[b].2.top);
                    b += 1;
                }
                if !e.is_some() {
                    continue;
                }
                let (x1, x2) = (ax.pos[ci], ax.pos[ci] + ax.size[ci]);
                match &mut hrun {
                    Some((re, _, rx2)) if *re == e && (*rx2 - x1).abs() < 0.01 => *rx2 = x2,
                    _ => {
                        if let Some((re, rx1, rx2)) = hrun.take() {
                            push_edge(cmds, re, rx1, y, rx2, y);
                        }
                        hrun = Some((e, x1, x2));
                    }
                }
            }
            if let Some((re, rx1, rx2)) = hrun.take() {
                push_edge(cmds, re, rx1, y, rx2, y);
            }
        }
        // vertical edges, merged down the page per boundary position
        let mut open: FxHashMap<i32, (f32, Edge, f32, f32)> = FxHashMap::default();
        let qx = |x: f32| (x * 64.0).round() as i32;
        let put = |open: &mut FxHashMap<i32, (f32, Edge, f32, f32)>, cmds: &mut Vec<Cmd>, x: f32, e: Edge, y1: f32, y2: f32| match open.get_mut(&qx(x)) {
            Some((_, oe, _, oy2)) if *oe == e && (*oy2 - y1).abs() < 0.01 => *oy2 = y2,
            Some(slot) => {
                let (ox, oe, oy1, oy2) = *slot;
                push_edge(cmds, oe, ox, oy1, ox, oy2);
                *slot = (x, e, y1, y2);
            }
            None => {
                open.insert(qx(x), (x, e, y1, y2));
            }
        };
        for &ri in &visible {
            let (y1, y2) = (ay.pos[ri], ay.pos[ri] + ay.size[ri]);
            let cells = &brow[ri];
            for (k, (ci, _, b)) in cells.iter().enumerate() {
                let x = ax.pos[*ci];
                let xr = x + ax.size[*ci];
                // left edge: combine with the right edge of the neighbour that touches it
                let mut left = b.left;
                if k > 0 {
                    let (pci, _, pb) = &cells[k - 1];
                    if (ax.pos[*pci] + ax.size[*pci] - x).abs() < 0.01 {
                        left = left.stronger(pb.right);
                    }
                }
                if left.is_some() {
                    put(&mut open, cmds, x, left, y1, y2);
                }
                // right edge: only if no bordered neighbour will draw it as its left edge
                let next_touches = cells.get(k + 1).map(|(nci, _, _)| (ax.pos[*nci] - xr).abs() < 0.01).unwrap_or(false);
                if b.right.is_some() && !next_touches {
                    put(&mut open, cmds, xr, b.right, y1, y2);
                }
            }
        }
        let mut rest: Vec<(f32, Edge, f32, f32)> = open.into_values().collect();
        rest.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (x, e, y1, y2) in rest {
            push_edge(cmds, e, x, y1, x, y2);
        }
    }

    // ---- text
    for &(mi, full, vis) in &page_merges {
        let m = &data.merges[mi as usize];
        let Some(cell) = data.find_cell(m.r1, m.c1) else { continue };
        if !cell.has_value() {
            continue;
        }
        let st = styles.get(cell.style);
        let (text, kind, color) = display(wb, si, m.r1, cell, data, st);
        if text.is_empty() {
            continue;
        }
        let mut font = st.font;
        if let Some(c) = color {
            font.color = c;
        }
        let partial = (vis[2] - full[2]).abs() > 0.01 || (vis[3] - full[3]).abs() > 0.01;
        if partial {
            cmds.push(Cmd::PushClip { x: vis[0], y: vis[1], w: vis[2], h: vis[3] });
        }
        draw_text(cmds, ctx, TextJob { text: &text, kind, font, st, x: full[0], y: full[1], w: full[2], h: full[3], ext_l: full[0], ext_r: full[0] + full[2] });
        if partial {
            cmds.push(Cmd::Pop);
        }
    }
    for (ri, row) in rows.iter().enumerate() {
        let Some(row) = row else { continue };
        let (y, h) = (ay.pos[ri], ay.size[ri]);
        let cells = data.row_cells(row);
        for (ci, k, cell) in page_cells(cells, &ax) {
            if !cell.has_value() || ax.size[ci] <= 0.0 {
                continue;
            }
            if merge_rect(row.r, cell.col).is_some() {
                continue;
            }
            let st = styles.get(cell.style);
            let (text, kind, color) = display(wb, si, row.r, cell, data, st);
            if text.is_empty() {
                continue;
            }
            let (x, w, bh) = (ax.pos[ci], ax.size[ci], h);
            // Spill limits: up to the next / previous cell that has a value, within this column group.
            let (g_lo, g_hi) = ax.group_bounds(ci);
            let (mut ext_l, mut ext_r) = (x, x + w);
            if kind != Kind::Number {
                ext_r = g_hi;
                ext_l = g_lo;
                let mut j = k + 1;
                while let Some(nc) = cells.get(j) {
                    if nc.has_value() {
                        if let Some(ni) = ax.find(nc.col) {
                            if ni > ci {
                                if ax.rtl {
                                    ext_l = ext_l.max(ax.pos[ni] + ax.size[ni]);
                                } else {
                                    ext_r = ext_r.min(ax.pos[ni]);
                                }
                            }
                        }
                        break;
                    }
                    j += 1;
                }
                let mut j = k;
                while j > 0 {
                    j -= 1;
                    let pc = &cells[j];
                    if pc.has_value() {
                        if let Some(pi) = ax.find(pc.col) {
                            if pi < ci {
                                if ax.rtl {
                                    ext_r = ext_r.min(ax.pos[pi]);
                                } else {
                                    ext_l = ext_l.max(ax.pos[pi] + ax.size[pi]);
                                }
                            }
                        }
                        break;
                    }
                }
            }
            let mut font = st.font;
            if let Some(c) = color {
                font.color = c;
            }
            draw_text(cmds, ctx, TextJob { text: &text, kind, font, st, x, y, w, h: bh, ext_l, ext_r });
        }
    }

    // ---- pictures and charts (anchored in the body area)
    if !plan.drawings.is_empty() {
        let (bx, bx2) = ax.group_bounds(ax.body_start);
        let lbx = ax.lpos.get(ax.body_start).copied().unwrap_or(0.0);
        let by = ay.pos[ay.body_start];
        let (sx, sy) = (g.colx[pd.c1 as usize], g.rowy[pd.r1 as usize]);
        let (bw, bhh) = (bx2 - bx, ay.total - by);
        for (d, r) in &plan.drawings {
            let x = ax.phys((r[0] - sx) as f32 + lbx, r[2] as f32);
            let y = (r[1] - sy) as f32 + by;
            let (w, h) = (r[2] as f32, r[3] as f32);
            // Arrowheads and outlines may reach a little outside a shape's frame.
            let pad = if matches!(d.content, Content::Shapes(..)) { 12.0 } else { 0.0 };
            if x - pad >= bx + bw || x + w + pad <= bx || y - pad >= by + bhh || y + h + pad <= by {
                continue;
            }
            let needs_clip = x < bx || y < by || x + w > bx + bw || y + h > by + bhh;
            if needs_clip {
                cmds.push(Cmd::PushClip { x: bx, y: by, w: bw, h: bhh });
            }
            match &d.content {
                Content::Image(img, crop) => cmds.push(Cmd::Image { x, y, w, h, image: img.clone(), crop: *crop }),
                Content::Chart(ch) => {
                    let mut c = (**ch).clone();
                    (c.x, c.y, c.w, c.h) = (x, y, w, h);
                    cmds.push(Cmd::Chart(Box::new(c)));
                }
                Content::Shapes(list, nw, nh) => {
                    // Scale the natural frame onto the anchor (they normally agree); keep 1:1 on an
                    // axis where either size is zero (straight connectors).
                    let sx = if *nw > 0.01 && w > 0.01 { w / nw } else { 1.0 };
                    let sy = if *nh > 0.01 && h > 0.01 { h / nh } else { 1.0 };
                    cmds.push(Cmd::PushTransform([sx, 0.0, 0.0, sy, x, y]));
                    cmds.extend(list.iter().cloned());
                    cmds.push(Cmd::Pop);
                }
            }
            if needs_clip {
                cmds.push(Cmd::Pop);
            }
        }
    }

    cmds.push(Cmd::Pop);
    cmds.push(Cmd::Pop);

    // ---- header / footer (not scaled)
    if g.header_footer && (!ps.header.is_empty() || !ps.footer.is_empty()) {
        let hc = HeaderCtx { page: page_no, pages: total_pages, sheet: &wb.sheets[si as usize].name, date: &now.0, time: &now.1 };
        let font = FontSpec { color: Color::BLACK, bold: false, italic: false, underline: false, strike: false, ..styles.default_font };
        let band = |cmds: &mut Vec<Cmd>, src: &str, y: f32, h: f32, valign: VAlign| {
            if src.is_empty() {
                return;
            }
            let parts = parse_header_footer(src, &hc);
            for (text, align) in parts.iter().zip([HAlign::Left, HAlign::Center, HAlign::Right]) {
                if text.trim().is_empty() {
                    continue;
                }
                let mut tb = TextBox::new(g.m[0], y, avail_w, h, vec![Paragraph::simple(text.trim_matches('\n'), font, align)]);
                tb.valign = valign;
                tb.wrap = false;
                cmds.push(Cmd::TextBox(Box::new(tb)));
            }
        };
        band(cmds, &ps.header, g.m[4], (g.m[2] - g.m[4]).max(12.0), VAlign::Top);
        band(cmds, &ps.footer, g.page_h - g.m[3], (g.m[3] - g.m[5]).max(12.0), VAlign::Bottom);
    }
    page
}

/// The page plan of a sheet, or `None` when it is empty or skipped by a per-sheet rule.
fn plan_sheet(wb: &Wb, si: u32, ctx: &mut FontCtx, opts: &Options, images: &mut FxHashMap<String, Arc<ImageSource>>) -> Option<Plan> {
    let cfg = sheet_cfg(wb, si, opts);
    if cfg.skip {
        return None;
    }
    build_plan(wb, si, ctx, opts, &cfg, images)
}

/// How every sheet would be laid out, without drawing anything. Page numbers count the pages of
/// the visible sheets in output order.
pub(crate) fn describe_workbook(wb: &Wb, ctx: &mut FontCtx, opts: &Options) -> Vec<SheetReport> {
    let mut images: FxHashMap<String, Arc<ImageSource>> = FxHashMap::default();
    let mut out = Vec::new();
    let mut page = 0usize;
    for si in 0..wb.sheets.len() as u32 {
        let info = &wb.sheets[si as usize];
        let cfg = sheet_cfg(wb, si, opts);
        let mut rep = SheetReport { index: si + 1, name: info.name.clone(), hidden: !info.visible, layout: cfg.layout, pattern: "skipped", repeat_rows: None, repeat_cols: None, pages: Vec::new(), thin_pages: 0, text_pt: None };
        if info.visible && !cfg.skip {
            match build_plan(wb, si, ctx, opts, &cfg, &mut images) {
                Some(p) => {
                    rep.pattern = p.pattern;
                    // Headings only count in the directions the sheet is actually split.
                    let by_rows = matches!(p.pattern, "rows" | "grid" | "print" | "content");
                    let by_cols = matches!(p.pattern, "columns" | "grid" | "print" | "content");
                    rep.repeat_rows = p.title_rows.filter(|_| by_rows);
                    rep.repeat_cols = p.title_cols.filter(|_| by_cols);
                    let avail = (p.g.page_w - p.g.m[0] - p.g.m[1]).max(1.0);
                    let mut prev: Option<&PageDef> = None;
                    let mut band_pages = std::collections::HashMap::<(u32, u32), usize>::new();
                    for pd in &p.pages {
                        *band_pages.entry((pd.r1, pd.r2)).or_default() += 1;
                    }
                    for pd in &p.pages {
                        page += 1;
                        // New part of the page: what the previous page of the same band did not show.
                        let from = match prev {
                            Some(q) if (q.r1, q.r2) == (pd.r1, pd.r2) && q.c2 >= pd.c1 && q.c1 <= pd.c1 => (q.c2 + 1).min(pd.c2 + 1),
                            _ => pd.c1,
                        };
                        let new_w = (p.g.colx[pd.c2 as usize + 1] - p.g.colx[from as usize]).max(0.0) as f32;
                        let fill = new_w * p.g.scale / avail;
                        let thin = band_pages[&(pd.r1, pd.r2)] > 1 && fill < layout::THIN_FILL;
                        rep.thin_pages += thin as usize;
                        if p.base_font > 0.0 {
                            let t = p.base_font * p.g.scale;
                            rep.text_pt = Some(rep.text_pt.map_or(t, |x: f32| x.min(t)));
                        }
                        rep.pages.push(PageReport { page, range: CellRange { r1: pd.r1, c1: pd.c1, r2: pd.r2, c2: pd.c2 }, fill, scale: p.g.scale, thin });
                        prev = Some(pd);
                    }
                }
                None => rep.pattern = "empty",
            }
            wb.release(si);
        }
        out.push(rep);
    }
    out
}

pub(crate) fn render_workbook(wb: &Wb, ctx: &mut FontCtx, opts: &Options, ctl: &ParseCtl, emit: &mut EmitFn) {
    let visible: Vec<u32> = (0..wb.sheets.len() as u32).filter(|i| wb.sheets[*i as usize].visible).collect();
    let mut images: FxHashMap<String, Arc<ImageSource>> = FxHashMap::default();
    let mut plans: Vec<Option<Option<Plan>>> = visible.iter().map(|_| None).collect();
    let mut total: Option<usize> = None;
    let mut emitted = 0usize;
    let now = now_strings();
    for vi in 0..visible.len() {
        if ctl.done() {
            break;
        }
        let si = visible[vi];
        let plan = match plans[vi].take() {
            Some(p) => p,
            None => plan_sheet(wb, si, ctx, opts, &mut images),
        };
        let Some(plan) = plan else {
            wb.release(si);
            continue;
        };
        // "Page 1 of N" needs the page count of the whole workbook: plan the remaining sheets now.
        let needs_total = plan.data.page.header.contains("&N") || plan.data.page.footer.contains("&N") || plan.data.page.header.contains("&n") || plan.data.page.footer.contains("&n");
        if needs_total && total.is_none() {
            let mut n = emitted + plan.pages.len();
            for vj in vi + 1..visible.len() {
                if plans[vj].is_none() {
                    plans[vj] = Some(plan_sheet(wb, visible[vj], ctx, opts, &mut images));
                }
                n += plans[vj].as_ref().and_then(|p| p.as_ref()).map(|p| p.pages.len()).unwrap_or(0);
            }
            total = Some(n);
        }
        let first = plan.data.page.first_page.map(|p| p as usize);
        for (pi, pd) in plan.pages.iter().enumerate() {
            if ctl.done() {
                break;
            }
            let page_no = match first {
                Some(f) => f + pi,
                None => emitted + 1,
            };
            let page = render_page(wb, &plan, pd, ctx, page_no, total.unwrap_or(emitted + plan.pages.len() - pi), &now);
            emit(ctx, page);
            emitted += 1;
        }
        drop(plan);
        wb.release(si);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slicing() {
        let sizes = vec![0.0, 10.0, 10.0, 10.0, 10.0, 10.0];
        assert_eq!(slices(1, 5, &sizes, 25.0, None, 0.0, &[]), vec![(1, 2), (3, 4), (5, 5)]);
        assert_eq!(slices(1, 5, &sizes, 100.0, None, 0.0, &[2]), vec![(1, 2), (3, 5)]);
        // a repeated title row of 10 leaves room for one body row less on later pages
        assert_eq!(slices(1, 5, &sizes, 30.0, Some((1, 1)), 10.0, &[]), vec![(1, 3), (4, 5)]);
        // an oversized single entry still gets its own slice
        assert_eq!(slices(1, 2, &[0.0, 500.0, 10.0], 100.0, None, 0.0, &[]), vec![(1, 1), (2, 2)]);
    }

    #[test]
    fn header_codes() {
        let h = HeaderCtx { page: 3, pages: 9, sheet: "Data", date: "2026/1/2", time: "9:05" };
        let p = parse_header_footer("&L&\"Arial,Bold\"&12Left &A&C&P / &N&R&D &T && done", &h);
        assert_eq!(p[0], "Left Data");
        assert_eq!(p[1], "3 / 9");
        assert_eq!(p[2], "2026/1/2 9:05 & done");
        let p = parse_header_footer("plain", &h);
        assert_eq!(p[1], "plain");
        let _ = parse_header_footer("&", &h);
        let _ = parse_header_footer("&\"unterminated", &h);
        let _ = parse_header_footer("&K", &h);
    }

    #[test]
    fn axis_lookup() {
        let sizes = vec![0.0, 10.0, 20.0, 30.0, 40.0, 50.0];
        let a = Axis::build(&sizes, (3, 5), Some((1, 1)), false);
        assert_eq!(a.num, vec![1, 3, 4, 5]);
        assert_eq!(a.find(1), Some(0));
        assert_eq!(a.find(2), None);
        assert_eq!(a.find(4), Some(2));
        assert_eq!(a.pos[1], 10.0);
        assert_eq!(a.total, 130.0);
        let prefix: Vec<f64> = vec![0.0, 0.0, 10.0, 30.0, 60.0, 100.0, 150.0];
        // merged C1:D1 inside the body; B..D partially visible (B is not on the page)
        assert_eq!(a.place(&prefix, 3, 4), vec![(10.0, 70.0, 10.0, 130.0)]);
        assert_eq!(a.place(&prefix, 2, 3), vec![(-10.0, 50.0, 10.0, 130.0)]);
        assert_eq!(a.place(&prefix, 1, 1), vec![(0.0, 10.0, 0.0, 10.0)]);
        // titles are not repeated on the page that contains them
        let b = Axis::build(&sizes, (1, 2), Some((1, 1)), false);
        assert_eq!(b.num, vec![1, 2]);
        // mirrored: first column on the right
        let r = Axis::build(&sizes, (3, 5), Some((1, 1)), true);
        assert_eq!(r.pos, vec![120.0, 90.0, 50.0, 0.0]);
        assert_eq!(r.place(&[0.0, 0.0, 10.0, 30.0, 60.0, 100.0, 150.0], 3, 4), vec![(50.0, 70.0, 0.0, 120.0)]);
        assert_eq!(r.group_bounds(0), (120.0, 130.0));
        assert_eq!(r.group_bounds(2), (0.0, 120.0));
        assert!(starts_rtl("  123 שלום"));
        assert!(!starts_rtl("abc شكرا"));
        assert_eq!(b.num, vec![1, 2]);
    }
}
