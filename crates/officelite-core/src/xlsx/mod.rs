//! SpreadsheetML (`.xlsx`) -> pages.
//!
//! The goal is to reproduce what Excel / LibreOffice would *print*: paper size, margins,
//! scaling, print areas, repeated title rows, page breaks, headers and footers all come from
//! the file. Worksheets are read with a streaming scanner into sparse storage and rendered
//! sheet by sheet; formulas are evaluated only when the file carries no cached result.

mod drawing;
mod layout;
mod render;
mod sheet;
mod styles;
mod xml;

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;

use rustc_hash::FxHashMap;

use crate::fonts::FontCtx;
use crate::formula::{self, Cells, ErrKind, Value};
use crate::ooxml::{attr, attr_bool, attr_i64, child, children, parse_xml, Rels, Theme};
use crate::zip::Zip;
use crate::{EmitFn, Error, Options, ParseCtl};

use sheet::{parse_range, Cell, Rect, SheetData, Val};
use styles::Styles;
use xml::{Scanner, Tok};

/// Shared string table stored as one buffer plus offsets (no per-string allocation).
#[derive(Default)]
pub(crate) struct Sst {
    buf: String,
    offs: Vec<u32>,
}

impl Sst {
    fn parse(xml: &str) -> Sst {
        let mut sst = Sst { buf: String::with_capacity(xml.len() / 3), offs: vec![0] };
        let mut sc = Scanner::new(xml);
        loop {
            match sc.next() {
                Tok::Start { name: "si", empty, .. } => {
                    if !empty {
                        let s = sheet::read_string_item(&mut sc, "si");
                        sst.buf.push_str(&s);
                    }
                    if sst.buf.len() > u32::MAX as usize - 16 {
                        break;
                    }
                    sst.offs.push(sst.buf.len() as u32);
                }
                Tok::Eof => break,
                _ => {}
            }
        }
        sst
    }

    pub(crate) fn get(&self, i: u32) -> &str {
        let i = i as usize;
        if i + 1 < self.offs.len() {
            &self.buf[self.offs[i] as usize..self.offs[i + 1] as usize]
        } else {
            ""
        }
    }
}

pub(crate) struct SheetInfo {
    pub name: String,
    pub path: String,
    pub visible: bool,
    pub print_areas: Vec<Rect>,
    pub title_rows: Option<(u32, u32)>,
    pub title_cols: Option<(u32, u32)>,
}

/// Total evaluation "stack units" allowed at once (bounds native stack use, see `Cells::enter`).
const STACK_BUDGET: u32 = 1200;
const FORMULA_COST: u32 = 8;

pub(crate) struct Wb<'a> {
    zip: &'a Zip<'a>,
    pub sheets: Vec<SheetInfo>,
    by_name: FxHashMap<String, u32>,
    data: RefCell<Vec<Option<Rc<SheetData>>>>,
    pub sst: Sst,
    pub styles: Styles,
    pub theme: Theme,
    pub date1904: bool,
    /// Evaluated formula results, one map per sheet.
    memo: RefCell<Vec<FxHashMap<(u32, u32), Value>>>,
    stack: RefCell<Vec<(u32, u32, u32)>>,
    units: StdCell<u32>,
    overflow: StdCell<Option<(u32, u32, u32)>>,
}

impl<'a> Wb<'a> {
    /// Parsed data of a sheet (loaded on first use and kept until [`Wb::release`]).
    pub fn sheet_data(&self, idx: u32) -> Rc<SheetData> {
        if let Some(Some(d)) = self.data.borrow().get(idx as usize) {
            return d.clone();
        }
        let info = &self.sheets[idx as usize];
        let d = Rc::new(match self.zip.read_text(&info.path) {
            Some(text) => sheet::parse_sheet(&text, &self.styles, self.date1904),
            None => SheetData::default(),
        });
        self.data.borrow_mut()[idx as usize] = Some(d.clone());
        d
    }

    /// Drop a sheet's cells (it is re-read if a later formula still needs it).
    pub fn release(&self, idx: u32) {
        self.data.borrow_mut()[idx as usize] = None;
        self.memo.borrow_mut()[idx as usize] = FxHashMap::default();
    }

    pub(crate) fn view(&self, cur: u32) -> View<'_, 'a> {
        View { wb: self, cur }
    }

