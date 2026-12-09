//! DrawingML tables (`a:tbl`) including table styles.

use crate::ir::{Cmd, Color, Stroke, VAlign};
use crate::ooxml::{attr, attr_bool, attr_f64, child, children, elements, emu_to_pt, local};
use crate::text::{layout_paragraph, ParaLayout};

use super::color::{tint, ColorCtx};
use super::shape::{Render, Xf};
use super::style::{Cascade, Levels, RunProps};
use super::text::TextEnv;
use super::N;

/// Formatting of one table-style region (`a:wholeTbl`, `a:firstRow`, ...).
#[derive(Clone, Copy, Default, Debug)]
struct Part {
    /// `Some(None)` = explicit "no fill".
    fill: Option<Option<Color>>,
    text: RunProps,
    /// left, right, top, bottom, insideH, insideV. `Some(None)` = explicit "no line".
    borders: [Option<Option<Stroke>>; 6],
}

#[derive(Clone, Copy, Default, Debug)]
struct TableStyle {
    whole: Part,
    band1h: Part,
    band2h: Part,
    band1v: Part,
    band2v: Part,
    first_row: Part,
    last_row: Part,
    first_col: Part,
    last_col: Part,
}

const L: usize = 0;
const R: usize = 1;
const T: usize = 2;
const B: usize = 3;
const IH: usize = 4;
const IV: usize = 5;

/// Office's built-in "Medium Style 2" family (the default for new tables).
fn medium_style_2(accent: Color, light: Color, dark: Color) -> TableStyle {
    let thin = Some(Some(Stroke::solid(light, 1.0)));
    let thick = Some(Some(Stroke::solid(light, 3.0)));
    let head = Part { fill: Some(Some(accent)), text: RunProps { b: Some(true), color: Some(light), ..Default::default() }, borders: [None; 6] };
    TableStyle {
        whole: Part { fill: Some(Some(tint(accent, 0.2))), text: RunProps { color: Some(dark), ..Default::default() }, borders: [thin; 6] },
        band1h: Part { fill: Some(Some(tint(accent, 0.4))), ..Default::default() },
        band1v: Part { fill: Some(Some(tint(accent, 0.4))), ..Default::default() },
        first_row: Part { borders: [None, None, None, thick, None, None], ..head },
        last_row: Part { borders: [None, None, thick, None, None, None], ..head },
        first_col: head,
        last_col: head,
        ..Default::default()
    }
}

fn builtin_style(id: &str, cc: &ColorCtx) -> TableStyle {
    let light = cc.scheme("lt1").unwrap_or(Color::WHITE);
    let dark = cc.scheme("dk1").unwrap_or(Color::BLACK);
    let accent = |k: &str| cc.scheme(k).unwrap_or(Color::rgb8(0x44, 0x72, 0xC4));
    match id.to_ascii_uppercase().as_str() {
        "{2D5ABB26-0587-4C30-8999-92F81FD0307C}" => TableStyle::default(),
        "{5940675A-B579-460E-94D1-54222C63F5DA}" => {
            let grid = Some(Some(Stroke::solid(dark, 1.0)));
            TableStyle { whole: Part { borders: [grid; 6], ..Default::default() }, ..Default::default() }
        }
        "{21E4AEA4-8DFA-4A89-87EB-49C32662AFE0}" => medium_style_2(accent("accent2"), light, dark),
        "{F5AB1C69-6EDB-4FF4-983F-18BD219EF322}" => medium_style_2(accent("accent3"), light, dark),
        "{00A15C55-8517-42AA-B614-E9B94910E393}" => medium_style_2(accent("accent4"), light, dark),
        "{7DF18680-E054-41AD-8BC1-D1AEF772440D}" => medium_style_2(accent("accent5"), light, dark),
        "{93296810-A885-4BE3-A3E7-6D5BEEA58F35}" => medium_style_2(accent("accent6"), light, dark),
        "{073A0DAA-6AF3-43AB-8588-CEC1D06C72B9}" => medium_style_2(dark, light, dark),
        _ => medium_style_2(accent("accent1"), light, dark),
    }
}

/// Read `a:ln`-like border definition: `Some(None)` = no line.
fn read_ln(ln: N, cc: &ColorCtx, default_w: f32) -> Option<Option<Stroke>> {
    if child(ln, "noFill").is_some() {
        return Some(None);
    }
    let color = elements(ln).find_map(|f| cc.fill_element(f, None))?;
    let w = attr_f64(ln, "w").map(emu_to_pt).unwrap_or(default_w);
    if w <= 0.0 {
        return Some(None);
    }
    Some(Some(Stroke::solid(color, w)))
}

