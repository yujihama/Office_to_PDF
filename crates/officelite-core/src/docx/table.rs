//! Tables: grid, merged cells, table-style conditional formatting, borders and row drawing.

use roxmltree::Node;

use super::para::{draw_border, Env};
use super::props::{merge_b6, parse_border, parse_borders6, parse_margins, parse_shd, Bdr, Borders6, TblFmt, TblStyle, COND_KINDS};
use super::{blocks_height, draw_blocks, Block, Dx};
use crate::fonts::FontCtx;
use crate::ir::{Cmd, Color, HAlign, VAlign};
use crate::ooxml::{attr, attr_f64, child, children, elements, local, twips_to_pt};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum VMerge {
    None,
    Restart,
    Continue,
}

#[derive(Clone)]
pub(crate) struct Cell {
    /// Grid column range `c0..c1`.
    pub c0: usize,
    pub c1: usize,
    pub vm: VMerge,
    pub blocks: Vec<Block>,
    pub content_h: f32,
    pub fill: Option<Color>,
    /// top, left, bottom, right
    pub b: [Bdr; 4],
    /// top, left, bottom, right
    pub mar: [f32; 4],
    pub valign: VAlign,
    /// Height of the whole vertical merge (restart cells) or 0.
    pub span_h: f32,
}

#[derive(Clone)]
pub(crate) struct Row {
    pub h: f32,
    pub cells: Vec<Cell>,
    pub header: bool,
}

#[derive(Clone)]
pub(crate) struct TableBlock {
    /// Offset of the table's left edge from the content box.
    pub x_off: f32,
    /// Column boundaries relative to the table's left edge (`ncols + 1` entries).
    pub col_x: Vec<f32>,
    pub rows: Vec<Row>,
    pub header_rows: usize,
    pub height: f32,
}

struct Look {
    first_row: bool,
    last_row: bool,
    first_col: bool,
    last_col: bool,
    h_band: bool,
    v_band: bool,
}

fn parse_look(tbl_pr: Option<Node>) -> Look {
    let mut look = Look { first_row: true, last_row: false, first_col: true, last_col: false, h_band: true, v_band: false };
    let Some(l) = tbl_pr.and_then(|p| child(p, "tblLook")) else { return look };
    let flag = |name: &str| attr(l, name).map(|v| matches!(v, "1" | "true" | "on"));
    if let Some(v) = attr(l, "val").and_then(|v| u32::from_str_radix(v, 16).ok()) {
        look = Look { first_row: v & 0x20 != 0, last_row: v & 0x40 != 0, first_col: v & 0x80 != 0, last_col: v & 0x100 != 0, h_band: v & 0x200 == 0, v_band: v & 0x400 == 0 };
    }
    if let Some(v) = flag("firstRow") {
        look.first_row = v;
    }
    if let Some(v) = flag("lastRow") {
        look.last_row = v;
    }
    if let Some(v) = flag("firstColumn") {
        look.first_col = v;
    }
    if let Some(v) = flag("lastColumn") {
        look.last_col = v;
    }
    if let Some(v) = flag("noHBand") {
        look.h_band = !v;
    }
    if let Some(v) = flag("noVBand") {
        look.v_band = !v;
    }
    look
}

/// Collect `w:tc` elements of a row, looking through content controls.
fn row_cells<'n, 'i>(tr: Node<'n, 'i>, out: &mut Vec<Node<'n, 'i>>) {
    for el in elements(tr) {
        match local(el) {
            "tc" => out.push(el),
            "sdt" => {
                if let Some(c) = child(el, "sdtContent") {
                    row_cells(c, out);
                }
            }
            "ins" | "customXml" => row_cells(el, out),
            _ => {}
        }
    }
}

fn table_rows<'n, 'i>(tbl: Node<'n, 'i>, out: &mut Vec<Node<'n, 'i>>) {
    for el in elements(tbl) {
        match local(el) {
            "tr" => out.push(el),
            "sdt" => {
                if let Some(c) = child(el, "sdtContent") {
                    table_rows(c, out);
                }
            }
            "ins" | "customXml" => table_rows(el, out),
            _ => {}
        }
    }
}