    pub fn zip(&self) -> &Zip<'a> {
        self.zip
    }

    fn sheet_index(&self, cur: u32, name: Option<&str>) -> Option<u32> {
        match name {
            None => Some(cur),
            Some(n) => self.by_name.get(&n.to_lowercase()).copied(),
        }
    }

    /// Current value of a cell (formulas evaluated on demand).
    pub fn cell_value(&self, si: u32, r: u32, cell: &Cell, data: &SheetData) -> Value {
        match &cell.val {
            Val::None => Value::Empty,
            Val::Num(n) => Value::Num(*n),
            Val::Sst(i) => Value::Str(self.sst.get(*i).to_string()),
            Val::Text(t) => Value::Str(t.to_string()),
            Val::Bool(b) => Value::Bool(*b),
            Val::Err(e) => Value::Err(ErrKind::parse(e).unwrap_or(ErrKind::Value)),
            Val::Formula(fi) => self.formula_value(si, r, cell.col, *fi, data),
        }
    }

    fn value_at(&self, si: u32, r: u32, c: u32) -> Value {
        let data = self.sheet_data(si);
        match data.find_cell(r, c) {
            Some(cell) => self.cell_value(si, r, cell, &data),
            None => Value::Empty,
        }
    }

    fn formula_value(&self, si: u32, r: u32, c: u32, fi: u32, data: &SheetData) -> Value {
        let key = (si, r, c);
        if let Some(v) = self.memo.borrow()[si as usize].get(&(r, c)) {
            return v.clone();
        }
        if self.stack.borrow().contains(&key) {
            // circular reference: Excel shows 0
            return Value::Num(0.0);
        }
        if self.units.get() + FORMULA_COST > STACK_BUDGET {
            if self.overflow.get().is_none() {
                self.overflow.set(Some(key));
            }
            return Value::Err(ErrKind::Ref);
        }
        let Some(f) = data.formulas.get(fi as usize) else { return Value::Empty };
        self.stack.borrow_mut().push(key);
        self.units.set(self.units.get() + FORMULA_COST);
        let v = match data.exprs.get(f.expr as usize).and_then(|e| e.as_ref()) {
            Some(e) => formula::eval(e, &View { wb: self, cur: si }, f.dr, f.dc),
            None => Value::Err(ErrKind::Name),
        };
        self.units.set(self.units.get() - FORMULA_COST);
        self.stack.borrow_mut().pop();
        // Results computed while the budget was exhausted somewhere below are not trustworthy.
        if self.overflow.get().is_none() {
            self.memo.borrow_mut()[si as usize].insert((r, c), v.clone());
        }
        v
    }

    /// Evaluate a formula cell from the top level. Dependency chains deeper than the stack budget
    /// are resolved iteratively: the deepest unresolved cell is evaluated first, then we retry.
    pub fn eval_cell(&self, si: u32, r: u32, cell: &Cell, data: &SheetData) -> Value {
        let Val::Formula(_) = cell.val else { return self.cell_value(si, r, cell, data) };
        let key = (si, r, cell.col);
        let mut pending: Vec<(u32, u32, u32)> = Vec::new();
        let mut guard = 0u32;
        loop {
            let target = *pending.last().unwrap_or(&key);
            let v = if target == key {
                self.cell_value(si, r, cell, data)
            } else {
                self.value_at(target.0, target.1, target.2)
            };
            guard += 1;
            match self.overflow.take() {
                None => {
                    if pending.pop().is_none() {
                        return v;
                    }
                }
                Some(deeper) => {
                    if deeper == target || guard > 2_000_000 {
                        // A single formula that cannot be evaluated within the budget.
                        self.memo.borrow_mut()[target.0 as usize].insert((target.1, target.2), Value::Err(ErrKind::Value));
                        if pending.pop().is_none() {
                            return Value::Err(ErrKind::Value);
                        }
                    } else {
                        pending.push(deeper);
                    }
                }
            }
        }
    }
}

pub(crate) struct View<'w, 'a> {
    wb: &'w Wb<'a>,
    cur: u32,
}

