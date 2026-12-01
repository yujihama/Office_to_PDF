//! Spreadsheet number formatting (Excel format codes).
//!
//! Public contract (used by the xlsx parser and by chart data labels):
//! `format_number(value, format_code)` renders a number with an Excel format code.
//!
//! A format code is compiled once into a [`NumFormat`] (the xlsx parser does this once per
//! cell style) and can then format any number of values without re-parsing.

use crate::ir::Color;

/// Result of formatting a value: the display text plus an optional colour from `[Red]`-style tags.
#[derive(Clone, Debug, PartialEq)]
pub struct Formatted {
    pub text: String,
    pub color: Option<Color>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CondOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Lit(String),
    /// `0`, `#` or `?`
    Digit(u8),
    Point,
    Percent,
    /// `E+00` / `E-00`: (show plus sign, number of exponent placeholders)
    Exp(bool, u8),
    /// Fraction slash (only in fraction formats)
    Slash,
    At,
    General,
    // --- date / time
    Year(u8),
    /// Month or minute, resolved after tokenising.
    MonthOrMinute(u8),
    Month(u8),
    Minute(u8),
    Day(u8),
    Hour(u8),
    Second(u8),
    /// Fractional seconds digits (`.0`, `.00`)
    SubSecond(u8),
    /// AM/PM marker: (am text, pm text)
    AmPm(&'static str, &'static str),
    /// `[h]`, `[m]`, `[s]` elapsed time: (unit, min digits)
    Elapsed(u8, u8),
    /// Japanese era name `g`/`gg`/`ggg`
    Era(u8),
    /// Japanese era year `e`/`ee`
    EraYear(u8),
    /// Japanese weekday `aaa`/`aaaa`
    WeekdayJa(u8),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    General,
    Number,
    Fraction,
    Date,
    Text,
}

#[derive(Clone, Debug)]
struct Section {
    cond: Option<(CondOp, f64)>,
    color: Option<Color>,
    kind: Kind,
    toks: Vec<Tok>,
    /// Thousands separators in the integer part.
    grouping: bool,
    /// Number of trailing "scaling" commas (each divides by 1000).
    scale_commas: u8,
    percents: u8,
    twelve_hour: bool,
}

/// A compiled Excel number format.
#[derive(Clone, Debug)]
pub struct NumFormat {
    sections: Vec<Section>,
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const WEEKDAYS_JA: [&str; 7] = ["日", "月", "火", "水", "木", "金", "土"];

/// Format code of a built-in number format id (ECMA-376 18.8.30 plus the East Asian ids).
/// Locale dependent ids use neutral / Japanese-friendly choices (`14` = `yyyy/m/d`).
pub fn builtin_format(id: u32) -> Option<&'static str> {
    Some(match id {
        0 => "General",
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        5 => "\"$\"#,##0_);(\"$\"#,##0)",
        6 => "\"$\"#,##0_);[Red](\"$\"#,##0)",
        7 => "\"$\"#,##0.00_);(\"$\"#,##0.00)",
        8 => "\"$\"#,##0.00_);[Red](\"$\"#,##0.00)",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        12 => "# ?/?",
        13 => "# ??/??",
        14 => "yyyy/m/d",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "yyyy/m/d h:mm",
        27 | 36 | 50 | 57 => "[$-411]ge.m.d",
        28 | 29 | 51 | 54 | 58 => "[$-411]ggge\"年\"m\"月\"d\"日\"",
        30 => "m/d/yy",
        31 => "yyyy\"年\"m\"月\"d\"日\"",
        32 => "h\"時\"mm\"分\"",
        33 => "h\"時\"mm\"分\"ss\"秒\"",
        34 | 52 | 55 => "yyyy\"年\"m\"月\"",
        35 | 53 | 56 => "m\"月\"d\"日\"",
        37 => "#,##0_);(#,##0)",
        38 => "#,##0_);[Red](#,##0)",
        39 => "#,##0.00_);(#,##0.00)",
        40 => "#,##0.00_);[Red](#,##0.00)",
        41 => "_(* #,##0_);_(* (#,##0);_(* \"-\"_);_(@_)",
        42 => "_(\"$\"* #,##0_);_(\"$\"* (#,##0);_(\"$\"* \"-\"_);_(@_)",
        43 => "_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)",
        44 => "_(\"$\"* #,##0.00_);_(\"$\"* (#,##0.00);_(\"$\"* \"-\"??_);_(@_)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mm:ss.0",
        48 => "##0.0E+0",
        49 => "@",
        _ => return None,
    })
}

fn named_color(name: &str) -> Option<Color> {
    let low = name.to_ascii_lowercase();
    Some(match low.as_str() {
        "black" | "黒" => Color::rgb8(0, 0, 0),
        "white" | "白" => Color::rgb8(255, 255, 255),
        "red" | "赤" => Color::rgb8(255, 0, 0),
        "green" | "緑" => Color::rgb8(0, 128, 0),
        "blue" | "青" => Color::rgb8(0, 0, 255),
        "yellow" | "黄" => Color::rgb8(255, 255, 0),
        "magenta" | "紫" => Color::rgb8(255, 0, 255),
        "cyan" | "水" => Color::rgb8(0, 255, 255),
        _ => {
            let n: usize = low.strip_prefix("color")?.trim().parse().ok()?;
            // First 8 entries of the legacy palette; the rest fall back to black.
            const PAL: [(u8, u8, u8); 8] = [(0, 0, 0), (255, 255, 255), (255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 0), (255, 0, 255), (0, 255, 255)];
            let (r, g, b) = *PAL.get(n.wrapping_sub(1)).unwrap_or(&(0, 0, 0));
            Color::rgb8(r, g, b)
        }
    })
}

