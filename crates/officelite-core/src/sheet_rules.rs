//! Per-sheet layout settings for spreadsheets.
//!
//! A rule names a sheet (by name, by tab position `#2`, or `*` for every sheet) and the settings
//! to use for it. Rules are written as text so they can come from a command line, a config file
//! or a web form:
//!
//! ```text
//! 一覧:layout=rows,repeat-rows=1:2
//! #3:layout=flow,overlap=15%
//! *:min-font=8
//! 集計:range=A1:K60,layout=one-page
//! 作業用:skip
//! ```
//!
//! Sheet names cannot contain `:` in Excel, so the first `:` always separates the sheet from its
//! settings. Matching rules are applied in the order given; later ones override earlier ones.

use crate::formula::{col_index, MAX_COL, MAX_ROW};
use crate::SheetLayout;

/// A cell range, 1-based and inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellRange {
    pub r1: u32,
    pub c1: u32,
    pub r2: u32,
    pub c2: u32,
}

impl CellRange {
    /// Parse `A1:K300`, `B2`, whole columns `A:K` or whole rows `3:50` (`$` signs are ignored).
    pub fn parse(s: &str) -> Option<CellRange> {
        let s: String = s.trim().chars().filter(|c| *c != '$').collect();
        let (a, b) = s.split_once(':').unwrap_or((&s, &s));
        let (ra, ca) = split_ref(a)?;
        let (rb, cb) = split_ref(b)?;
        let (r1, r2) = match (ra, rb) {
            (Some(x), Some(y)) => (x.min(y), x.max(y)),
            (None, None) => (1, MAX_ROW),
            _ => return None,
        };
        let (c1, c2) = match (ca, cb) {
            (Some(x), Some(y)) => (x.min(y), x.max(y)),
            (None, None) => (1, MAX_COL),
            _ => return None,
        };
        Some(CellRange { r1, c1, r2, c2 })
    }

    /// `A1:K40` style text.
    pub fn to_a1(&self) -> String {
        format!("{}{}:{}{}", col_letters(self.c1), self.r1, col_letters(self.c2), self.r2)
    }
}

/// `A1` / `A` / `1` -> (row, column), each optional.
fn split_ref(s: &str) -> Option<(Option<u32>, Option<u32>)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let split = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
    let (letters, digits) = s.split_at(split);
    let col = if letters.is_empty() { None } else { Some(col_index(letters)?) };
    let row = if digits.is_empty() {
        None
    } else {
        let r: u32 = digits.parse().ok()?;
        if r == 0 || r > MAX_ROW {
            return None;
        }
        Some(r)
    };
    Some((row, col))
}