impl<'w, 'a> Cells for View<'w, 'a> {
    fn cell(&self, sheet: Option<&str>, row: u32, col: u32) -> Value {
        match self.wb.sheet_index(self.cur, sheet) {
            Some(si) => self.wb.value_at(si, row, col),
            None => Value::Err(ErrKind::Ref),
        }
    }

    fn visit(&self, sheet: Option<&str>, r1: u32, c1: u32, r2: u32, c2: u32, f: &mut dyn FnMut(u32, u32, Value)) {
        let Some(si) = self.wb.sheet_index(self.cur, sheet) else {
            f(r1, c1, Value::Err(ErrKind::Ref));
            return;
        };
        let data = self.wb.sheet_data(si);
        let lo = data.row_lower_bound(r1);
        for row in &data.rows[lo..] {
            if row.r > r2 {
                break;
            }
            let cells = data.row_cells(row);
            let start = cells.partition_point(|c| c.col < c1);
            for cell in &cells[start..] {
                if cell.col > c2 {
                    break;
                }
                let v = self.wb.cell_value(si, row.r, cell, &data);
                if v != Value::Empty {
                    f(row.r, cell.col, v);
                }
            }
        }
    }

    fn date1904(&self) -> bool {
        self.wb.date1904
    }

    fn enter(&self, cost: u32) -> bool {
        let u = self.wb.units.get() + cost;
        if u > STACK_BUDGET {
            if self.wb.overflow.get().is_none() {
                self.wb.overflow.set(self.wb.stack.borrow().last().copied());
            }
            return false;
        }
        self.wb.units.set(u);
        true
    }

    fn leave(&self, cost: u32) {
        self.wb.units.set(self.wb.units.get().saturating_sub(cost));
    }
}

/// Split a defined-name value like `Sheet1!$A$1:$B$2,'My, Sheet'!$D$1:$E$5` at top-level commas
/// and strip the sheet prefixes.
fn split_defined_name(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in text.chars() {
        match ch {
            '\'' => {
                in_quote = !in_quote;
                cur.push(ch);
            }
            ',' if !in_quote => out.push(std::mem::take(&mut cur)),
            _ => cur.push(ch),
        }
    }
    out.push(cur);
    out.into_iter()
        .map(|part| {
            let p = part.trim();
            let p = match p.rfind('!') {
                Some(i) => &p[i + 1..],
                None => p,
            };
            p.replace('$', "")
        })
        .filter(|p| !p.is_empty())
        .collect()
}

pub fn convert(zip: &Zip, ctx: &mut FontCtx, opts: &Options, ctl: &ParseCtl, emit: &mut EmitFn) -> Result<(), Error> {
    let wb = open(zip, ctx)?;
    render::render_workbook(&wb, ctx, opts, ctl, emit);
    Ok(())
}

/// How each sheet would be laid out with `opts` (sheet names, patterns, page ranges).
pub fn describe(zip: &Zip, ctx: &mut FontCtx, opts: &Options) -> Result<Vec<crate::sheet_rules::SheetReport>, Error> {
    let wb = open(zip, ctx)?;
    Ok(render::describe_workbook(&wb, ctx, opts))
}

