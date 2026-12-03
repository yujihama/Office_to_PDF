//! Streaming worksheet reader: one linear pass over the sheet XML into compact, sparse storage.

use rustc_hash::FxHashMap;

use super::styles::Styles;
use super::xml::{attr, attr_bool, attr_f, attr_u, attrs, decode_x_escapes, Scanner, Tok};
use crate::formula::{self, Expr, MAX_COL, MAX_ROW};

#[derive(Clone, Debug)]
pub enum Val {
    /// Style-only cell (fill / border but no content).
    None,
    Num(f64),
    /// Index into the shared string table.
    Sst(u32),
    Text(Box<str>),
    Bool(bool),
    Err(Box<str>),
    /// Formula without a cached result: index into [`SheetData::formulas`].
    Formula(u32),
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub col: u32,
    pub style: u32,
    pub val: Val,
}

impl Cell {
    pub fn has_value(&self) -> bool {
        !matches!(self.val, Val::None)
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub r: u32,
    /// Height in points; 0 = not specified.
    pub ht: f32,
    pub hidden: bool,
    start: u32,
    len: u32,
}

/// A formula to evaluate: shared formulas point at the master's expression with an offset.
#[derive(Clone, Debug)]
pub struct Formula {
    /// Index into [`SheetData::exprs`].
    pub expr: u32,
    pub dr: i32,
    pub dc: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct ColDef {
    pub min: u32,
    pub max: u32,
    /// Width in character units (file value); `None` = default width.
    pub width: Option<f32>,
    pub hidden: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub r1: u32,
    pub c1: u32,
    pub r2: u32,
    pub c2: u32,
}

#[derive(Clone, Debug)]
pub struct PageSetup {
    pub paper: u32,
    pub landscape: bool,
    pub scale: Option<f32>,
    pub fit_to_page: bool,
    pub fit_w: u32,
    pub fit_h: u32,
    pub over_then_down: bool,
    pub first_page: Option<u32>,
    /// left, right, top, bottom, header, footer (inches)
    pub margins: [f32; 6],
    pub gridlines: bool,
    pub h_center: bool,
    pub v_center: bool,
    pub header: String,
    pub footer: String,
}

impl Default for PageSetup {
    fn default() -> Self {
        PageSetup {
            paper: 9,
            landscape: false,
            scale: None,
            fit_to_page: false,
            fit_w: 1,
            fit_h: 1,
            over_then_down: false,
            first_page: None,
            margins: [0.7, 0.7, 0.75, 0.75, 0.3, 0.3],
            gridlines: false,
            h_center: false,
            v_center: false,
            header: String::new(),
            footer: String::new(),
        }
    }
}

#[derive(Default)]
pub struct SheetData {
    pub rows: Vec<Row>,
    cells: Vec<Cell>,
    pub formulas: Vec<Formula>,
    /// Parsed formula expressions (`None` = syntax the evaluator does not support).
    pub exprs: Vec<Option<Expr>>,
    pub cols: Vec<ColDef>,
    pub default_col_width: Option<f32>,
    pub base_col_width: f32,
    pub default_row_height: Option<f32>,
    pub merges: Vec<Rect>,
    pub page: PageSetup,
    pub row_breaks: Vec<u32>,
    pub col_breaks: Vec<u32>,
    pub drawing_rid: Option<String>,
    /// Bounding box of cells that have a value or a visible style.
    pub used: Option<Rect>,
    /// `sheetView@rightToLeft`: the sheet is mirrored (column A on the right).
    pub rtl: bool,
    /// Frozen panes: number of rows / columns kept on screen (used as repeated titles by the
    /// automatic page layout when the sheet has no print titles).
    pub frozen_rows: u32,
    pub frozen_cols: u32,
}

impl SheetData {
    #[inline]
    pub fn row_cells(&self, row: &Row) -> &[Cell] {
        &self.cells[row.start as usize..(row.start + row.len) as usize]
    }

    /// Index of the first row with number >= `r`.
    pub fn row_lower_bound(&self, r: u32) -> usize {
        self.rows.partition_point(|x| x.r < r)
    }

    pub fn find_row(&self, r: u32) -> Option<&Row> {
        let i = self.row_lower_bound(r);
        self.rows.get(i).filter(|x| x.r == r)
    }