/// 1-based column index -> letters (`1` -> `A`, `27` -> `AA`).
pub fn col_letters(mut c: u32) -> String {
    let mut out = Vec::new();
    while c > 0 {
        let m = (c - 1) % 26;
        out.push(b'A' + m as u8);
        c = (c - 1) / 26;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Which sheets a rule applies to.
#[derive(Clone, Debug, PartialEq)]
pub enum SheetSelector {
    /// Every sheet (`*`).
    All,
    /// Tab position, 1-based, counting hidden sheets too (`#2`).
    Index(u32),
    /// Sheet name (exact, or ignoring case and surrounding spaces).
    Name(String),
}

impl SheetSelector {
    pub fn matches(&self, index: u32, name: &str) -> bool {
        match self {
            SheetSelector::All => true,
            SheetSelector::Index(i) => *i == index,
            SheetSelector::Name(n) => n == name || n.trim().to_lowercase() == name.trim().to_lowercase(),
        }
    }
}

/// Settings for one sheet. `None` fields keep the value from the global options or earlier rules.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SheetSettings {
    pub layout: Option<SheetLayout>,
    /// Smallest acceptable text size in points (automatic layouts).
    pub min_font: Option<f32>,
    /// The part of the sheet to output; replaces the print area / detected content.
    pub range: Option<CellRange>,
    /// Rows repeated at the top of every page: `Some(None)` turns repetition off.
    pub repeat_rows: Option<Option<(u32, u32)>>,
    /// Columns repeated at the left of every page: `Some(None)` turns repetition off.
    pub repeat_cols: Option<Option<(u32, u32)>>,
    /// How much neighbouring pages overlap, as a fraction of the page (0 to 0.5).
    pub overlap: Option<f32>,
    /// Leave the sheet out of the output.
    pub skip: Option<bool>,
}

impl SheetSettings {
    /// Copy the fields that `other` sets.
    pub fn merge(&mut self, other: &SheetSettings) {
        macro_rules! take {
            ($($f:ident),*) => { $( if other.$f.is_some() { self.$f = other.$f.clone(); } )* };
        }
        take!(layout, min_font, range, repeat_rows, repeat_cols, overlap, skip);
    }
}

/// A sheet selector with its settings.
#[derive(Clone, Debug, PartialEq)]
pub struct SheetRule {
    pub sheet: SheetSelector,
    pub settings: SheetSettings,
}

impl SheetRule {
    /// Parse `sheet:key=value,key=value`. See the module documentation for the syntax.
    ///
    /// Keys: `layout` (print / auto / one-page / content / rows / columns / flow / skip),
    /// `min-font` (points), `range` (`A1:K300`, `A:K`, `3:50`), `repeat-rows` (`1:2`, `none`),
    /// `repeat-cols` (`A:B`, `none`), `overlap` (`10%`), `skip`.
    pub fn parse(spec: &str) -> Result<SheetRule, String> {
        let spec = spec.trim();
        let (sheet, rest) = spec.split_once(':').ok_or_else(|| format!("'{}': expected <sheet>:<settings>, e.g. Sheet1:layout=rows", spec))?;
        let sheet = sheet.trim();
        let selector = if sheet == "*" {
            SheetSelector::All
        } else if let Some(n) = sheet.strip_prefix('#').and_then(|n| n.trim().parse::<u32>().ok()).filter(|n| *n >= 1) {
            SheetSelector::Index(n)
        } else if sheet.is_empty() {
            return Err(format!("'{}': the sheet name is empty", spec));
        } else {
            SheetSelector::Name(sheet.to_string())
        };
        let mut st = SheetSettings::default();
        for item in rest.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let (key, value) = item.split_once('=').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((item, ""));
            let key = key.to_ascii_lowercase().replace('_', "-");
            let bad = || format!("'{}': invalid value for {}: '{}'", spec, key, value);
            match key.as_str() {
                "layout" | "pattern" => {
                    if value.eq_ignore_ascii_case("skip") {
                        st.skip = Some(true);
                    } else {
                        st.layout = Some(SheetLayout::parse(value).ok_or_else(|| format!("'{}': unknown layout '{}' (print, auto, one-page, content, rows, columns, flow, skip)", spec, value))?);
                    }
                }
                "min-font" => {
                    let v: f32 = value.parse().map_err(|_| bad())?;
                    if !(v > 0.0 && v <= 100.0) {
                        return Err(bad());
                    }
                    st.min_font = Some(v);
                }
                "range" | "area" => st.range = Some(CellRange::parse(value).ok_or_else(bad)?),
                "repeat-rows" | "title-rows" => {
                    st.repeat_rows = Some(if is_none(value) {
                        None
                    } else {
                        let r = CellRange::parse(value).filter(|r| r.c1 == 1 && r.c2 == MAX_COL).ok_or_else(bad)?;
                        Some((r.r1, r.r2))
                    })
                }
                "repeat-cols" | "repeat-columns" | "title-cols" => {
                    st.repeat_cols = Some(if is_none(value) {
                        None
                    } else {
                        let r = CellRange::parse(value).filter(|r| r.r1 == 1 && r.r2 == MAX_ROW).ok_or_else(bad)?;
                        Some((r.c1, r.c2))
                    })
                }
                "overlap" => {
                    let v = match value.strip_suffix('%') {
                        Some(p) => p.trim().parse::<f32>().map(|p| p / 100.0),
                        None => value.parse::<f32>().map(|v| if v >= 1.0 { v / 100.0 } else { v }),
                    }
                    .map_err(|_| bad())?;
                    if !(0.0..=0.5).contains(&v) {
                        return Err(format!("'{}': overlap must be between 0% and 50%", spec));
                    }
                    st.overlap = Some(v);
                }
                "skip" => st.skip = Some(value.is_empty() || matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "on")),
                _ => return Err(format!("'{}': unknown setting '{}' (layout, min-font, range, repeat-rows, repeat-cols, overlap, skip)", spec, key)),
            }
        }
        Ok(SheetRule { sheet: selector, settings: st })
    }

    /// Parse several rules, one per line (blank lines and lines starting with `//` are ignored).
    pub fn parse_lines(text: &str) -> Result<Vec<SheetRule>, String> {
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("//")).map(SheetRule::parse).collect()
    }
}