impl<'a> Dx<'a> {
    pub(crate) fn build_table(&mut self, ctx: &mut FontCtx, tbl: Node, env: &Env) -> TableBlock {
        let tbl_pr = child(tbl, "tblPr");
        let style: std::rc::Rc<TblStyle> = self.styles.table(tbl_pr.and_then(|p| child(p, "tblStyle")).and_then(|s| attr(s, "val")));
        let look = parse_look(tbl_pr);
        let mut tbl_b: Borders6 = style.tbl_borders;
        merge_b6(&mut tbl_b, &style.whole.borders);
        let mut cell_mar = [0.0, 5.4, 0.0, 5.4];
        for i in 0..4 {
            if let Some(v) = style.cell_mar[i] {
                cell_mar[i] = v;
            }
        }
        let mut jc = style.jc;
        let mut ind = style.ind.unwrap_or(0.0);
        let mut tbl_w: Option<(f32, bool)> = None; // (value, is_percent)
        let mut fixed = false;
        if let Some(p) = tbl_pr {
            if let Some(b) = child(p, "tblBorders") {
                merge_b6(&mut tbl_b, &parse_borders6(b, &self.theme));
            }
            if let Some(m) = child(p, "tblCellMar") {
                for (i, v) in parse_margins(m).iter().enumerate() {
                    if let Some(v) = v {
                        cell_mar[i] = *v;
                    }
                }
            }
            if let Some(j) = child(p, "jc").and_then(|n| attr(n, "val")) {
                jc = Some(match j {
                    "center" => HAlign::Center,
                    "right" | "end" => HAlign::Right,
                    _ => HAlign::Left,
                });
            }
            if let Some(v) = child(p, "tblInd").and_then(|n| attr_f64(n, "w")) {
                ind = twips_to_pt(v);
            }
            if let Some(w) = child(p, "tblW") {
                let raw = attr(w, "w").unwrap_or("0");
                match attr(w, "type") {
                    Some("pct") => {
                        let v = if let Some(p) = raw.strip_suffix('%') { p.parse::<f32>().unwrap_or(100.0) / 100.0 } else { raw.parse::<f32>().unwrap_or(5000.0) / 5000.0 };
                        tbl_w = Some((v, true));
                    }
                    Some("dxa") => {
                        let v = raw.parse::<f32>().unwrap_or(0.0) / 20.0;
                        if v > 0.0 {
                            tbl_w = Some((v, false));
                        }
                    }
                    _ => {}
                }
            }
            fixed = child(p, "tblLayout").and_then(|l| attr(l, "type")) == Some("fixed");
        }

        let mut trs = Vec::new();
        table_rows(tbl, &mut trs);

        // ---- column grid
        let mut grid: Vec<f32> = child(tbl, "tblGrid").map(|g| children(g, "gridCol").map(|c| twips_to_pt(attr_f64(c, "w").unwrap_or(0.0))).collect()).unwrap_or_default();
        let mut row_tcs: Vec<Vec<Node>> = Vec::with_capacity(trs.len());
        let mut max_cols = 0usize;
        for tr in &trs {
            let mut tcs = Vec::new();
            row_cells(*tr, &mut tcs);
            let before = child(*tr, "trPr").and_then(|p| child(p, "gridBefore")).and_then(|g| attr_f64(g, "val")).unwrap_or(0.0) as usize;
            let n: usize = before + tcs.iter().map(|tc| child(*tc, "tcPr").and_then(|p| child(p, "gridSpan")).and_then(|g| attr_f64(g, "val")).unwrap_or(1.0).max(1.0) as usize).sum::<usize>();
            max_cols = max_cols.max(n);
            row_tcs.push(tcs);
        }
        if max_cols == 0 {
            return TableBlock { x_off: 0.0, col_x: vec![0.0], rows: Vec::new(), header_rows: 0, height: 0.0 };
        }
        let avail = (env.width - ind.max(0.0)).max(20.0);
        if grid.len() < max_cols || grid.iter().sum::<f32>() <= 1.0 {
            // No usable grid: take cell widths of the first full row, else equal columns.
            let mut g = vec![0.0f32; max_cols];
            for tcs in &row_tcs {
                let mut c = 0usize;
                for tc in tcs {
                    let pr = child(*tc, "tcPr");
                    let span = pr.and_then(|p| child(p, "gridSpan")).and_then(|g| attr_f64(g, "val")).unwrap_or(1.0).max(1.0) as usize;
                    let w = pr.and_then(|p| child(p, "tcW")).filter(|w| attr(*w, "type") != Some("pct")).and_then(|w| attr_f64(w, "w")).map(twips_to_pt).unwrap_or(0.0);
                    if span == 1 && c < max_cols && g[c] == 0.0 {
                        g[c] = w;
                    }
                    c += span;
                }
            }
            let known: f32 = g.iter().sum();
            let missing = g.iter().filter(|w| **w <= 0.0).count();
            if missing > 0 {
                let each = ((avail - known) / missing as f32).max(avail / max_cols as f32 * 0.5);
                for w in g.iter_mut().filter(|w| **w <= 0.0) {
                    *w = each;
                }
            }
            grid = g;
        }
        grid.truncate(max_cols.max(1));
        for w in grid.iter_mut() {
            *w = w.max(1.0);
        }
        let total: f32 = grid.iter().sum();
        let target = match tbl_w {
            Some((v, true)) => Some(avail * v),
            Some((v, false)) if (v - total).abs() > 2.0 && !fixed && v < total => Some(v),
            _ => None,
        };
        let target = match target {
            Some(t) => Some(t),
            // Auto-fit tables never grow past the text area.
            None if !fixed && total > avail + 1.0 => Some(avail),
            None => None,
        };
        if let Some(t) = target {
            let k = t / total;
            for w in grid.iter_mut() {
                *w *= k;
            }
        }
        let total: f32 = grid.iter().sum();
        let mut col_x = Vec::with_capacity(grid.len() + 1);
        let mut acc = 0.0;
        col_x.push(0.0);
        for w in &grid {
            acc += w;
            col_x.push(acc);
        }
        let ncols = grid.len();
        let x_off = match jc {
            Some(HAlign::Center) => (env.width - total) * 0.5,
            Some(HAlign::Right) => env.width - total,
            // Word aligns the cell *text* with the margin: the table sticks out by the left cell margin.
            _ => ind - if env.depth == 0 { cell_mar[1] } else { 0.0 },
        };

        // ---- rows and cells
        let nrows = trs.len();
        let band_start = if look.first_row { 1 } else { 0 };
        let mut rows: Vec<Row> = Vec::with_capacity(nrows);
        for (r, tr) in trs.iter().enumerate() {
            let tr_pr = child(*tr, "trPr");
            let header = tr_pr.map(|p| super::props::flag(p, "tblHeader")).unwrap_or(false);
            let mut min_h = 0.0f32;
            let mut exact = false;
            if let Some(hn) = tr_pr.and_then(|p| child(p, "trHeight")) {
                min_h = twips_to_pt(attr_f64(hn, "val").unwrap_or(0.0));
                exact = attr(hn, "hRule") == Some("exact");
            }
            let mut c = tr_pr.and_then(|p| child(p, "gridBefore")).and_then(|g| attr_f64(g, "val")).unwrap_or(0.0) as usize;
            let mut row_b = tbl_b;
            if let Some(ex) = child(*tr, "tblPrEx").and_then(|e| child(e, "tblBorders")) {
                merge_b6(&mut row_b, &parse_borders6(ex, &self.theme));
            }
            let mut cells: Vec<Cell> = Vec::with_capacity(row_tcs[r].len());
            let mut row_h = 0.0f32;
            for tc in &row_tcs[r] {
                if c >= ncols {
                    break;
                }
                let tc_pr = child(*tc, "tcPr");
                let span = tc_pr.and_then(|p| child(p, "gridSpan")).and_then(|g| attr_f64(g, "val")).unwrap_or(1.0).max(1.0) as usize;
                let c1 = (c + span).min(ncols);
                let vm = match tc_pr.and_then(|p| child(p, "vMerge")) {
                    Some(v) if attr(v, "val") == Some("restart") => VMerge::Restart,
                    Some(_) => VMerge::Continue,
                    None => VMerge::None,
                };
                // Table-style formatting that applies to this cell (lowest precedence first).
                let mut fmt: TblFmt = TblFmt { rpr: style.whole.rpr, ppr: style.whole.ppr.clone(), shd: style.whole.shd, borders: [Bdr::Unset; 6] };
                let (first_c, last_c) = (c == 0, c1 == ncols);
                let (first_r, last_r) = (r == 0, r + 1 == nrows);
                let mut b = [
                    if first_r { row_b[0] } else { row_b[4] },
                    if first_c { row_b[1] } else { row_b[5] },
                    if last_r { row_b[2] } else { row_b[4] },
                    if last_c { row_b[3] } else { row_b[5] },
                ];
                let col_band = if look.first_col { c.wrapping_sub(1) } else { c };
                let active = |kind: &str| -> bool {
                    match kind {
                        "band1Vert" => look.v_band && !(look.first_col && first_c) && col_band % 2 == 0,
                        "band2Vert" => look.v_band && !(look.first_col && first_c) && col_band % 2 == 1,
                        "band1Horz" => look.h_band && r >= band_start && !(look.last_row && last_r) && (r - band_start) % 2 == 0,
                        "band2Horz" => look.h_band && r >= band_start && !(look.last_row && last_r) && (r - band_start) % 2 == 1,
                        "firstCol" => look.first_col && first_c,
                        "lastCol" => look.last_col && last_c,
                        "firstRow" => look.first_row && first_r,
                        "lastRow" => look.last_row && last_r && nrows > 1,
                        "nwCell" => look.first_row && look.first_col && first_r && first_c,
                        "neCell" => look.first_row && look.last_col && first_r && last_c,
                        "swCell" => look.last_row && look.first_col && last_r && first_c,
                        "seCell" => look.last_row && look.last_col && last_r && last_c,
                        _ => false,
                    }
                };
                for (i, kind) in COND_KINDS.iter().enumerate() {
                    let Some(cf) = &style.cond[i] else { continue };
                    if !active(kind) {
                        continue;
                    }
                    fmt.rpr.merge(&cf.rpr);
                    fmt.ppr.merge(&cf.ppr);
                    if cf.shd.is_some() {
                        fmt.shd = cf.shd;
                    }
                    // Region borders: outer edges of the band apply where the cell touches them, inner ones elsewhere.
                    let row_like = matches!(*kind, "firstRow" | "lastRow" | "band1Horz" | "band2Horz");
                    let col_like = matches!(*kind, "firstCol" | "lastCol" | "band1Vert" | "band2Vert");
                    let cb = &cf.borders;
                    let pick = |outer: Bdr, inner: Bdr, at_edge: bool| if at_edge { outer } else { inner };
                    b[0] = pick(cb[0], cb[4], row_like || first_r || !col_like).or(b[0]);
                    b[2] = pick(cb[2], cb[4], row_like || last_r || !col_like).or(b[2]);
                    b[1] = pick(cb[1], cb[5], col_like || first_c || !row_like).or(b[1]);
                    b[3] = pick(cb[3], cb[5], col_like || last_c || !row_like).or(b[3]);
                }
                let mut fill = fmt.shd.flatten();
                let mut mar = cell_mar;
                let mut valign = VAlign::Top;
                if let Some(p) = tc_pr {
                    if let Some(s) = child(p, "shd") {
                        if let Some(c) = parse_shd(s, &self.theme) {
                            fill = c;
                        }
                    }
                    if let Some(bn) = child(p, "tcBorders") {
                        for e in elements(bn) {
                            let i = match local(e) {
                                "top" => 0,
                                "left" | "start" => 1,
                                "bottom" => 2,
                                "right" | "end" => 3,
                                _ => continue,
                            };
                            b[i] = parse_border(e, &self.theme);
                        }
                    }
                    if let Some(m) = child(p, "tcMar") {
                        for (i, v) in parse_margins(m).iter().enumerate() {
                            if let Some(v) = v {
                                mar[i] = *v;
                            }
                        }
                    }
                    valign = match child(p, "vAlign").and_then(|v| attr(v, "val")) {
                        Some("center") => VAlign::Middle,
                        Some("bottom") => VAlign::Bottom,
                        _ => VAlign::Top,
                    };
                }
                let fill = fill.filter(|c| c.luminance() < 0.9995 || env.fill.is_some());
                let w = col_x[c1] - col_x[c];
                let (blocks, content_h) = if vm == VMerge::Continue || env.depth >= 6 {
                    (Vec::new(), 0.0)
                } else {
                    let sub = Env { rels: env.rels, width: (w - mar[1] - mar[3]).max(8.0), tbl: Some(&fmt), fill: fill.or(env.fill), depth: env.depth + 1 };
                    let blocks = self.build_blocks(ctx, *tc, &sub);
                    let h = blocks_height(&blocks);
                    (blocks, h)
                };
                if vm == VMerge::None {
                    row_h = row_h.max(content_h + mar[0] + mar[2]);
                }
                cells.push(Cell { c0: c, c1, vm, blocks, content_h, fill, b, mar, valign, span_h: 0.0 });
                c = c1;
            }
            let h = if exact && min_h > 0.0 { min_h } else { row_h.max(min_h) };
            rows.push(Row { h, cells, header });
        }

        // ---- vertical merges: copy the restart cell's look to continuation cells, grow rows if needed
        for r in 0..rows.len() {
            for ci in 0..rows[r].cells.len() {
                if rows[r].cells[ci].vm != VMerge::Restart {
                    continue;
                }
                let (c0, fill, b) = (rows[r].cells[ci].c0, rows[r].cells[ci].fill, rows[r].cells[ci].b);
                let mut span = rows[r].h;
                let mut last = r;
                for r2 in r + 1..rows.len() {
                    let Some(cont) = rows[r2].cells.iter_mut().find(|c| c.c0 == c0 && c.vm == VMerge::Continue) else { break };
                    cont.fill = fill;
                    let own_bottom = cont.b[2];
                    cont.b = [Bdr::Nil, b[1], own_bottom, b[3]];
                    span += rows[r2].h;
                    last = r2;
                }
                let cell = &rows[r].cells[ci];
                let need = cell.content_h + cell.mar[0] + cell.mar[2];
                if need > span {
                    rows[last].h += need - span;
                    span = need;
                }
                if last == r {
                    // A lone "restart" is an ordinary cell.
                    rows[r].cells[ci].vm = VMerge::None;
                    if need > rows[r].h {
                        rows[r].h = need;
                    }
                } else {
                    rows[r].cells[ci].span_h = span;
                    // Hide the edge between merged rows.
                    for r2 in r..last {
                        if let Some(c) = rows[r2].cells.iter_mut().find(|c| c.c0 == c0) {
                            c.b[2] = Bdr::Nil;
                        }
                    }
                }
            }
        }
        // Recompute spans after all row growth.
        for r in 0..rows.len() {
            for ci in 0..rows[r].cells.len() {
                if rows[r].cells[ci].vm == VMerge::Restart {
                    let c0 = rows[r].cells[ci].c0;
                    let mut span = rows[r].h;
                    for row in rows.iter().skip(r + 1) {
                        if row.cells.iter().any(|c| c.c0 == c0 && c.vm == VMerge::Continue) {
                            span += row.h;
                        } else {
                            break;
                        }
                    }
                    rows[r].cells[ci].span_h = span;
                }
            }
        }
        for row in rows.iter_mut() {
            if row.h <= 0.0 {
                row.h = 1.0;
            }
        }
        let header_rows = rows.iter().take_while(|r| r.header).count();
        let header_rows = if header_rows == rows.len() { 0 } else { header_rows };
        let height = rows.iter().map(|r| r.h).sum();
        TableBlock { x_off, col_x, rows, header_rows, height }
    }
}