    pub fn find_cell(&self, r: u32, c: u32) -> Option<&Cell> {
        let cells = self.row_cells(self.find_row(r)?);
        let i = cells.partition_point(|x| x.col < c);
        cells.get(i).filter(|x| x.col == c)
    }
}

/// Parse `A1` style reference bytes -> (row, col), both 1-based.
#[inline]
pub fn parse_ref(s: &str) -> Option<(u32, u32)> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut col: u32 = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'$' {
            i += 1;
            continue;
        }
        let u = c & !0x20;
        if !u.is_ascii_uppercase() {
            break;
        }
        col = col * 26 + (u - b'A' + 1) as u32;
        if col > MAX_COL {
            return None;
        }
        i += 1;
    }
    let mut row: u32 = 0;
    let mut digits = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'$' {
            i += 1;
            continue;
        }
        if !c.is_ascii_digit() {
            return None;
        }
        row = row.checked_mul(10)?.checked_add((c - b'0') as u32)?;
        digits += 1;
        i += 1;
    }
    if col == 0 || digits == 0 || row == 0 || row > MAX_ROW {
        return None;
    }
    Some((row, col))
}

/// Parse `A1:B2` (or a single cell) into a normalised rectangle.
pub fn parse_range(s: &str) -> Option<Rect> {
    let s = s.trim();
    let (a, b) = match s.split_once(':') {
        Some((a, b)) => (a, b),
        None => (s, s),
    };
    let (r1, c1) = parse_ref(a)?;
    let (r2, c2) = parse_ref(b)?;
    Some(Rect { r1: r1.min(r2), c1: c1.min(c2), r2: r1.max(r2), c2: c1.max(c2) })
}

fn iso_date_to_serial(s: &str, date1904: bool) -> Option<f64> {
    // yyyy-mm-dd[Thh:mm:ss]
    let (d, t) = match s.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut p = d.split('-');
    let y: i32 = p.next()?.parse().ok()?;
    let m: u32 = p.next()?.parse().ok()?;
    let day: u32 = p.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    let mut serial = crate::numfmt::ymd_to_serial(y, m, day, date1904) as f64;
    if let Some(t) = t {
        let mut q = t.trim_end_matches('Z').split(':');
        let h: f64 = q.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let mi: f64 = q.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let sec: f64 = q.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        serial += (h * 3600.0 + mi * 60.0 + sec) / 86400.0;
    }
    Some(serial)
}

/// Read the text of an `<is>` / `<si>` rich string up to its end tag: concatenates `<t>` runs,
/// skipping phonetic (furigana) runs.
pub fn read_string_item(sc: &mut Scanner, end: &str) -> String {
    let mut out = String::new();
    loop {
        match sc.next() {
            Tok::Start { name: "t", empty: false, .. } => out.push_str(&sc.text("t")),
            Tok::Start { name: "rPh", empty: false, .. } => sc.skip("rPh"),
            Tok::End { name } if name == end => break,
            Tok::Eof => break,
            _ => {}
        }
    }
    decode_x_escapes(&mut out);
    out
}