fn is_none(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "none" | "off" | "no" | "false" | "")
}

/// Settings for sheet number `index` (1-based) called `name`: every matching rule, in order.
pub fn settings_for(rules: &[SheetRule], index: u32, name: &str) -> SheetSettings {
    let mut s = SheetSettings::default();
    for r in rules {
        if r.sheet.matches(index, name) {
            s.merge(&r.settings);
        }
    }
    s
}

/// How one sheet was laid out (see [`crate::Converter::describe_sheets`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SheetReport {
    /// Tab position, 1-based (hidden sheets count).
    pub index: u32,
    pub name: String,
    pub hidden: bool,
    /// The layout that was asked for (after per-sheet rules).
    pub layout: SheetLayout,
    /// What was actually done: `print`, `one-page`, `content`, `rows` (split by rows),
    /// `columns` (split by columns), `grid` (split both ways), `flow` (diagram tiles), `skipped`
    /// or `empty`.
    pub pattern: &'static str,
    pub repeat_rows: Option<(u32, u32)>,
    pub repeat_cols: Option<(u32, u32)>,
    /// One entry per output page.
    pub pages: Vec<PageReport>,
    /// Pages whose new part (what the previous page of the same band did not show) is narrower
    /// than [`THIN_FILL`] of the usable page width, in bands split into several pages.
    pub thin_pages: usize,
    /// Smallest typical text size on the pages after zooming, in points (automatic layouts).
    pub text_pt: Option<f32>,
}

/// A page whose new part is narrower than this share of the usable width counts as thin.
pub const THIN_FILL: f32 = 0.35;

/// One output page of a sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct PageReport {
    /// Page number in the output, 1-based.
    pub page: usize,
    /// Cells on the page (excluding repeated headings).
    pub range: CellRange,
    /// Width of the new part of the page as a share of the usable page width.
    pub fill: f32,
    /// Zoom of the page.
    pub scale: f32,
    /// The page counts as thin (see [`SheetReport::thin_pages`]).
    pub thin: bool,
}

fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The reports as a JSON array (no external dependencies).
pub fn reports_to_json(reports: &[SheetReport]) -> String {
    let mut o = String::from("[");
    for (i, r) in reports.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o.push_str(&format!("{{\"index\":{},\"name\":", r.index));
        json_str(&r.name, &mut o);
        o.push_str(&format!(",\"hidden\":{},\"layout\":\"{}\",\"pattern\":\"{}\"", r.hidden, r.layout.as_str(), r.pattern));
        let rows = r.repeat_rows.map(|t| format!("\"{}:{}\"", t.0, t.1)).unwrap_or_else(|| "null".into());
        let cols = r.repeat_cols.map(|t| format!("\"{}:{}\"", col_letters(t.0), col_letters(t.1))).unwrap_or_else(|| "null".into());
        let text = r.text_pt.map(|t| format!("{:.1}", t)).unwrap_or_else(|| "null".into());
        o.push_str(&format!(",\"repeat_rows\":{},\"repeat_cols\":{},\"thin_pages\":{},\"text_pt\":{},\"pages\":[", rows, cols, r.thin_pages, text));
        for (j, pg) in r.pages.iter().enumerate() {
            if j > 0 {
                o.push(',');
            }
            o.push_str(&format!("{{\"page\":{},\"range\":\"{}\",\"fill\":{:.2},\"scale\":{:.2},\"thin\":{}}}", pg.page, pg.range.to_a1(), pg.fill, pg.scale, pg.thin));
        }
        o.push_str("]}");
    }
    o.push(']');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(CellRange::parse("A1:K300"), Some(CellRange { r1: 1, c1: 1, r2: 300, c2: 11 }));
        assert_eq!(CellRange::parse("$K$300:$A$1"), Some(CellRange { r1: 1, c1: 1, r2: 300, c2: 11 }));
        assert_eq!(CellRange::parse("B:D").map(|r| (r.c1, r.c2, r.r1, r.r2)), Some((2, 4, 1, MAX_ROW)));
        assert_eq!(CellRange::parse("3:5").map(|r| (r.r1, r.r2, r.c1, r.c2)), Some((3, 5, 1, MAX_COL)));
        assert_eq!(CellRange::parse("C7"), Some(CellRange { r1: 7, c1: 3, r2: 7, c2: 3 }));
        assert_eq!(CellRange::parse("A1:B"), None);
        assert_eq!(CellRange::parse(""), None);
        assert_eq!(CellRange::parse("A0"), None);
        assert_eq!(CellRange { r1: 1, c1: 27, r2: 9, c2: 703 }.to_a1(), "AA1:AAA9");
    }

    #[test]
    fn rules() {
        let r = SheetRule::parse("一覧:layout=rows, repeat-rows=1:2, min-font=8").unwrap();
        assert_eq!(r.sheet, SheetSelector::Name("一覧".into()));
        assert_eq!(r.settings.layout, Some(SheetLayout::Rows));
        assert_eq!(r.settings.repeat_rows, Some(Some((1, 2))));
        assert_eq!(r.settings.min_font, Some(8.0));
        let r = SheetRule::parse("#3:layout=flow,overlap=15%").unwrap();
        assert_eq!(r.sheet, SheetSelector::Index(3));
        assert!((r.settings.overlap.unwrap() - 0.15).abs() < 1e-6);
        let r = SheetRule::parse("*:repeat-cols=A:B,range=A1:K60").unwrap();
        assert_eq!(r.settings.repeat_cols, Some(Some((1, 2))));
        assert_eq!(r.settings.range.unwrap().to_a1(), "A1:K60");
        assert_eq!(SheetRule::parse("作業用:skip").unwrap().settings.skip, Some(true));
        assert_eq!(SheetRule::parse("x:repeat-rows=none").unwrap().settings.repeat_rows, Some(None));
        assert!(SheetRule::parse("no settings").is_err());
        assert!(SheetRule::parse("a:layout=zigzag").is_err());
        assert!(SheetRule::parse("a:repeat-rows=A:B").is_err());
        assert!(SheetRule::parse("a:overlap=80%").is_err());
        assert!(SheetRule::parse("a:colour=red").is_err());

        let rules = SheetRule::parse_lines("*:layout=auto,min-font=8\n// comment\nFlow:layout=flow\n#2:skip").unwrap();
        let s = settings_for(&rules, 1, "flow ");
        assert_eq!((s.layout, s.min_font), (Some(SheetLayout::Flow), Some(8.0)));
        assert_eq!(settings_for(&rules, 2, "x").skip, Some(true));
        assert_eq!(settings_for(&rules, 3, "x").layout, Some(SheetLayout::Auto));
    }

    #[test]
    fn json() {
        let page = PageReport { page: 1, range: CellRange { r1: 1, c1: 1, r2: 40, c2: 5 }, fill: 0.5, scale: 1.0, thin: false };
        let r = SheetReport { index: 1, name: "a\"b".into(), hidden: false, layout: SheetLayout::Auto, pattern: "rows", repeat_rows: Some((1, 1)), repeat_cols: None, pages: vec![page], thin_pages: 0, text_pt: Some(11.0) };
        assert_eq!(reports_to_json(&[r]), r#"[{"index":1,"name":"a\"b","hidden":false,"layout":"auto","pattern":"rows","repeat_rows":"1:1","repeat_cols":null,"thin_pages":0,"text_pt":11.0,"pages":[{"page":1,"range":"A1:E40","fill":0.50,"scale":1.00,"thin":false}]}]"#);
    }
}