fn parse_part(n: N, cc: &ColorCtx) -> Part {
    let mut p = Part::default();
    if let Some(tx) = child(n, "tcTxStyle") {
        p.text.b = attr(tx, "b").map(|v| v == "on");
        p.text.i = attr(tx, "i").map(|v| v == "on");
        p.text.color = elements(tx).find_map(|c| match local(c) {
            "fontRef" => cc.first_in(Some(c), None),
            _ => cc.node(c, None),
        });
    }
    if let Some(tc) = child(n, "tcStyle") {
        if let Some(bdr) = child(tc, "tcBdr") {
            for side in elements(bdr) {
                let idx = match local(side) {
                    "left" => L,
                    "right" => R,
                    "top" => T,
                    "bottom" => B,
                    "insideH" => IH,
                    "insideV" => IV,
                    _ => continue,
                };
                if let Some(ln) = child(side, "ln") {
                    p.borders[idx] = read_ln(ln, cc, 1.0);
                } else if let Some(r) = child(side, "lnRef") {
                    let w = attr_f64(r, "idx").unwrap_or(1.0) as f32;
                    p.borders[idx] = cc.first_in(Some(r), None).map(|c| Some(Stroke::solid(c, w.clamp(0.5, 3.0))));
                }
            }
        }
        if let Some(f) = child(tc, "fill") {
            p.fill = if child(f, "noFill").is_some() { Some(None) } else { elements(f).find_map(|c| cc.fill_element(c, None)).map(Some) };
        } else if let Some(r) = child(tc, "fillRef") {
            p.fill = cc.first_in(Some(r), None).map(Some);
        }
    }
    p
}

fn parse_style(n: N, cc: &ColorCtx) -> TableStyle {
    let mut s = TableStyle::default();
    for part in elements(n) {
        let slot = match local(part) {
            "wholeTbl" => &mut s.whole,
            "band1H" => &mut s.band1h,
            "band2H" => &mut s.band2h,
            "band1V" => &mut s.band1v,
            "band2V" => &mut s.band2v,
            "firstRow" => &mut s.first_row,
            "lastRow" => &mut s.last_row,
            "firstCol" => &mut s.first_col,
            "lastCol" => &mut s.last_col,
            _ => continue,
        };
        *slot = parse_part(part, cc);
    }
    s
}

struct Cell<'a> {
    node: N<'a>,
    row: usize,
    col: usize,
    span_r: usize,
    span_c: usize,
}

struct CellLayout {
    paras: Vec<(f32, ParaLayout)>,
    text_h: f32,
    margins: [f32; 4],
    valign: VAlign,
    fill: Option<Color>,
    borders: [Option<Stroke>; 4],
}