fn split_sections(code: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = code.as_bytes();
    let (mut start, mut i) = (0usize, 0usize);
    let (mut in_quote, mut in_bracket) = (false, false);
    while i < b.len() {
        match b[i] {
            b'"' if !in_bracket => in_quote = !in_quote,
            b'\\' if !in_quote => {
                // skip the escaped character (may be multi-byte)
                i += 1;
                while i < b.len() && (b[i] & 0xC0) == 0x80 {
                    i += 1;
                }
                if i < b.len() {
                    i += 1;
                    while i < b.len() && (b[i] & 0xC0) == 0x80 {
                        i += 1;
                    }
                }
                continue;
            }
            b'[' if !in_quote => in_bracket = true,
            b']' if !in_quote => in_bracket = false,
            b';' if !in_quote && !in_bracket => {
                out.push(&code[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&code[start..]);
    out
}

fn push_lit(toks: &mut Vec<Tok>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(Tok::Lit(prev)) = toks.last_mut() {
        prev.push_str(s);
    } else {
        toks.push(Tok::Lit(s.to_string()));
    }
}

fn parse_section(src: &str) -> Section {
    let chars: Vec<char> = src.chars().collect();
    let n = chars.len();
    let mut sec = Section { cond: None, color: None, kind: Kind::Number, toks: Vec::new(), grouping: false, scale_commas: 0, percents: 0, twelve_hour: false };
    let mut i = 0usize;
    let lower_eq = |i: usize, pat: &str| -> bool {
        let p: Vec<char> = pat.chars().collect();
        i + p.len() <= n && chars[i..i + p.len()].iter().zip(&p).all(|(a, b)| a.to_ascii_lowercase() == *b)
    };
    let run = |i: usize| -> usize {
        let c = chars[i].to_ascii_lowercase();
        let mut k = i;
        while k < n && chars[k].to_ascii_lowercase() == c {
            k += 1;
        }
        k - i
    };
    let (mut has_digit, mut has_date, mut has_at, mut has_general, mut has_slash_frac) = (false, false, false, false, false);
    while i < n {
        let c = chars[i];
        match c {
            '"' => {
                let mut k = i + 1;
                let mut s = String::new();
                while k < n && chars[k] != '"' {
                    s.push(chars[k]);
                    k += 1;
                }
                push_lit(&mut sec.toks, &s);
                i = k + 1;
            }
            '\\' => {
                if i + 1 < n {
                    push_lit(&mut sec.toks, &chars[i + 1].to_string());
                }
                i += 2;
            }
            '_' => {
                // "leave the width of the next character" -> a space
                push_lit(&mut sec.toks, " ");
                i += 2;
            }
            '*' => {
                // repeat-fill character: ignored
                i += 2;
            }
            '[' => {
                let mut k = i + 1;
                let mut inner = String::new();
                while k < n && chars[k] != ']' {
                    inner.push(chars[k]);
                    k += 1;
                }
                i = k + 1;
                let low = inner.to_ascii_lowercase();
                if low == "h" || low == "hh" || low == "m" || low == "mm" || low == "s" || low == "ss" {
                    sec.toks.push(Tok::Elapsed(low.as_bytes()[0], low.len() as u8));
                    has_date = true;
                } else if let Some(rest) = inner.strip_prefix('$') {
                    // [$currency-locale]
                    let cur = rest.split('-').next().unwrap_or("");
                    push_lit(&mut sec.toks, cur);
                } else if inner.starts_with(['<', '>', '=']) {
                    let (op, rest) = if let Some(r) = inner.strip_prefix("<=") {
                        (CondOp::Le, r)
                    } else if let Some(r) = inner.strip_prefix(">=") {
                        (CondOp::Ge, r)
                    } else if let Some(r) = inner.strip_prefix("<>") {
                        (CondOp::Ne, r)
                    } else if let Some(r) = inner.strip_prefix('<') {
                        (CondOp::Lt, r)
                    } else if let Some(r) = inner.strip_prefix('>') {
                        (CondOp::Gt, r)
                    } else {
                        (CondOp::Eq, &inner[1..])
                    };
                    if let Ok(v) = rest.trim().parse::<f64>() {
                        sec.cond = Some((op, v));
                    }
                } else if let Some(col) = named_color(&inner) {
                    sec.color = Some(col);
                }
                // everything else ([DBNum1], [ENG], ...) is ignored
            }
            '0' | '#' | '?' => {
                sec.toks.push(Tok::Digit(c as u8));
                has_digit = true;
                i += 1;
            }
            '.' => {
                // ".0" after seconds = fractional seconds
                if matches!(sec.toks.last(), Some(Tok::Second(_))) && i + 1 < n && chars[i + 1] == '0' {
                    let mut k = i + 1;
                    while k < n && chars[k] == '0' {
                        k += 1;
                    }
                    sec.toks.push(Tok::SubSecond((k - i - 1) as u8));
                    i = k;
                } else if has_date && !has_digit {
                    push_lit(&mut sec.toks, ".");
                    i += 1;
                } else {
                    sec.toks.push(Tok::Point);
                    i += 1;
                }
            }
            ',' => {
                // Thousands separator if a digit placeholder follows somewhere before the decimal point,
                // otherwise a scaling comma (when it directly follows a digit placeholder).
                let prev_digit = matches!(sec.toks.last(), Some(Tok::Digit(_)));
                let next_digit = chars[i + 1..].iter().take_while(|ch| **ch != '.' && **ch != ';').any(|ch| matches!(ch, '0' | '#' | '?'));
                if prev_digit && next_digit {
                    sec.grouping = true;
                } else if prev_digit {
                    sec.scale_commas += 1;
                } else {
                    push_lit(&mut sec.toks, ",");
                }
                i += 1;
            }
            '%' => {
                sec.toks.push(Tok::Percent);
                sec.percents += 1;
                i += 1;
            }
            '/' => {
                if has_digit && !has_date {
                    sec.toks.push(Tok::Slash);
                    has_slash_frac = true;
                } else {
                    push_lit(&mut sec.toks, "/");
                }
                i += 1;
            }
            '@' => {
                sec.toks.push(Tok::At);
                has_at = true;
                i += 1;
            }
            'E' | 'e' if has_digit && i + 1 < n && (chars[i + 1] == '+' || chars[i + 1] == '-') => {
                let plus = chars[i + 1] == '+';
                let mut k = i + 2;
                while k < n && matches!(chars[k], '0' | '#' | '?') {
                    k += 1;
                }
                sec.toks.push(Tok::Exp(plus, (k - i - 2).max(1) as u8));
                i = k;
            }
            _ if lower_eq(i, "general") => {
                sec.toks.push(Tok::General);
                has_general = true;
                i += 7;
            }
            _ if lower_eq(i, "am/pm") => {
                sec.toks.push(Tok::AmPm("AM", "PM"));
                sec.twelve_hour = true;
                has_date = true;
                i += 5;
            }
            _ if lower_eq(i, "a/p") => {
                sec.toks.push(Tok::AmPm("A", "P"));
                sec.twelve_hour = true;
                has_date = true;
                i += 3;
            }
            'y' | 'Y' => {
                let k = run(i);
                sec.toks.push(Tok::Year(k as u8));
                has_date = true;
                i += k;
            }
            'm' | 'M' => {
                let k = run(i);
                sec.toks.push(Tok::MonthOrMinute(k as u8));
                has_date = true;
                i += k;
            }
            'd' | 'D' => {
                let k = run(i);
                sec.toks.push(Tok::Day(k as u8));
                has_date = true;
                i += k;
            }
            'h' | 'H' => {
                let k = run(i);
                sec.toks.push(Tok::Hour(k as u8));
                has_date = true;
                i += k;
            }
            's' | 'S' => {
                let k = run(i);
                sec.toks.push(Tok::Second(k as u8));
                has_date = true;
                i += k;
            }
            'g' | 'G' => {
                let k = run(i);
                sec.toks.push(Tok::Era(k as u8));
                has_date = true;
                i += k;
            }
            'e' | 'E' => {
                let k = run(i);
                sec.toks.push(Tok::EraYear(k as u8));
                has_date = true;
                i += k;
            }
            'a' | 'A' if run(i) >= 3 => {
                let k = run(i);
                sec.toks.push(Tok::WeekdayJa(k as u8));
                has_date = true;
                i += k;
            }
            _ => {
                push_lit(&mut sec.toks, &c.to_string());
                i += 1;
            }
        }
    }
    // Resolve the month/minute ambiguity: minutes when next to hours or seconds.
    let idxs: Vec<usize> = sec
        .toks
        .iter()
        .enumerate()
        .filter(|(_, t)| matches!(t, Tok::Year(_) | Tok::MonthOrMinute(_) | Tok::Day(_) | Tok::Hour(_) | Tok::Second(_) | Tok::Elapsed(..) | Tok::Era(_) | Tok::EraYear(_)))
        .map(|(i, _)| i)
        .collect();
    for (p, &ti) in idxs.iter().enumerate() {
        if let Tok::MonthOrMinute(k) = sec.toks[ti] {
            let prev_hour = p > 0 && matches!(sec.toks[idxs[p - 1]], Tok::Hour(_) | Tok::Elapsed(b'h', _));
            let next_sec = p + 1 < idxs.len() && matches!(sec.toks[idxs[p + 1]], Tok::Second(_));
            sec.toks[ti] = if (prev_hour || next_sec) && k <= 2 { Tok::Minute(k) } else { Tok::Month(k) };
        }
    }
    sec.kind = if has_date && !has_digit {
        Kind::Date
    } else if has_digit && has_slash_frac {
        Kind::Fraction
    } else if has_digit {
        Kind::Number
    } else if has_general {
        Kind::General
    } else if has_at {
        Kind::Text
    } else if has_date {
        Kind::Date
    } else {
        // literal-only section (e.g. "-" for zero)
        Kind::Number
    };
    if sec.kind != Kind::Date {
        // date letters that slipped into a numeric format are literals
        for t in sec.toks.iter_mut() {
            let lit = match t {
                Tok::Year(k) => Some("y".repeat(*k as usize)),
                Tok::Month(k) | Tok::Minute(k) | Tok::MonthOrMinute(k) => Some("m".repeat(*k as usize)),
                Tok::Day(k) => Some("d".repeat(*k as usize)),
                Tok::Hour(k) => Some("h".repeat(*k as usize)),
                Tok::Second(k) => Some("s".repeat(*k as usize)),
                Tok::Era(k) => Some("g".repeat(*k as usize)),
                Tok::EraYear(k) => Some("e".repeat(*k as usize)),
                _ => None,
            };
            if let Some(l) = lit {
                *t = Tok::Lit(l);
            }
        }
    }
    sec
}

impl NumFormat {
    pub fn parse(code: &str) -> NumFormat {
        let code = code.trim();
        // System date/time formats.
        let low = code.to_ascii_lowercase();
        let code: &str = if low.starts_with("[$-f800]") {
            "yyyy\"年\"m\"月\"d\"日\""
        } else if low.starts_with("[$-f400]") {
            "h:mm:ss"
        } else if code.is_empty() {
            "General"
        } else {
            code
        };
        NumFormat { sections: split_sections(code).into_iter().take(4).map(parse_section).collect() }
    }

    pub fn general() -> NumFormat {
        NumFormat::parse("General")
    }

    /// True when numbers are shown as dates / times.
    pub fn is_date(&self) -> bool {
        self.sections.first().map(|s| s.kind == Kind::Date).unwrap_or(false)
    }

    /// True for the plain `General` format.
    pub fn is_general(&self) -> bool {
        self.sections.len() == 1 && self.sections[0].kind == Kind::General && self.sections[0].toks.len() == 1
    }

    /// True when the first section is a text (`@`) format.
    pub fn is_text(&self) -> bool {
        self.sections.len() == 1 && self.sections[0].kind == Kind::Text
    }

    fn numeric_sections(&self) -> &[Section] {
        let n = self.sections.len();
        // A 4th section, or a trailing '@' section, is the text section.
        if n == 4 || (n > 1 && self.sections[n - 1].kind == Kind::Text) {
            &self.sections[..n - 1]
        } else {
            &self.sections
        }
    }

    fn text_section(&self) -> Option<&Section> {
        let n = self.sections.len();
        if n == 4 || self.sections[n - 1].kind == Kind::Text {
            Some(&self.sections[n - 1])
        } else {
            None
        }
    }

    /// Format a number (or date serial).
    pub fn format(&self, value: f64, date1904: bool) -> Formatted {
        if !value.is_finite() {
            return Formatted { text: "#NUM!".into(), color: None };
        }
        let secs = self.numeric_sections();
        if secs.is_empty() {
            return Formatted { text: format_general(value), color: None };
        }
        let n = secs.len();
        let test = |op: CondOp, lim: f64| -> bool {
            match op {
                CondOp::Lt => value < lim,
                CondOp::Le => value <= lim,
                CondOp::Gt => value > lim,
                CondOp::Ge => value >= lim,
                CondOp::Eq => value == lim,
                CondOp::Ne => value != lim,
            }
        };
        let mut chosen = n - 1;
        let mut use_abs = false;
        for (i, s) in secs.iter().enumerate() {
            let hit = match s.cond {
                Some((op, lim)) => test(op, lim),
                None => {
                    if i == n - 1 {
                        true
                    } else if i == 0 {
                        if n >= 3 {
                            value > 0.0
                        } else {
                            value >= 0.0
                        }
                    } else {
                        value < 0.0
                    }
                }
            };
            if hit {
                chosen = i;
                // The implicit "negative" section shows the magnitude; the format supplies any sign.
                use_abs = i == 1 && s.cond.is_none() && value < 0.0;
                break;
            }
        }
        let s = &secs[chosen];
        let v = if use_abs { value.abs() } else { value };
        let text = match s.kind {
            Kind::General => {
                let mut out = String::new();
                for t in &s.toks {
                    match t {
                        Tok::General => out.push_str(&format_general(v)),
                        Tok::Lit(l) => out.push_str(l),
                        _ => {}
                    }
                }
                out
            }
            Kind::Date => format_date(s, v, date1904),
            Kind::Fraction => format_fraction(s, v),
            Kind::Number | Kind::Text => format_numeric(s, v),
        };
        Formatted { text, color: s.color }
    }

    /// Format a text value (uses the `@` section when present).
    pub fn format_text(&self, text: &str) -> Formatted {
        match self.text_section() {
            Some(s) => {
                let mut out = String::new();
                for t in &s.toks {
                    match t {
                        Tok::At => out.push_str(text),
                        Tok::Lit(l) => out.push_str(l),
                        _ => {}
                    }
                }
                Formatted { text: out, color: s.color }
            }
            None => Formatted { text: text.to_string(), color: None },
        }
    }
}

/// Format `value` with an Excel number format code such as `"General"`, `"#,##0.00"` or `"0.0%"`.
pub fn format_number(value: f64, format_code: &str) -> String {
    NumFormat::parse(format_code).format(value, false).text
}

/// Excel "General" number display: up to 10 significant digits, scientific for extreme magnitudes.
pub fn format_general(v: f64) -> String {
    if !v.is_finite() {
        return "#NUM!".into();
    }
    if v == 0.0 {
        return "0".into();
    }
    let a = v.abs();
    if a >= 1e11 || a < 1e-9 {
        // d.dddddE+xx
        let exp = a.log10().floor() as i32;
        let mut mant = v / 10f64.powi(exp);
        let mut exp = exp;
        let mut m = format!("{:.5}", mant);
        if m.trim_start_matches('-').starts_with("10") {
            mant /= 10.0;
            exp += 1;
            m = format!("{:.5}", mant);
        }
        let m = m.trim_end_matches('0').trim_end_matches('.');
        return format!("{}E{}{:02}", m, if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    if v.fract() == 0.0 {
        return format!("{}", v as i64);
    }
    // 10 significant digits
    let int_digits = if a >= 1.0 { a.log10().floor() as i32 + 1 } else { 0 };
    let decimals = (10 - int_digits).clamp(0, 9) as usize;
    let s = format!("{:.*}", decimals, v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" {
        "0".into()
    } else {
        s.to_string()
    }
}

/// Decimal digits of |v| rounded to `decimals` places: (integer digits, fraction digits).
fn digits_of(v: f64, decimals: usize) -> (String, String) {
    let a = v.abs();
    let s = if a < 1e21 { format!("{:.*}", decimals.min(30), round_half_away(a, decimals as i32)) } else { format!("{:.0}", a) };
    match s.split_once('.') {
        Some((i, f)) => (i.to_string(), f.to_string()),
        None => (s, String::new()),
    }
}

/// Round half away from zero at `decimals` places, compensating for binary representation error.
pub fn round_half_away(v: f64, decimals: i32) -> f64 {
    if !v.is_finite() || decimals > 15 {
        return v;
    }
    let p = 10f64.powi(decimals);
    let x = v * p;
    let r = (x.abs() + 0.5 + x.abs() * 4.0 * f64::EPSILON).floor().copysign(x);
    r / p
}

fn group_thousands(int: &str) -> String {
    let n = int.len();
    let mut out = String::with_capacity(n + n / 3);
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (n - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_numeric(s: &Section, value: f64) -> String {
    let mut v = value;
    for _ in 0..s.percents {
        v *= 100.0;
    }
    for _ in 0..s.scale_commas {
        v /= 1000.0;
    }
    // Locate the pieces.
    let point = s.toks.iter().position(|t| *t == Tok::Point);
    let exp_pos = s.toks.iter().position(|t| matches!(t, Tok::Exp(..)));
    let end_num = exp_pos.unwrap_or(s.toks.len());
    let int_end = point.unwrap_or(end_num);
    let int_ph = s.toks[..int_end].iter().filter(|t| matches!(t, Tok::Digit(_))).count();
    let frac_ph = match point {
        Some(p) => s.toks[p + 1..end_num].iter().filter(|t| matches!(t, Tok::Digit(_))).count(),
        None => 0,
    };
    let has_digits = int_ph + frac_ph > 0;
    if !has_digits {
        // Literal-only section (e.g. the "-" zero section of accounting formats).
        let mut out = String::new();
        for t in &s.toks {
            match t {
                Tok::Lit(l) => out.push_str(l),
                Tok::Percent => out.push('%'),
                Tok::At => out.push_str(&format_general(value)),
                _ => {}
            }
        }
        return out;
    }

    let mut exponent = 0i32;
    if exp_pos.is_some() && v != 0.0 {
        let step = int_ph.max(1) as i32;
        let e = v.abs().log10().floor() as i32;
        exponent = e.div_euclid(step) * step;
        v /= 10f64.powi(exponent);
        // rounding may push the mantissa to the next power
        let (i, _) = digits_of(v, frac_ph);
        if i.len() as i32 > step {
            exponent += step;
            v /= 10f64.powi(step);
        }
    }
    let (int_digits, frac_digits) = digits_of(v, frac_ph);
    let is_zero = int_digits.chars().all(|c| c == '0') && frac_digits.chars().all(|c| c == '0');
    let negative = value < 0.0 && !is_zero;
    let int_digits = if int_digits == "0" { String::new() } else { int_digits };
    // Distribute integer digits over the placeholders, right to left (built reversed, no per-token strings).
    let int_chars: Vec<char> = int_digits.chars().collect();
    let mut rev: Vec<char> = Vec::with_capacity(int_chars.len() + 8);
    let mut remaining = int_chars.len();
    let mut ph_seen = 0usize;
    let mut placed = 0usize; // digits already placed (for grouping)
    for t in s.toks[..int_end].iter().rev() {
        match t {
            Tok::Digit(d) => {
                ph_seen += 1;
                let take = |remaining: &mut usize, placed: &mut usize, rev: &mut Vec<char>| {
                    *remaining -= 1;
                    if s.grouping && *placed > 0 && *placed % 3 == 0 {
                        rev.push(',');
                    }
                    rev.push(int_chars[*remaining]);
                    *placed += 1;
                };
                if remaining > 0 {
                    take(&mut remaining, &mut placed, &mut rev);
                    // the left-most placeholder receives all remaining digits
                    if ph_seen == int_ph {
                        while remaining > 0 {
                            take(&mut remaining, &mut placed, &mut rev);
                        }
                    }
                } else {
                    match d {
                        b'0' => {
                            if s.grouping && placed > 0 && placed % 3 == 0 {
                                rev.push(',');
                            }
                            rev.push('0');
                            placed += 1;
                        }
                        b'?' => rev.push(' '),
                        _ => {}
                    }
                }
            }
            Tok::Lit(l) => rev.extend(l.chars().rev()),
            Tok::Percent => rev.push('%'),
            _ => {}
        }
    }
    let mut out = String::with_capacity(rev.len() + frac_ph + 4);
    if negative {
        out.push('-');
    }
    out.extend(rev.iter().rev());
    if int_ph == 0 && !int_digits.is_empty() {
        // no integer placeholder (".00"): still show the integer digits
        let g = if s.grouping { group_thousands(&int_digits) } else { int_digits.clone() };
        out.push_str(&g);
    }
    if let Some(p) = point {
        // Fraction: left to right; trailing zeros are optional for '#' and blank for '?'.
        let fd: Vec<char> = frac_digits.chars().collect();
        let last_sig = fd.iter().rposition(|c| *c != '0').map(|i| i + 1).unwrap_or(0);
        let mut frac_str = String::new();
        let mut k = 0usize;
        let mut any = false;
        for t in &s.toks[p + 1..end_num] {
            match t {
                Tok::Digit(d) => {
                    let ch = fd.get(k).copied().unwrap_or('0');
                    if k < last_sig || *d == b'0' {
                        frac_str.push(ch);
                        any = true;
                    } else if *d == b'?' {
                        frac_str.push(' ');
                    }
                    k += 1;
                }
                Tok::Lit(l) => frac_str.push_str(l),
                Tok::Percent => frac_str.push('%'),
                _ => {}
            }
        }
        let _ = any;
        out.push('.');
        out.push_str(&frac_str);
    }
    if let Some(e) = exp_pos {
        if let Tok::Exp(plus, digits) = s.toks[e] {
            out.push('E');
            if exponent < 0 {
                out.push('-');
            } else if plus {
                out.push('+');
            }
            out.push_str(&format!("{:0width$}", exponent.abs(), width = digits as usize));
        }
        for t in &s.toks[e + 1..] {
            match t {
                Tok::Lit(l) => out.push_str(l),
                Tok::Percent => out.push('%'),
                _ => {}
            }
        }
    }
    out
}

fn format_fraction(s: &Section, value: f64) -> String {
    let slash = match s.toks.iter().position(|t| *t == Tok::Slash) {
        Some(p) => p,
        None => return format_numeric(s, value),
    };
    // denominator placeholders or a fixed denominator literal follow the slash
    let den_ph = s.toks[slash + 1..].iter().take_while(|t| matches!(t, Tok::Digit(_))).count();
    let fixed_den: Option<u64> = if den_ph == 0 {
        match s.toks.get(slash + 1) {
            Some(Tok::Lit(l)) => l.trim().parse().ok(),
            _ => None,
        }
    } else {
        // "?/8" style is tokenised as digits when written with digits 1-9 -> they arrive as literals
        None
    };
    // numerator placeholders: the digit run immediately before the slash
    let mut num_start = slash;
    while num_start > 0 && matches!(s.toks[num_start - 1], Tok::Digit(_)) {
        num_start -= 1;
    }
    let has_int = s.toks[..num_start].iter().any(|t| matches!(t, Tok::Digit(_)));
    let a = value.abs();
    let max_den: u64 = match fixed_den {
        Some(_) => 0,
        None => 10u64.pow(den_ph.clamp(1, 4) as u32) - 1,
    };
    let whole0 = if has_int { a.floor() } else { 0.0 };
    let frac = a - whole0;
    let (mut num, mut den) = (0u64, 1u64);
    if let Some(d) = fixed_den.filter(|d| *d > 0) {
        den = d;
        num = (frac * d as f64).round() as u64;
    } else {
        let mut best = f64::MAX;
        for d in 1..=max_den.max(1) {
            let nmr = (frac * d as f64).round();
            let err = (frac - nmr / d as f64).abs();
            if err < best - 1e-12 {
                best = err;
                num = nmr as u64;
                den = d;
            }
        }
    }
    let mut whole = whole0 as u64;
    if has_int && num == den && den != 0 {
        whole += 1;
        num = 0;
    }
    let mut out = String::new();
    if value < 0.0 && (whole > 0 || num > 0) {
        out.push('-');
    }
    // integer part tokens
    let mut int_written = false;
    for t in &s.toks[..num_start] {
        match t {
            Tok::Digit(_) => {
                if !int_written {
                    if whole > 0 || num == 0 {
                        out.push_str(&whole.to_string());
                    }
                    int_written = true;
                }
            }
            Tok::Lit(l) => {
                if !(l.trim().is_empty() && whole == 0 && num != 0 && out.trim_start_matches('-').is_empty()) {
                    out.push_str(l)
                }
            }
            _ => {}
        }
    }
    if num == 0 && has_int {
        return out.trim_end().to_string();
    }
    let num_w = slash - num_start;
    out.push_str(&format!("{:>w$}", num, w = num_w));
    out.push('/');
    if fixed_den.is_some() {
        out.push_str(&den.to_string());
    } else {
        out.push_str(&format!("{:<w$}", den, w = den_ph));
    }
    for t in s.toks[slash + 1 + den_ph.max(if fixed_den.is_some() { 1 } else { 0 })..].iter() {
        if let Tok::Lit(l) = t {
            out.push_str(l);
        }
    }
    out.trim().to_string()
}

/// Calendar date for a spreadsheet serial day number: (year, month, day, weekday 0=Sunday).
pub fn serial_to_ymd(serial: i64, date1904: bool) -> (i32, u32, u32, u32) {
    // days since 1970-01-01
    let (days, fake_leap) = if date1904 {
        (serial - 24107 + 0, false) // 1904-01-01 is day 0 -> 1970-01-01 is serial 24107
    } else if serial == 60 {
        (0, true)
    } else if serial < 60 {
        (serial - 25568, false) // serial 1 = 1900-01-01
    } else {
        (serial - 25569, false)
    };
    if fake_leap {
        return (1900, 2, 29, 3);
    }
    let weekday = ((days % 7 + 7 + 4) % 7) as u32; // 1970-01-01 was a Thursday
    // civil-from-days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + if m <= 2 { 1 } else { 0 }) as i32, m, d, weekday)
}

/// Serial day number for a calendar date (inverse of [`serial_to_ymd`]).
pub fn ymd_to_serial(y: i32, m: u32, d: u32, date1904: bool) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    if date1904 {
        days + 24107
    } else if days + 25568 < 60 {
        days + 25568
    } else {
        days + 25569
    }
}

fn japanese_era(y: i32, m: u32, d: u32) -> (&'static str, &'static str, &'static str, i32) {
    let key = (y, m, d);
    if key >= (2019, 5, 1) {
        ("R", "令", "令和", y - 2018)
    } else if key >= (1989, 1, 8) {
        ("H", "平", "平成", y - 1988)
    } else if key >= (1926, 12, 25) {
        ("S", "昭", "昭和", y - 1925)
    } else if key >= (1912, 7, 30) {
        ("T", "大", "大正", y - 1911)
    } else {
        ("M", "明", "明治", y - 1867)
    }
}

fn format_date(s: &Section, value: f64, date1904: bool) -> String {
    if value < 0.0 || !value.is_finite() || value > 2_958_465.999 {
        // Excel shows ##### for negative dates; a plain number is more useful in a PDF.
        return format_general(value);
    }
    let sub_digits = s.toks.iter().find_map(|t| if let Tok::SubSecond(n) = t { Some(*n) } else { None }).unwrap_or(0);
    // Round to the smallest displayed unit (whole seconds unless fractional seconds are shown).
    let unit = if sub_digits > 0 { 10f64.powi(-(sub_digits as i32)) } else { 1.0 };
    let total_secs_f = round_half_away(value * 86400.0 / unit, 0) * unit;
    let mut days = (total_secs_f / 86400.0).floor();
    let mut secs_f = total_secs_f - days * 86400.0;
    if secs_f >= 86400.0 {
        secs_f -= 86400.0;
        days += 1.0;
    }
    let secs_whole = secs_f.floor();
    let frac_sec = secs_f - secs_whole;
    let secs_i = secs_whole as u64;
    let (hh, mi, ss) = (secs_i / 3600, (secs_i / 60) % 60, secs_i % 60);
    let (y, m, d, wd) = serial_to_ymd(days as i64, date1904);
    let mut out = String::new();
    use std::fmt::Write;
    for t in &s.toks {
        match *t {
            Tok::Lit(ref l) => out.push_str(l),
            Tok::Year(k) => {
                if k <= 2 {
                    let _ = write!(out, "{:02}", y.rem_euclid(100));
                } else {
                    let _ = write!(out, "{}", y);
                }
            }
            Tok::Month(k) | Tok::MonthOrMinute(k) => match k {
                1 => {
                    let _ = write!(out, "{}", m);
                }
                2 => {
                    let _ = write!(out, "{:02}", m);
                }
                3 => out.push_str(&MONTHS[(m - 1) as usize][..3]),
                5 => out.push_str(&MONTHS[(m - 1) as usize][..1]),
                _ => out.push_str(MONTHS[(m - 1) as usize]),
            },
            Tok::Day(k) => match k {
                1 => {
                    let _ = write!(out, "{}", d);
                }
                2 => {
                    let _ = write!(out, "{:02}", d);
                }
                3 => out.push_str(&WEEKDAYS[wd as usize][..3]),
                _ => out.push_str(WEEKDAYS[wd as usize]),
            },
            Tok::Hour(k) => {
                let h = if s.twelve_hour {
                    if hh % 12 == 0 {
                        12
                    } else {
                        hh % 12
                    }
                } else {
                    hh
                };
                if k >= 2 {
                    let _ = write!(out, "{:02}", h);
                } else {
                    let _ = write!(out, "{}", h);
                }
            }
            Tok::Minute(k) => {
                if k >= 2 {
                    let _ = write!(out, "{:02}", mi);
                } else {
                    let _ = write!(out, "{}", mi);
                }
            }
            Tok::Second(k) => {
                if k >= 2 {
                    let _ = write!(out, "{:02}", ss);
                } else {
                    let _ = write!(out, "{}", ss);
                }
            }
            Tok::SubSecond(n) => {
                let scaled = (frac_sec * 10f64.powi(n as i32)).round() as u64;
                let _ = write!(out, ".{:0w$}", scaled, w = n as usize);
            }
            Tok::AmPm(am, pm) => out.push_str(if hh < 12 { am } else { pm }),
            Tok::Elapsed(unit, k) => {
                let total = total_secs_f.floor() as u64;
                let v = match unit {
                    b'h' => total / 3600,
                    b'm' => total / 60,
                    _ => total,
                };
                let _ = write!(out, "{:0w$}", v, w = k as usize);
            }
            Tok::Era(k) => {
                let (a, b, c, _) = japanese_era(y, m, d);
                out.push_str(match k {
                    1 => a,
                    2 => b,
                    _ => c,
                });
            }
            Tok::EraYear(k) => {
                let (_, _, _, ey) = japanese_era(y, m, d);
                if k >= 2 {
                    let _ = write!(out, "{:02}", ey);
                } else {
                    let _ = write!(out, "{}", ey);
                }
            }
            Tok::WeekdayJa(k) => {
                out.push_str(WEEKDAYS_JA[wd as usize]);
                if k >= 4 {
                    out.push_str("曜日");
                }
            }
            Tok::Percent => out.push('%'),
            Tok::Point => out.push('.'),
            Tok::Slash => out.push('/'),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(v: f64, code: &str) -> String {
        format_number(v, code)
    }

    #[test]
    fn general() {
        assert_eq!(f(0.0, "General"), "0");
        assert_eq!(f(1234.0, "General"), "1234");
        assert_eq!(f(-12.5, "General"), "-12.5");
        assert_eq!(f(0.1 + 0.2, "General"), "0.3");
        assert_eq!(f(1234567.891234, "General"), "1234567.891");
        assert_eq!(f(1e12, "General"), "1E+12");
        assert_eq!(f(1.23456789e-10, "General"), "1.23457E-10");
        assert_eq!(f(123456789012.0, "General"), "1.23457E+11");
        assert_eq!(f(5.0, "General\"個\""), "5個");
    }

    #[test]
    fn plain_numbers() {
        assert_eq!(f(1234.567, "0"), "1235");
        assert_eq!(f(1234.567, "0.00"), "1234.57");
        assert_eq!(f(1234.567, "#,##0"), "1,235");
        assert_eq!(f(1234567.891, "#,##0.00"), "1,234,567.89");
        assert_eq!(f(0.5, "#,##0.00"), "0.50");
        assert_eq!(f(0.5, "#.##"), ".5");
        assert_eq!(f(12.0, "#.##"), "12.");
        assert_eq!(f(-1234.5, "#,##0.0"), "-1,234.5");
        assert_eq!(f(5.0, "000"), "005");
        assert_eq!(f(2.675, "0.00"), "2.68");
        assert_eq!(f(1.005, "0.00"), "1.01");
        assert_eq!(f(0.0, "#,##0"), "0");
        assert_eq!(f(-0.001, "0.00"), "0.00");
        assert_eq!(f(1234567.0, "#,##0,"), "1,235");
        assert_eq!(f(1234567.0, "0.0,,\"M\""), "1.2M");
        assert_eq!(f(1234567.0, "000-0000"), "123-4567");
    }

    #[test]
    fn percent_and_currency() {
        assert_eq!(f(0.256, "0%"), "26%");
        assert_eq!(f(0.2567, "0.0%"), "25.7%");
        assert_eq!(f(1234.0, "\"¥\"#,##0"), "¥1,234");
        assert_eq!(f(1234.0, "¥#,##0"), "¥1,234");
        assert_eq!(f(-1234.0, "\"¥\"#,##0;[Red]\"¥\"-#,##0"), "¥-1,234");
        assert_eq!(f(1234.5, "[$¥-411]#,##0.00"), "¥1,234.50");
        assert_eq!(f(1234.5, "$#,##0.00"), "$1,234.50");
        assert_eq!(f(-1234.5, "$#,##0.00"), "-$1,234.50");
    }

    #[test]
    fn sections_and_colours() {
        assert_eq!(f(-5.0, "#,##0_);(#,##0)"), "(5)");
        assert_eq!(f(5.0, "#,##0_);(#,##0)"), "5 ");
        assert_eq!(f(0.0, "0;-0;\"zero\""), "zero");
        assert_eq!(f(-3.0, "0;-0;\"zero\""), "-3");
        let nf = NumFormat::parse("#,##0;[Red]-#,##0");
        assert_eq!(nf.format(-10.0, false), Formatted { text: "-10".into(), color: Some(Color::rgb8(255, 0, 0)) });
        assert_eq!(nf.format(10.0, false).color, None);
        let nf = NumFormat::parse("[赤]0");
        assert!(nf.format(1.0, false).color.is_some());
        assert_eq!(f(150.0, "[>=100]\"big\";[<10]\"small\";\"mid\""), "big");
        assert_eq!(f(5.0, "[>=100]\"big\";[<10]\"small\";\"mid\""), "small");
        assert_eq!(f(50.0, "[>=100]\"big\";[<10]\"small\";\"mid\""), "mid");
        assert_eq!(f(0.0, "_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)").trim(), "-");
        assert_eq!(f(1234.5, "_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)").trim(), "1,234.50");
        assert_eq!(f(-1234.5, "_(* #,##0.00_);_(* (#,##0.00);_(* \"-\"??_);_(@_)").trim(), "(1,234.50)");
    }

    #[test]
    fn scientific_and_fractions() {
        assert_eq!(f(12345.0, "0.00E+00"), "1.23E+04");
        assert_eq!(f(0.00012345, "0.00E+00"), "1.23E-04");
        assert_eq!(f(12345.0, "0.0E-0"), "1.2E4");
        assert_eq!(f(0.5, "# ?/?"), "1/2");
        assert_eq!(f(2.25, "# ?/?"), "2 1/4");
        assert_eq!(f(3.0, "# ?/?"), "3");
        assert_eq!(f(0.3333, "# ??/??"), "1/3");
    }

    #[test]
    fn dates() {
        // 2026-01-15 = serial 46037
        assert_eq!(ymd_to_serial(2026, 1, 15, false), 46037);
        assert_eq!(serial_to_ymd(46037, false), (2026, 1, 15, 4));
        assert_eq!(serial_to_ymd(1, false), (1900, 1, 1, 1));
        assert_eq!(serial_to_ymd(59, false), (1900, 2, 28, 3));
        assert_eq!(serial_to_ymd(60, false), (1900, 2, 29, 3));
        assert_eq!(serial_to_ymd(61, false), (1900, 3, 1, 4));
        assert_eq!(serial_to_ymd(0, true), (1904, 1, 1, 5));
        assert_eq!(f(46037.0, "yyyy-mm-dd"), "2026-01-15");
        assert_eq!(f(46037.0, "yyyy/m/d"), "2026/1/15");
        assert_eq!(f(46037.0, "d-mmm-yy"), "15-Jan-26");
        assert_eq!(f(46037.0, "mmmm d, yyyy"), "January 15, 2026");
        assert_eq!(f(46037.0, "dddd"), "Thursday");
        assert_eq!(f(46037.0, "yyyy\"年\"m\"月\"d\"日\"(aaa)"), "2026年1月15日(木)");
        assert_eq!(f(46037.0, "aaaa"), "木曜日");
        assert_eq!(f(46037.0, "[$-411]ggge\"年\"m\"月\"d\"日\""), "令和8年1月15日");
        assert_eq!(f(46037.0, "[$-411]ge.m.d"), "R8.1.15");
        assert_eq!(f(32874.0, "ggge\"年\""), "平成2年");
        assert_eq!(f(46037.75, "yyyy/m/d h:mm"), "2026/1/15 18:00");
        assert_eq!(f(0.5, "h:mm AM/PM"), "12:00 PM");
        assert_eq!(f(0.25, "h:mm:ss"), "6:00:00");
        assert_eq!(f(0.2543287, "hh:mm:ss"), "06:06:14");
        assert_eq!(f(1.5, "[h]:mm"), "36:00");
        assert_eq!(f(0.0007, "mm:ss"), "01:00");
        assert_eq!(f(0.000705, "mm:ss.0"), "01:00.9");
        assert_eq!(f(46037.0, "m/d"), "1/15");
        assert_eq!(f(46037.99999999, "yyyy/m/d h:mm:ss"), "2026/1/16 0:00:00");
        assert!(NumFormat::parse("yyyy/m/d").is_date());
        assert!(!NumFormat::parse("#,##0").is_date());
        assert!(!NumFormat::parse("0.00E+00").is_date());
        assert!(!NumFormat::parse("\"day\"0").is_date());
        assert_eq!(f(46037.0, "[$-F800]dddd, mmmm dd, yyyy"), "2026年1月15日");
    }

    #[test]
    fn text_sections() {
        let nf = NumFormat::parse("0;-0;0;\"<\"@\">\"");
        assert_eq!(nf.format_text("abc").text, "<abc>");
        assert_eq!(NumFormat::parse("@").format_text("x").text, "x");
        assert_eq!(NumFormat::parse("0.00").format_text("x").text, "x");
        assert_eq!(NumFormat::parse("@").format(12.0, false).text, "12");
    }

    #[test]
    fn builtins_parse() {
        for id in 0..60 {
            if let Some(code) = builtin_format(id) {
                let nf = NumFormat::parse(code);
                let _ = nf.format(1234.5678, false);
                let _ = nf.format(-1234.5678, false);
                let _ = nf.format(0.0, false);
            }
        }
        assert!(NumFormat::parse(builtin_format(14).unwrap()).is_date());
        assert!(NumFormat::parse(builtin_format(0).unwrap()).is_general());
    }

    #[test]
    fn garbage_never_panics() {
        for code in ["", "[", "\"", "\\", "_", "*", "E+", "0E+", "#,", "[>x]0", "[$", ".", "/", "0/0", "?/?", "hh:mm:ss.000", ";;;", "0;;;@", "ggggg", "eeee", "aaaaa", "é0é", "[Color99]0"] {
            let nf = NumFormat::parse(code);
            for v in [0.0, 1.5, -1.5, 1e300, -1e300, f64::NAN, f64::INFINITY, 46037.5] {
                let _ = nf.format(v, false);
                let _ = nf.format(v, true);
            }
            let _ = nf.format_text("t");
        }
    }
}