/// Parse a worksheet part. Never fails: malformed pieces are skipped.
pub fn parse_sheet(xml: &str, styles: &Styles, date1904: bool) -> SheetData {
    let mut d = SheetData { base_col_width: 8.0, ..Default::default() };
    let mut sc = Scanner::new(xml);
    let mut shared: FxHashMap<u32, (u32, u32, u32)> = FxHashMap::default(); // si -> (expr idx, row, col)
    let (mut min_r, mut min_c, mut max_r, mut max_c) = (u32::MAX, u32::MAX, 0u32, 0u32);
    let mut next_row = 1u32;
    let mut rows_sorted = true;
    let mut seen_view = false;
    let mut in_first_view = false;
    let n_styles = styles.xfs.len() as u32;

    loop {
        match sc.next() {
            Tok::Eof => break,
            Tok::Start { name, attrs: a, empty } => match name {
                "row" => {
                    let mut r = next_row;
                    let mut ht = 0.0f32;
                    let mut hidden = false;
                    for (k, v) in attrs(a) {
                        match k {
                            "r" => r = v.parse().unwrap_or(next_row),
                            "ht" => ht = v.parse().unwrap_or(0.0),
                            "hidden" => hidden = matches!(v, "1" | "true"),
                            _ => {}
                        }
                    }
                    if r == 0 || r > MAX_ROW {
                        if !empty {
                            sc.skip("row");
                        }
                        continue;
                    }
                    if let Some(last) = d.rows.last() {
                        if last.r >= r {
                            rows_sorted = false;
                        }
                    }
                    next_row = r + 1;
                    let start = d.cells.len() as u32;
                    if !empty {
                        parse_row_cells(&mut sc, &mut d, styles, n_styles, r, date1904, &mut shared, (&mut min_r, &mut min_c, &mut max_r, &mut max_c));
                    }
                    let len = d.cells.len() as u32 - start;
                    if len > 0 || ht > 0.0 || hidden {
                        d.rows.push(Row { r, ht: if ht.is_finite() && ht > 0.0 { ht.min(409.5) } else { 0.0 }, hidden, start, len });
                    }
                }
                "sheetFormatPr" => {
                    d.default_row_height = attr_f(a, "defaultRowHeight").map(|v| v as f32).filter(|v| *v > 0.0 && *v < 410.0);
                    d.default_col_width = attr_f(a, "defaultColWidth").map(|v| v as f32).filter(|v| *v > 0.0 && *v < 256.0);
                    if let Some(b) = attr_f(a, "baseColWidth") {
                        if b > 0.0 && b < 256.0 {
                            d.base_col_width = b as f32;
                        }
                    }
                }
                "pageSetUpPr" => d.page.fit_to_page = attr_bool(a, "fitToPage").unwrap_or(false),
                "col" => {
                    let min = attr_u(a, "min").unwrap_or(1).clamp(1, MAX_COL);
                    let max = attr_u(a, "max").unwrap_or(min).clamp(min, MAX_COL);
                    let width = attr_f(a, "width").map(|v| v as f32).filter(|v| *v >= 0.0 && *v <= 255.0);
                    d.cols.push(ColDef { min, max, width, hidden: attr_bool(a, "hidden").unwrap_or(false) });
                }
                "mergeCell" => {
                    if let Some(rc) = attr(a, "ref").and_then(parse_range) {
                        if (rc.r2 > rc.r1 || rc.c2 > rc.c1) && d.merges.len() < 200_000 {
                            d.merges.push(rc);
                        }
                    }
                }
                "printOptions" => {
                    d.page.gridlines = attr_bool(a, "gridLines").unwrap_or(false);
                    d.page.h_center = attr_bool(a, "horizontalCentered").unwrap_or(false);
                    d.page.v_center = attr_bool(a, "verticalCentered").unwrap_or(false);
                }
                "pageMargins" => {
                    for (i, key) in ["left", "right", "top", "bottom", "header", "footer"].iter().enumerate() {
                        if let Some(v) = attr_f(a, key) {
                            if (0.0..=20.0).contains(&v) {
                                d.page.margins[i] = v as f32;
                            }
                        }
                    }
                }
                "pageSetup" => {
                    // The schema default of paperSize is 1 (Letter); without a pageSetup element at all
                    // the A4 default of PageSetup applies.
                    d.page.paper = attr_u(a, "paperSize").unwrap_or(1);
                    d.page.landscape = attr(a, "orientation") == Some("landscape");
                    d.page.scale = attr_f(a, "scale").map(|v| v as f32).filter(|v| (10.0..=400.0).contains(v));
                    d.page.fit_w = attr_u(a, "fitToWidth").unwrap_or(1);
                    d.page.fit_h = attr_u(a, "fitToHeight").unwrap_or(1);
                    d.page.over_then_down = attr(a, "pageOrder") == Some("overThenDown");
                    if attr_bool(a, "useFirstPageNumber").unwrap_or(false) {
                        d.page.first_page = attr_u(a, "firstPageNumber");
                    }
                }
                "oddHeader" if !empty => d.page.header = sc.text("oddHeader"),
                "oddFooter" if !empty => d.page.footer = sc.text("oddFooter"),
                "rowBreaks" if !empty => read_breaks(&mut sc, "rowBreaks", &mut d.row_breaks),
                "colBreaks" if !empty => read_breaks(&mut sc, "colBreaks", &mut d.col_breaks),
                "sheetView" if !seen_view => {
                    seen_view = true;
                    in_first_view = !empty;
                    d.rtl = attr_bool(a, "rightToLeft").unwrap_or(false);
                }
                "pane" if in_first_view => {
                    if matches!(attr(a, "state"), Some("frozen") | Some("frozenSplit")) {
                        d.frozen_rows = attr_f(a, "ySplit").map(|v| v.max(0.0) as u32).unwrap_or(0).min(MAX_ROW);
                        d.frozen_cols = attr_f(a, "xSplit").map(|v| v.max(0.0) as u32).unwrap_or(0).min(MAX_COL);
                    }
                }
                "drawing" => {
                    // r:id — the only attribute whose local name is "id"
                    d.drawing_rid = attr(a, "id").map(|s| s.to_string());
                }
                // Parts that can be large and are irrelevant for printing.
                "conditionalFormatting" | "dataValidations" | "extLst" | "hyperlinks" if !empty => sc.skip(name),
                _ => {}
            },
            Tok::End { name: "sheetView" } => in_first_view = false,
            _ => {}
        }
    }
    if !rows_sorted {
        // Rows are almost always in order; tolerate files where they are not.
        d.rows.sort_by_key(|r| r.r);
        d.rows.dedup_by_key(|r| r.r);
    }
    if max_r > 0 {
        d.used = Some(Rect { r1: min_r, c1: min_c, r2: max_r, c2: max_c });
    }
    d
}