fn open<'z>(zip: &'z Zip<'z>, ctx: &mut FontCtx) -> Result<Wb<'z>, Error> {
    let root_rels = Rels::load(zip, "");
    let wb_path = root_rels.first_of_type("/officeDocument").map(|s| s.to_string()).unwrap_or_else(|| "xl/workbook.xml".to_string());
    let wb_xml = zip.read_text(&wb_path).ok_or_else(|| Error::Malformed("workbook part is missing".into()))?;
    let doc = parse_xml(&wb_xml).ok_or_else(|| Error::Malformed("workbook.xml is not valid XML".into()))?;
    let root = doc.root_element();
    let rels = Rels::load(zip, &wb_path);

    let date1904 = child(root, "workbookPr").and_then(|n| attr_bool(n, "date1904")).unwrap_or(false);
    let mut sheets: Vec<SheetInfo> = Vec::new();
    // workbook order index (as used by localSheetId) -> index into `sheets`
    let mut order: Vec<Option<usize>> = Vec::new();
    if let Some(sh) = child(root, "sheets") {
        for s in children(sh, "sheet") {
            let rel = attr(s, "id").and_then(|id| rels.get(id));
            let is_worksheet = rel.map(|r| !r.external && r.rel_type.ends_with("/worksheet")).unwrap_or(false);
            match rel {
                Some(r) if is_worksheet && zip.contains(&r.target) => {
                    order.push(Some(sheets.len()));
                    sheets.push(SheetInfo {
                        name: attr(s, "name").unwrap_or("").to_string(),
                        path: r.target.clone(),
                        visible: !matches!(attr(s, "state"), Some("hidden") | Some("veryHidden")),
                        print_areas: Vec::new(),
                        title_rows: None,
                        title_cols: None,
                    });
                }
                _ => order.push(None),
            }
            if sheets.len() >= 4096 {
                break;
            }
        }
    }
    if let Some(dn) = child(root, "definedNames") {
        for n in children(dn, "definedName") {
            let name = attr(n, "name").unwrap_or("");
            let Some(local) = attr_i64(n, "localSheetId") else { continue };
            let Some(Some(si)) = order.get(local as usize).copied() else { continue };
            let text = n.text().unwrap_or("");
            if name.eq_ignore_ascii_case("_xlnm.Print_Area") {
                sheets[si].print_areas = split_defined_name(text).iter().filter_map(|p| parse_range(p)).collect();
            } else if name.eq_ignore_ascii_case("_xlnm.Print_Titles") {
                for part in split_defined_name(text) {
                    let Some((a, b)) = part.split_once(':') else { continue };
                    if let (Ok(r1), Ok(r2)) = (a.parse::<u32>(), b.parse::<u32>()) {
                        if r1 >= 1 && r2 >= r1 {
                            sheets[si].title_rows = Some((r1, r2.min(formula::MAX_ROW)));
                        }
                    } else if let (Some(c1), Some(c2)) = (formula::col_index(a), formula::col_index(b)) {
                        sheets[si].title_cols = Some((c1.min(c2), c1.max(c2)));
                    }
                }
            }
        }
    }

    let theme = match rels.first_of_type("/theme").map(|s| s.to_string()).or_else(|| zip.contains("xl/theme/theme1.xml").then(|| "xl/theme/theme1.xml".to_string())) {
        Some(p) => zip.read_text(&p).map(|t| Theme::parse(&t)).unwrap_or_default(),
        None => Theme::default(),
    };
    let styles_path = rels.first_of_type("/styles").map(|s| s.to_string()).unwrap_or_else(|| "xl/styles.xml".to_string());
    let styles = match zip.read_text(&styles_path) {
        Some(t) => Styles::parse(&t, &theme, ctx),
        None => Styles::fallback(),
    };
    let sst_path = rels.first_of_type("/sharedStrings").map(|s| s.to_string()).unwrap_or_else(|| "xl/sharedStrings.xml".to_string());
    let sst = zip.read_text(&sst_path).map(|t| Sst::parse(&t)).unwrap_or_default();

    let by_name = sheets.iter().enumerate().map(|(i, s)| (s.name.to_lowercase(), i as u32)).collect();
    let n = sheets.len();
    let wb = Wb {
        zip,
        sheets,
        by_name,
        data: RefCell::new(vec![None; n]),
        sst,
        styles,
        theme,
        date1904,
        memo: RefCell::new(vec![FxHashMap::default(); n]),
        stack: RefCell::new(Vec::new()),
        units: StdCell::new(0),
        overflow: StdCell::new(None),
    };
    Ok(wb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defined_names() {
        assert_eq!(split_defined_name("Sheet1!$A$1:$F$20"), vec!["A1:F20"]);
        assert_eq!(split_defined_name("'My, Sheet'!$A$1:$B$2,'My, Sheet'!$D$1:$E$5"), vec!["A1:B2", "D1:E5"]);
        assert_eq!(split_defined_name("Sheet1!$A:$B,Sheet1!$1:$2"), vec!["A:B", "1:2"]);
    }

    #[test]
    fn shared_strings() {
        let s = Sst::parse("<sst><si><t>a&amp;b</t></si><si/><si><r><t>x</t></r><r><t xml:space=\"preserve\"> y</t></r><rPh><t>z</t></rPh></si></sst>");
        assert_eq!(s.get(0), "a&b");
        assert_eq!(s.get(1), "");
        assert_eq!(s.get(2), "x y");
        assert_eq!(s.get(3), "");
    }
}