/// Draw row `r` with its top-left corner at (`x`, `y`). `top_edge` / `bottom_edge` tell whether the row
/// is the first / last one of the table fragment on this page. Cell contents are moved out of the table.
pub(crate) fn draw_row(tb: &mut TableBlock, r: usize, x: f32, y: f32, top_edge: bool, bottom_edge: bool, cmds: &mut Vec<Cmd>) {
    let h = tb.rows[r].h;
    // 1. fills and contents
    for ci in 0..tb.rows[r].cells.len() {
        let (x0, x1, vm, fill, span_h) = {
            let c = &tb.rows[r].cells[ci];
            (x + tb.col_x[c.c0], x + tb.col_x[c.c1], c.vm, c.fill, c.span_h)
        };
        match vm {
            VMerge::Continue => {
                // The fill was painted with the restart cell, unless the merge was cut by a page break.
                if top_edge {
                    if let Some(f) = fill {
                        cmds.push(Cmd::Rect { x: x0, y, w: x1 - x0, h, fill: Some(f), stroke: None, radius: 0.0 });
                    }
                }
            }
            _ => {
                let ch = if vm == VMerge::Restart && !bottom_edge { span_h.max(h) } else { h };
                if let Some(f) = fill {
                    cmds.push(Cmd::Rect { x: x0, y, w: x1 - x0, h: ch, fill: Some(f), stroke: None, radius: 0.0 });
                }
                let cell = &mut tb.rows[r].cells[ci];
                let blocks = std::mem::take(&mut cell.blocks);
                if !blocks.is_empty() {
                    let free = ch - cell.mar[0] - cell.mar[2] - cell.content_h;
                    let dy = match cell.valign {
                        VAlign::Top => 0.0,
                        VAlign::Middle => (free * 0.5).max(0.0),
                        VAlign::Bottom => free.max(0.0),
                    };
                    let (cx, cw) = (x0 + cell.mar[1], (x1 - x0 - cell.mar[1] - cell.mar[3]).max(1.0));
                    draw_blocks(blocks, cx, y + cell.mar[0] + dy, cw, cmds);
                }
            }
        }
    }
    // 2. borders (each shared edge is drawn once, with the stronger of the two definitions)
    let ncells = tb.rows[r].cells.len();
    for ci in 0..ncells {
        let c = &tb.rows[r].cells[ci];
        let (x0, x1) = (x + tb.col_x[c.c0], x + tb.col_x[c.c1]);
        if top_edge {
            let b = if c.vm == VMerge::Continue { Bdr::Nil } else { c.b[0] };
            draw_border(cmds, b, x0, y, x1, y);
        } else if r > 0 && !tb.rows[r - 1].cells.iter().any(|a| a.c0 < c.c1 && a.c1 > c.c0) {
            draw_border(cmds, c.b[0], x0, y, x1, y);
        }
        if ci == 0 {
            draw_border(cmds, c.b[1], x0, y, x0, y + h);
        }
        let right = match tb.rows[r].cells.get(ci + 1) {
            Some(n) => c.b[3].stronger(n.b[1]),
            None => c.b[3],
        };
        draw_border(cmds, right, x1, y, x1, y + h);
        // bottom edge, per grid column so differing spans in the next row resolve correctly
        let below_row = if bottom_edge { None } else { tb.rows.get(r + 1) };
        let mut seg_start = c.c0;
        let mut seg_b: Option<Bdr> = None;
        for g in c.c0..=c.c1 {
            let cur = if g < c.c1 {
                Some(match below_row.and_then(|row| row.cells.iter().find(|b| b.c0 <= g && g < b.c1)) {
                    Some(below) if below.vm == VMerge::Continue => Bdr::Nil,
                    Some(below) => c.b[2].stronger(below.b[0]),
                    None => c.b[2],
                })
            } else {
                None
            };
            if cur != seg_b {
                if let Some(b) = seg_b {
                    draw_border(cmds, b, x + tb.col_x[seg_start], y + h, x + tb.col_x[g], y + h);
                }
                seg_start = g;
                seg_b = cur;
            }
        }
    }
}

/// Draw the whole table at a fixed position (nested tables, headers). Returns its height.
pub(crate) fn draw_table(mut tb: TableBlock, x: f32, y: f32, cmds: &mut Vec<Cmd>) -> f32 {
    let mut cy = y;
    let n = tb.rows.len();
    for r in 0..n {
        let tx = x + tb.x_off;
        draw_row(&mut tb, r, tx, cy, r == 0, r + 1 == n, cmds);
        cy += tb.rows[r].h;
    }
    cy - y
}