fn read_breaks(sc: &mut Scanner, end: &str, out: &mut Vec<u32>) {
    loop {
        match sc.next() {
            Tok::Start { name: "brk", attrs: a, .. } => {
                if let Some(id) = attr_u(a, "id") {
                    if id > 0 && out.len() < 100_000 {
                        out.push(id);
                    }
                }
            }
            Tok::End { name } if name == end => break,
            Tok::Eof => break,
            _ => {}
        }
    }
    out.sort_unstable();
    out.dedup();
}

#[allow(clippy::too_many_arguments)]
fn parse_row_cells(
    sc: &mut Scanner,
    d: &mut SheetData,
    styles: &Styles,
    n_styles: u32,
    r: u32,
    date1904: bool,
    shared: &mut FxHashMap<u32, (u32, u32, u32)>,
    bounds: (&mut u32, &mut u32, &mut u32, &mut u32),
) {
    let (min_r, min_c, max_r, max_c) = bounds;
    let row_start = d.cells.len();
    let mut next_col = 1u32;
    let mut sorted = true;
    loop {
        let (a, empty) = match sc.next() {
            Tok::Start { name: "c", attrs, empty } => (attrs, empty),
            Tok::End { name: "row" } | Tok::Eof => break,
            Tok::Start { name, empty: false, .. } => {
                sc.skip(name);
                continue;
            }
            _ => continue,
        };
        let mut col = next_col;
        let mut style = 0u32;
        let mut typ = "n";
        for (k, v) in attrs(a) {
            match k {
                "r" => {
                    if let Some((_, c)) = parse_ref(v) {
                        col = c;
                    }
                }
                "s" => style = v.parse().unwrap_or(0),
                "t" => typ = v,
                _ => {}
            }
        }
        next_col = col + 1;
        if style >= n_styles {
            style = 0;
        }
        let mut val = Val::None;
        if !empty {
            let mut v_text: Option<String> = None;
            let mut f_text: Option<String> = None;
            let mut f_shared: Option<u32> = None;
            let mut has_f = false;
            loop {
                match sc.next() {
                    Tok::Start { name: "v", empty: false, .. } => v_text = Some(sc.text("v")),
                    Tok::Start { name: "f", attrs: fa, empty: fe } => {
                        has_f = true;
                        if attr(fa, "t") == Some("shared") {
                            f_shared = attr_u(fa, "si");
                        }
                        if !fe {
                            f_text = Some(sc.text("f"));
                        }
                    }
                    Tok::Start { name: "is", empty: false, .. } => v_text = Some(read_string_item(sc, "is")),
                    Tok::Start { name, empty: false, .. } => sc.skip(name),
                    Tok::End { name: "c" } | Tok::Eof => break,
                    _ => {}
                }
            }
            // Register a shared-formula master even when it has a cached value: dependents may not.
            let mut master: Option<u32> = None;
            if let (Some(t), Some(si)) = (&f_text, f_shared) {
                if !t.trim().is_empty() {
                    let idx = d.exprs.len() as u32;
                    d.exprs.push(formula::parse(t));
                    shared.insert(si, (idx, r, col));
                    master = Some(idx);
                }
            }
            let v_text = v_text.filter(|s| !s.is_empty() || typ == "str" || typ == "inlineStr");
            val = match (v_text, typ) {
                (Some(v), "s") => v.trim().parse::<u32>().map(Val::Sst).unwrap_or(Val::None),
                (Some(mut v), "str") | (Some(mut v), "inlineStr") => {
                    if v.is_empty() && has_f && typ == "str" {
                        // a formula producing "" — keep it as an (empty) text so it blocks overflow
                        Val::Text("".into())
                    } else {
                        if typ == "str" {
                            decode_x_escapes(&mut v);
                        }
                        Val::Text(v.into_boxed_str())
                    }
                }
                (Some(v), "b") => Val::Bool(v.trim() == "1" || v.trim().eq_ignore_ascii_case("true")),
                (Some(v), "e") => Val::Err(v.into_boxed_str()),
                (Some(v), "d") => iso_date_to_serial(v.trim(), date1904).map(Val::Num).unwrap_or(Val::Text(v.into_boxed_str())),
                (Some(v), _) => match v.trim().parse::<f64>() {
                    Ok(n) if n.is_finite() => Val::Num(n),
                    _ => Val::Text(v.into_boxed_str()),
                },
                (None, _) if has_f => {
                    // No cached value: remember the formula for evaluation.
                    let mut resolved: Option<Formula> = None;
                    match (&f_text, f_shared, master) {
                        (_, _, Some(idx)) => resolved = Some(Formula { expr: idx, dr: 0, dc: 0 }),
                        (Some(t), _, None) if !t.trim().is_empty() => {
                            let idx = d.exprs.len() as u32;
                            d.exprs.push(formula::parse(t));
                            resolved = Some(Formula { expr: idx, dr: 0, dc: 0 });
                        }
                        (_, Some(si), None) => {
                            if let Some(&(idx, mr, mc)) = shared.get(&si) {
                                resolved = Some(Formula { expr: idx, dr: r as i32 - mr as i32, dc: col as i32 - mc as i32 });
                            }
                        }
                        _ => {}
                    }
                    match resolved {
                        Some(f) => {
                            d.formulas.push(f);
                            Val::Formula((d.formulas.len() - 1) as u32)
                        }
                        None => Val::None,
                    }
                }
                (None, _) => Val::None,
            };
        }
        let keep = match val {
            Val::None => styles.xfs[style as usize].visible,
            _ => true,
        };
        if !keep || col == 0 || col > MAX_COL {
            continue;
        }
        if let Some(last) = d.cells[row_start..].last() {
            if last.col >= col {
                sorted = false;
            }
        }
        *min_r = (*min_r).min(r);
        *max_r = (*max_r).max(r);
        *min_c = (*min_c).min(col);
        *max_c = (*max_c).max(col);
        d.cells.push(Cell { col, style, val });
    }
    if !sorted {
        let tail = &mut d.cells[row_start..];
        tail.sort_by_key(|c| c.col);
        // keep the first occurrence of a duplicated column
        let mut w = row_start;
        for i in row_start..d.cells.len() {
            if i == row_start || d.cells[i].col != d.cells[w - 1].col {
                d.cells.swap(w, i);
                w += 1;
            }
        }
        d.cells.truncate(w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs() {
        assert_eq!(parse_ref("A1"), Some((1, 1)));
        assert_eq!(parse_ref("$AB$12"), Some((12, 28)));
        assert_eq!(parse_ref("XFD1048576"), Some((1048576, 16384)));
        assert_eq!(parse_ref("XFE1"), None);
        assert_eq!(parse_ref("A0"), None);
        assert_eq!(parse_ref("A"), None);
        assert_eq!(parse_ref("1"), None);
        assert_eq!(parse_ref("A1B"), None);
        assert_eq!(parse_range("B2:A1"), Some(Rect { r1: 1, c1: 1, r2: 2, c2: 2 }));
        assert_eq!(parse_range("C3"), Some(Rect { r1: 3, c1: 3, r2: 3, c2: 3 }));
    }

    #[test]
    fn parses_cells_formulas_and_layout_info() {
        let xml = r#"<worksheet><sheetPr><pageSetUpPr fitToPage="1"/></sheetPr>
          <sheetFormatPr defaultRowHeight="15"/><cols><col min="1" max="2" width="20" customWidth="1"/></cols>
          <sheetData>
            <row r="2" ht="30" customHeight="1"><c r="A2" t="s"><v>0</v></c><c r="B2"><v>1.5</v></c><c r="C2" t="b"><v>1</v></c>
              <c r="D2" t="inlineStr"><is><r><t>a</t></r><r><t>b</t></r><rPh><t>x</t></rPh></is></c><c r="E2" s="0"/></row>
            <row r="3"><c r="A3"><f>A2+1</f></c><c r="B3"><f t="shared" ref="B3:B4" si="0">B2*2</f></c></row>
            <row r="4"><c r="B4"><f t="shared" si="0"/></c><c r="C4"><f>1+1</f><v>2</v></c><c r="D4" t="str"><f>"x"</f><v>x&amp;y</v></c></row>
          </sheetData>
          <mergeCells><mergeCell ref="A1:B1"/></mergeCells>
          <printOptions gridLines="1"/><pageMargins left="1" right="1" top="1" bottom="1" header="0.5" footer="0.5"/>
          <pageSetup paperSize="8" orientation="landscape" fitToHeight="0"/>
          <headerFooter><oddHeader>&amp;C&amp;A</oddHeader></headerFooter>
          <rowBreaks><brk id="3" man="1"/></rowBreaks></worksheet>"#;
        let d = parse_sheet(xml, &Styles::fallback(), false);
        assert_eq!(d.rows.len(), 3);
        assert_eq!(d.rows[0].ht, 30.0);
        let c = d.row_cells(&d.rows[0]);
        assert_eq!(c.len(), 4);
        assert!(matches!(c[0].val, Val::Sst(0)));
        assert!(matches!(c[1].val, Val::Num(v) if v == 1.5));
        assert!(matches!(c[2].val, Val::Bool(true)));
        assert!(matches!(&c[3].val, Val::Text(t) if &**t == "ab"));
        assert_eq!(d.formulas.len(), 3);
        assert_eq!(d.exprs.len(), 2);
        let b4 = d.find_cell(4, 2).unwrap();
        match b4.val {
            Val::Formula(i) => {
                assert_eq!(d.formulas[i as usize].dr, 1);
                assert_eq!(d.formulas[i as usize].expr, 1);
            }
            _ => panic!(),
        }
        assert!(matches!(d.find_cell(4, 3).unwrap().val, Val::Num(v) if v == 2.0));
        assert!(matches!(&d.find_cell(4, 4).unwrap().val, Val::Text(t) if &**t == "x&y"));
        assert_eq!(d.merges.len(), 1);
        assert!(d.page.fit_to_page && d.page.landscape && d.page.gridlines);
        assert_eq!((d.page.paper, d.page.fit_w, d.page.fit_h), (8, 1, 0));
        assert_eq!(d.page.header, "&C&A");
        assert_eq!(d.row_breaks, vec![3]);
        assert_eq!(d.used, Some(Rect { r1: 2, c1: 1, r2: 4, c2: 4 }));
        assert_eq!(d.cols.len(), 1);
    }

    #[test]
    fn garbage_is_tolerated() {
        for xml in ["", "<worksheet>", "<sheetData><row><c><v>", "<row r=\"x\"><c r=\"??\" s=\"999\" t=\"s\"><v>abc</v></c></row>", "<row r=\"99999999\"><c/></row>", "<c r=\"A1\"><v>1</v></c>"] {
            let _ = parse_sheet(xml, &Styles::fallback(), false);
        }
    }
}