impl<'r, 'd> Render<'r, 'd> {
    pub(crate) fn table(&mut self, tbl: N, x: f32, y: f32, _w: f32, _h: f32, xf: &Xf) {
        let cc = self.cc();
        // ---- grid
        let cols: Vec<f32> = child(tbl, "tblGrid").map(|g| children(g, "gridCol").map(|c| attr_f64(c, "w").unwrap_or(0.0) as f32 * xf.sx).collect()).unwrap_or_default();
        let rows: Vec<N> = children(tbl, "tr").collect();
        if cols.is_empty() || rows.is_empty() {
            return;
        }
        let (n_rows, n_cols) = (rows.len(), cols.len());
        let mut row_h: Vec<f32> = rows.iter().map(|r| attr_f64(*r, "h").unwrap_or(0.0) as f32 * xf.sy).collect();

        // ---- style
        let pr = child(tbl, "tblPr");
        let flag = |name: &str| pr.and_then(|p| attr_bool(p, name)).unwrap_or(false);
        let (first_row, last_row, first_col, last_col, band_row, band_col) = (flag("firstRow"), flag("lastRow"), flag("firstCol"), flag("lastCol"), flag("bandRow"), flag("bandCol"));
        let style_id = pr.and_then(|p| child(p, "tableStyleId")).and_then(|n| n.text()).or_else(|| pr.and_then(|p| attr(p, "tableStyleId"))).map(|s| s.trim().to_string());
        let style = match &style_id {
            None => TableStyle::default(),
            Some(id) => {
                let defined = self.deck.table_styles.and_then(|d| children(d.root_element(), "tblStyle").find(|s| attr(*s, "styleId").map(|v| v.eq_ignore_ascii_case(id)).unwrap_or(false)));
                match defined {
                    Some(n) => parse_style(n, &cc),
                    None => builtin_style(id, &cc),
                }
            }
        };

        // ---- cells
        let mut cells: Vec<Cell> = Vec::new();
        for (ri, tr) in rows.iter().enumerate() {
            let mut ci = 0usize;
            for tc in children(*tr, "tc") {
                if ci >= n_cols {
                    break;
                }
                let merged = attr_bool(tc, "hMerge").unwrap_or(false) || attr_bool(tc, "vMerge").unwrap_or(false);
                if !merged {
                    let span_c = attr_f64(tc, "gridSpan").map(|v| v as usize).unwrap_or(1).clamp(1, n_cols - ci);
                    let span_r = attr_f64(tc, "rowSpan").map(|v| v as usize).unwrap_or(1).clamp(1, n_rows - ri);
                    cells.push(Cell { node: tc, row: ri, col: ci, span_r, span_c });
                }
                ci += 1;
            }
        }
        let col_x: Vec<f32> = std::iter::once(x)
            .chain(cols.iter().scan(x, |acc, w| {
                *acc += *w;
                Some(*acc)
            }))
            .collect();

        // ---- per-cell formatting + text layout (done once; reused for drawing)
        let st = self.style;
        let default_fg = cc.scheme("tx1").unwrap_or(Color::BLACK);
        let mut layouts: Vec<CellLayout> = Vec::with_capacity(cells.len());
        for cell in &cells {
            let (ri, ci) = (cell.row, cell.col);
            let (r_end, c_end) = (ri + cell.span_r - 1, ci + cell.span_c - 1);
            // Regions that apply to this cell, strongest first.
            let mut parts: Vec<&Part> = Vec::with_capacity(5);
            let is_first_row = first_row && ri == 0;
            let is_last_row = last_row && r_end == n_rows - 1 && n_rows > 1;
            if is_first_row {
                parts.push(&style.first_row);
            }
            if is_last_row {
                parts.push(&style.last_row);
            }
            if first_col && ci == 0 {
                parts.push(&style.first_col);
            }
            if last_col && c_end == n_cols - 1 && n_cols > 1 {
                parts.push(&style.last_col);
            }
            if band_row && !is_first_row && !is_last_row {
                let k = ri - usize::from(first_row);
                parts.push(if k % 2 == 0 { &style.band1h } else { &style.band2h });
            }
            if band_col && !(first_col && ci == 0) {
                let k = ci - usize::from(first_col);
                parts.push(if k % 2 == 0 { &style.band1v } else { &style.band2v });
            }
            parts.push(&style.whole);

            let tc_pr = child(cell.node, "tcPr");
            // fill
            let mut fill: Option<Option<Color>> = None;
            if let Some(p) = tc_pr {
                for f in elements(p) {
                    match local(f) {
                        "noFill" => fill = Some(None),
                        "solidFill" | "gradFill" | "pattFill" => fill = Some(cc.fill_element(f, None)),
                        _ => continue,
                    }
                    break;
                }
            }
            let fill = fill.or_else(|| parts.iter().find_map(|p| p.fill)).flatten();

            // borders: explicit cell lines win, then the table style (outer edge vs inside lines).
            let mut borders: [Option<Stroke>; 4] = [None; 4];
            let edges = [(L, "lnL", ci == 0, IV), (R, "lnR", c_end == n_cols - 1, IV), (T, "lnT", ri == 0, IH), (B, "lnB", r_end == n_rows - 1, IH)];
            for (side, tag, outer, inside) in edges {
                let explicit = tc_pr.and_then(|p| child(p, tag)).and_then(|ln| read_ln(ln, &cc, 1.0));
                borders[side] = match explicit {
                    Some(b) => b,
                    None => parts.iter().find_map(|p| if outer { p.borders[side] } else { p.borders[inside].or(p.borders[side].filter(|_| !std::ptr::eq(*p, &style.whole))) }).flatten(),
                };
            }

            // text
            let mut text = RunProps::default();
            for p in &parts {
                text.fill_from(&p.text);
            }
            let m = |a: &str, d: f32| tc_pr.and_then(|p| attr_f64(p, a)).map(emu_to_pt).unwrap_or(d);
            let margins = [m("marL", 7.2), m("marT", 3.6), m("marR", 7.2), m("marB", 3.6)];
            let valign = match tc_pr.and_then(|p| attr(p, "anchor")) {
                Some("ctr") => VAlign::Middle,
                Some("b") => VAlign::Bottom,
                _ => VAlign::Top,
            };
            let cw = col_x[c_end + 1] - col_x[ci];
            let mut paras: Vec<(f32, ParaLayout)> = Vec::new();
            let mut text_h = 0.0f32;
            if let Some(tx) = child(cell.node, "txBody") {
                let mut sources: Vec<&Levels> = Vec::with_capacity(2);
                if let Some(o) = st.other.as_ref() {
                    sources.push(o);
                }
                if let Some(d) = st.deflt.as_ref() {
                    sources.push(d);
                }
                let mut casc = Cascade::new(sources);
                let env = TextEnv { default_color: text.color.unwrap_or(default_fg), table: text, ln_reduction: 0.0 };
                let (ps, _) = self.paragraphs(tx, &mut casc, &env);
                let inner_w = (cw - margins[0] - margins[2]).max(4.0);
                let last = ps.len().saturating_sub(1);
                for (i, p) in ps.iter().enumerate() {
                    if i > 0 {
                        text_h += p.space_before;
                    }
                    let lay = layout_paragraph(self.ctx, p, inner_w, 1.0, true);
                    let ph = lay.height;
                    paras.push((text_h, lay));
                    text_h += ph;
                    if i < last {
                        text_h += p.space_after;
                    }
                }
            }
            if cell.span_r == 1 {
                row_h[ri] = row_h[ri].max(text_h + margins[1] + margins[3]);
            }
            layouts.push(CellLayout { paras, text_h, margins, valign, fill, borders });
        }
        // Cells spanning several rows may still need more room: grow their last row.
        for (cell, lay) in cells.iter().zip(&layouts) {
            if cell.span_r > 1 {
                let have: f32 = row_h[cell.row..cell.row + cell.span_r].iter().sum();
                let need = lay.text_h + lay.margins[1] + lay.margins[3];
                if need > have {
                    row_h[cell.row + cell.span_r - 1] += need - have;
                }
            }
        }
        let row_y: Vec<f32> = std::iter::once(y)
            .chain(row_h.iter().scan(y, |acc, h| {
                *acc += *h;
                Some(*acc)
            }))
            .collect();

        // ---- draw: fills, then text, then borders on top
        let rect = |c: &Cell| (col_x[c.col], row_y[c.row], col_x[c.col + c.span_c] - col_x[c.col], row_y[c.row + c.span_r] - row_y[c.row]);
        for (cell, lay) in cells.iter().zip(&layouts) {
            if let Some(fill) = lay.fill {
                let (cx, cy, cw, ch) = rect(cell);
                self.cmds.push(Cmd::Rect { x: cx, y: cy, w: cw, h: ch, fill: Some(fill), stroke: None, radius: 0.0 });
            }
        }
        for (cell, lay) in cells.iter().zip(layouts.iter_mut()) {
            let (cx, cy, _, ch) = rect(cell);
            let free = ch - lay.margins[1] - lay.margins[3] - lay.text_h;
            let dy = lay.margins[1]
                + match lay.valign {
                    VAlign::Top => 0.0,
                    VAlign::Middle => free * 0.5,
                    VAlign::Bottom => free,
                };
            for (off, layout) in lay.paras.drain(..) {
                if layout.lines.iter().any(|l| !l.runs.is_empty()) {
                    self.cmds.push(Cmd::LaidText { x: cx + lay.margins[0], y: cy + dy + off, layout: Box::new(layout) });
                }
            }
        }
        for (cell, lay) in cells.iter().zip(&layouts) {
            let (cx, cy, cw, ch) = rect(cell);
            let sides = [(L, cx, cy, cx, cy + ch), (R, cx + cw, cy, cx + cw, cy + ch), (T, cx, cy, cx + cw, cy), (B, cx, cy + ch, cx + cw, cy + ch)];
            for (side, x1, y1, x2, y2) in sides {
                if let Some(stroke) = lay.borders[side] {
                    self.cmds.push(Cmd::Line { x1, y1, x2, y2, stroke });
                }
            }
        }
    }
}
