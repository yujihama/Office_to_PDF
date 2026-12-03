//! Small spreadsheet formula evaluator.
//!
//! Used only for formula cells that carry no cached result (typically files written by
//! libraries such as openpyxl). A real tokenizer and recursive-descent parser build an AST
//! which is evaluated against a sparse [`Cells`] source; ranges visit existing cells only,
//! so whole-column references are cheap.

use crate::numfmt;

pub const MAX_ROW: u32 = 1_048_576;
pub const MAX_COL: u32 = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrKind {
    Div0,
    Value,
    Ref,
    Name,
    Num,
    NA,
    Null,
}

impl ErrKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrKind::Div0 => "#DIV/0!",
            ErrKind::Value => "#VALUE!",
            ErrKind::Ref => "#REF!",
            ErrKind::Name => "#NAME?",
            ErrKind::Num => "#NUM!",
            ErrKind::NA => "#N/A",
            ErrKind::Null => "#NULL!",
        }
    }

    pub fn parse(s: &str) -> Option<ErrKind> {
        Some(match s.to_ascii_uppercase().as_str() {
            "#DIV/0!" => ErrKind::Div0,
            "#VALUE!" => ErrKind::Value,
            "#REF!" => ErrKind::Ref,
            "#NAME?" => ErrKind::Name,
            "#NUM!" => ErrKind::Num,
            "#N/A" => ErrKind::NA,
            "#NULL!" => ErrKind::Null,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Empty,
    Num(f64),
    Str(String),
    Bool(bool),
    Err(ErrKind),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellRef {
    pub row: u32,
    pub col: u32,
    pub abs_row: bool,
    pub abs_col: bool,
}

impl CellRef {
    /// Apply a shared-formula offset to the relative parts. `None` when it leaves the sheet.
    fn shifted(&self, dr: i32, dc: i32) -> Option<(u32, u32)> {
        let r = if self.abs_row { self.row as i64 } else { self.row as i64 + dr as i64 };
        let c = if self.abs_col { self.col as i64 } else { self.col as i64 + dc as i64 };
        if r < 1 || c < 1 || r > MAX_ROW as i64 || c > MAX_COL as i64 {
            None
        } else {
            Some((r as u32, c as u32))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Concat,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    Err(ErrKind),
    Ref(Option<Box<str>>, CellRef),
    Range(Option<Box<str>>, CellRef, CellRef),
    Neg(Box<Expr>),
    Percent(Box<Expr>),
    Bin(Op, Box<Expr>, Box<Expr>),
    Func(Box<str>, Vec<Expr>),
    /// Omitted function argument (`IF(A1,,2)`).
    Missing,
}

/// Source of cell values for the evaluator.
pub trait Cells {
    /// Value of one cell (`sheet = None` means the sheet the formula lives on).
    fn cell(&self, sheet: Option<&str>, row: u32, col: u32) -> Value;
    /// Call `f` for every *non-empty* cell in the rectangle, row by row.
    fn visit(&self, sheet: Option<&str>, r1: u32, c1: u32, r2: u32, c2: u32, f: &mut dyn FnMut(u32, u32, Value));
    fn date1904(&self) -> bool {
        false
    }
    /// Called before each nested evaluation step with its cost; returning `false` aborts the
    /// evaluation with an error. Lets the host bound native stack use across chained formulas.
    fn enter(&self, _cost: u32) -> bool {
        true
    }
    /// Balances a successful [`Cells::enter`].
    fn leave(&self, _cost: u32) {}
}

// ---------------------------------------------------------------- tokenizer

#[derive(Clone, Debug, PartialEq)]
enum T {
    Num(f64),
    Str(String),
    /// identifier / cell reference / function name (may contain `$` and `.`)
    Ident(String),
    /// quoted sheet name
    Quoted(String),
    Err(ErrKind),
    Op(Op),
    LParen,
    RParen,
    Comma,
    Colon,
    Bang,
    Percent,
}

fn tokenize(src: &str) -> Option<Vec<T>> {
    let c: Vec<char> = src.chars().collect();
    let n = c.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        let ch = c[i];
        match ch {
            ' ' | '\t' | '\n' | '\r' => i += 1,
            '0'..='9' | '.' => {
                let st = i;
                while i < n && c[i].is_ascii_digit() {
                    i += 1;
                }
                if i < n && c[i] == '.' {
                    i += 1;
                    while i < n && c[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < n && (c[i] == 'E' || c[i] == 'e') {
                    let mut k = i + 1;
                    if k < n && (c[k] == '+' || c[k] == '-') {
                        k += 1;
                    }
                    if k < n && c[k].is_ascii_digit() {
                        while k < n && c[k].is_ascii_digit() {
                            k += 1;
                        }
                        i = k;
                    }
                }
                let s: String = c[st..i].iter().collect();
                // "1:5" style row ranges are not supported -> the number simply parses
                out.push(T::Num(s.parse().ok()?));
            }
            '"' => {
                let mut s = String::new();
                i += 1;
                loop {
                    if i >= n {
                        return None;
                    }
                    if c[i] == '"' {
                        if i + 1 < n && c[i + 1] == '"' {
                            s.push('"');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    s.push(c[i]);
                    i += 1;
                }
                out.push(T::Str(s));
            }
            '\'' => {
                let mut s = String::new();
                i += 1;
                loop {
                    if i >= n {
                        return None;
                    }
                    if c[i] == '\'' {
                        if i + 1 < n && c[i + 1] == '\'' {
                            s.push('\'');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    s.push(c[i]);
                    i += 1;
                }
                out.push(T::Quoted(s));
            }
            '#' => {
                let st = i;
                i += 1;
                while i < n && (c[i].is_ascii_alphanumeric() || c[i] == '/' || c[i] == '!' || c[i] == '?') {
                    i += 1;
                    if c[i - 1] == '!' || c[i - 1] == '?' {
                        break;
                    }
                }
                let s: String = c[st..i].iter().collect();
                out.push(T::Err(ErrKind::parse(&s)?));
            }
            '+' => {
                out.push(T::Op(Op::Add));
                i += 1
            }
            '-' => {
                out.push(T::Op(Op::Sub));
                i += 1
            }
            '*' => {
                out.push(T::Op(Op::Mul));
                i += 1
            }
            '/' => {
                out.push(T::Op(Op::Div));
                i += 1
            }
            '^' => {
                out.push(T::Op(Op::Pow));
                i += 1
            }
            '&' => {
                out.push(T::Op(Op::Concat));
                i += 1
            }
            '=' => {
                out.push(T::Op(Op::Eq));
                i += 1
            }
            '<' => {
                if i + 1 < n && c[i + 1] == '>' {
                    out.push(T::Op(Op::Ne));
                    i += 2;
                } else if i + 1 < n && c[i + 1] == '=' {
                    out.push(T::Op(Op::Le));
                    i += 2;
                } else {
                    out.push(T::Op(Op::Lt));
                    i += 1;
                }
            }
            '>' => {
                if i + 1 < n && c[i + 1] == '=' {
                    out.push(T::Op(Op::Ge));
                    i += 2;
                } else {
                    out.push(T::Op(Op::Gt));
                    i += 1;
                }
            }
            '(' => {
                out.push(T::LParen);
                i += 1
            }
            ')' => {
                out.push(T::RParen);
                i += 1
            }
            ',' => {
                out.push(T::Comma);
                i += 1
            }
            ':' => {
                out.push(T::Colon);
                i += 1
            }
            '!' => {
                out.push(T::Bang);
                i += 1
            }
            '%' => {
                out.push(T::Percent);
                i += 1
            }
            _ if ch.is_alphabetic() || ch == '_' || ch == '$' => {
                let st = i;
                while i < n && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$' || c[i] == '.') {
                    i += 1;
                }
                out.push(T::Ident(c[st..i].iter().collect()));
            }
            // array constants, structured references, intersections ... are not supported
            _ => return None,
        }
    }
    Some(out)
}

/// Column letters -> 1-based index.
pub fn col_index(s: &str) -> Option<u32> {
    let mut v: u32 = 0;
    if s.is_empty() || s.len() > 3 {
        return None;
    }
    for b in s.bytes() {
        let b = b.to_ascii_uppercase();
        if !b.is_ascii_uppercase() {
            return None;
        }
        v = v * 26 + (b - b'A' + 1) as u32;
    }
    if v > MAX_COL {
        None
    } else {
        Some(v)
    }
}

/// Parse `A1`, `$A$1`, `a1` into a cell reference.
pub fn parse_cell_ref(s: &str) -> Option<CellRef> {
    let b = s.as_bytes();
    let mut i = 0;
    let abs_col = b.first() == Some(&b'$');
    if abs_col {
        i += 1;
    }
    let st = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let col = col_index(&s[st..i])?;
    let abs_row = b.get(i) == Some(&b'$');
    if abs_row {
        i += 1;
    }
    let digits = &s[i..];
    if digits.is_empty() || digits.len() > 7 || !digits.bytes().all(|d| d.is_ascii_digit()) {
        return None;
    }
    let row: u32 = digits.parse().ok()?;
    if row == 0 || row > MAX_ROW {
        return None;
    }
    Some(CellRef { row, col, abs_row, abs_col })
}

/// Column-only reference (`A`, `$B`) used in `A:B` ranges.
fn parse_col_ref(s: &str) -> Option<(u32, bool)> {
    let abs = s.starts_with('$');
    let rest = if abs { &s[1..] } else { s };
    Some((col_index(rest)?, abs))
}

// ---------------------------------------------------------------- parser

struct Parser {
    t: Vec<T>,
    p: usize,
    depth: u32,
}

impl Parser {
    fn peek(&self) -> Option<&T> {
        self.t.get(self.p)
    }
    fn next(&mut self) -> Option<T> {
        let t = self.t.get(self.p).cloned();
        self.p += 1;
        t
    }
    fn eat(&mut self, t: &T) -> bool {
        if self.peek() == Some(t) {
            self.p += 1;
            true
        } else {
            false
        }
    }

    fn expr(&mut self) -> Option<Expr> {
        self.depth += 1;
        if self.depth > 160 {
            return None;
        }
        let r = self.cmp();
        self.depth -= 1;
        r
    }

    fn cmp(&mut self) -> Option<Expr> {
        let mut l = self.concat()?;
        while let Some(T::Op(op @ (Op::Eq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge))) = self.peek().cloned() {
            self.p += 1;
            let r = self.concat()?;
            l = Expr::Bin(op, Box::new(l), Box::new(r));
        }
        Some(l)
    }

    fn concat(&mut self) -> Option<Expr> {
        let mut l = self.add()?;
        while self.eat(&T::Op(Op::Concat)) {
            let r = self.add()?;
            l = Expr::Bin(Op::Concat, Box::new(l), Box::new(r));
        }
        Some(l)
    }

    fn add(&mut self) -> Option<Expr> {
        let mut l = self.mul()?;
        while let Some(T::Op(op @ (Op::Add | Op::Sub))) = self.peek().cloned() {
            self.p += 1;
            let r = self.mul()?;
            l = Expr::Bin(op, Box::new(l), Box::new(r));
        }
        Some(l)
    }

    fn mul(&mut self) -> Option<Expr> {
        let mut l = self.pow()?;
        while let Some(T::Op(op @ (Op::Mul | Op::Div))) = self.peek().cloned() {
            self.p += 1;
            let r = self.pow()?;
            l = Expr::Bin(op, Box::new(l), Box::new(r));
        }
        Some(l)
    }

    fn pow(&mut self) -> Option<Expr> {
        let mut l = self.unary()?;
        while self.eat(&T::Op(Op::Pow)) {
            let r = self.unary()?;
            l = Expr::Bin(Op::Pow, Box::new(l), Box::new(r));
        }
        Some(l)
    }

    fn unary(&mut self) -> Option<Expr> {
        self.depth += 1;
        if self.depth > 160 {
            return None;
        }
        let r = if self.eat(&T::Op(Op::Sub)) {
            self.unary().map(|e| Expr::Neg(Box::new(e)))
        } else if self.eat(&T::Op(Op::Add)) {
            self.unary()
        } else {
            self.postfix()
        };
        self.depth -= 1;
        r
    }

    fn postfix(&mut self) -> Option<Expr> {
        let mut e = self.primary()?;
        while self.eat(&T::Percent) {
            e = Expr::Percent(Box::new(e));
        }
        Some(e)
    }

    /// Reference (single cell, `A1:B2` or `A:B`) after an optional sheet prefix.
    fn reference(&mut self, sheet: Option<Box<str>>, first: &str) -> Option<Expr> {
        if let Some(a) = parse_cell_ref(first) {
            if self.peek() == Some(&T::Colon) {
                if let Some(T::Ident(second)) = self.t.get(self.p + 1).cloned() {
                    if let Some(b) = parse_cell_ref(&second) {
                        self.p += 2;
                        return Some(Expr::Range(sheet, a, b));
                    }
                }
            }
            return Some(Expr::Ref(sheet, a));
        }
        // whole-column range
        let (c1, abs1) = parse_col_ref(first)?;
        if self.peek() == Some(&T::Colon) {
            if let Some(T::Ident(second)) = self.t.get(self.p + 1).cloned() {
                let (c2, abs2) = parse_col_ref(&second)?;
                self.p += 2;
                return Some(Expr::Range(
                    sheet,
                    CellRef { row: 1, col: c1, abs_row: true, abs_col: abs1 },
                    CellRef { row: MAX_ROW, col: c2, abs_row: true, abs_col: abs2 },
                ));
            }
        }
        None
    }

    fn primary(&mut self) -> Option<Expr> {
        match self.next()? {
            T::Num(v) => Some(Expr::Num(v)),
            T::Str(s) => Some(Expr::Str(s)),
            T::Err(e) => Some(Expr::Err(e)),
            T::LParen => {
                let e = self.expr()?;
                if !self.eat(&T::RParen) {
                    return None;
                }
                Some(e)
            }
            T::Quoted(sheet) => {
                if !self.eat(&T::Bang) {
                    return None;
                }
                match self.next()? {
                    T::Ident(id) => self.reference(Some(sheet.into_boxed_str()), &id),
                    _ => None,
                }
            }
            T::Ident(id) => {
                if self.peek() == Some(&T::LParen) {
                    self.p += 1;
                    let mut args = Vec::new();
                    if self.eat(&T::RParen) {
                        return Some(Expr::Func(id.to_ascii_uppercase().into_boxed_str(), args));
                    }
                    loop {
                        if matches!(self.peek(), Some(T::Comma) | Some(T::RParen)) {
                            args.push(Expr::Missing);
                        } else {
                            args.push(self.expr()?);
                        }
                        if self.eat(&T::Comma) {
                            if args.len() > 512 {
                                return None;
                            }
                            continue;
                        }
                        if self.eat(&T::RParen) {
                            break;
                        }
                        return None;
                    }
                    let name = id.to_ascii_uppercase();
                    // strip the prefix newer Excel versions add to newer functions
                    let name = name.strip_prefix("_XLFN.").unwrap_or(&name).to_string();
                    return Some(Expr::Func(name.into_boxed_str(), args));
                }
                if self.peek() == Some(&T::Bang) {
                    self.p += 1;
                    return match self.next()? {
                        T::Ident(r) => self.reference(Some(id.into_boxed_str()), &r),
                        _ => None,
                    };
                }
                match id.to_ascii_uppercase().as_str() {
                    "TRUE" => return Some(Expr::Bool(true)),
                    "FALSE" => return Some(Expr::Bool(false)),
                    _ => {}
                }
                self.reference(None, &id)
            }
            _ => None,
        }
    }
}

/// Parse a formula (without the leading `=`). `None` for syntax this evaluator does not support.
pub fn parse(src: &str) -> Option<Expr> {
    let src = src.trim();
    let src = src.strip_prefix('=').unwrap_or(src);
    if src.len() > 8192 {
        return None;
    }
    let toks = tokenize(src)?;
    if toks.is_empty() {
        return None;
    }
    let mut p = Parser { t: toks, p: 0, depth: 0 };
    let e = p.expr()?;
    if p.p != p.t.len() {
        return None;
    }
    Some(e)
}

// ---------------------------------------------------------------- evaluation

fn to_num(v: &Value) -> Result<f64, ErrKind> {
    match v {
        Value::Num(n) => Ok(*n),
        Value::Empty => Ok(0.0),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Str(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Err(ErrKind::Value);
            }
            if let Some(p) = t.strip_suffix('%') {
                return p.trim().replace(',', "").parse::<f64>().map(|x| x / 100.0).map_err(|_| ErrKind::Value);
            }
            t.replace(',', "").parse::<f64>().map_err(|_| ErrKind::Value)
        }
        Value::Err(e) => Err(*e),
    }
}

/// Text shown for a value when it is concatenated / used as a string.
pub fn to_text(v: &Value) -> Result<String, ErrKind> {
    Ok(match v {
        Value::Num(n) => numfmt::format_general(*n),
        Value::Empty => String::new(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Value::Str(s) => s.clone(),
        Value::Err(e) => return Err(*e),
    })
}

fn to_bool(v: &Value) -> Result<bool, ErrKind> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Num(n) => Ok(*n != 0.0),
        Value::Empty => Ok(false),
        Value::Str(s) => match s.to_ascii_uppercase().as_str() {
            "TRUE" => Ok(true),
            "FALSE" => Ok(false),
            _ => Err(ErrKind::Value),
        },
        Value::Err(e) => Err(*e),
    }
}

/// Excel ordering: numbers < text < booleans; text compares case-insensitively.
fn compare(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let rank = |v: &Value| match v {
        Value::Num(_) | Value::Empty => 0,
        Value::Str(_) => 1,
        Value::Bool(_) => 2,
        Value::Err(_) => 3,
    };
    // An empty cell compares as 0 against numbers and as "" against text.
    match (a, b) {
        (Value::Empty, Value::Str(s)) => return "".cmp(s.as_str()),
        (Value::Str(s), Value::Empty) => return s.as_str().cmp(""),
        (Value::Empty, Value::Bool(x)) => return false.cmp(x),
        (Value::Bool(x), Value::Empty) => return x.cmp(&false),
        _ => {}
    }
    let (ra, rb) = (rank(a), rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        _ => {
            let x = to_num(a).unwrap_or(0.0);
            let y = to_num(b).unwrap_or(0.0);
            x.partial_cmp(&y).unwrap_or(Equal)
        }
    }
}

/// `*` / `?` wildcard match, case-insensitive.
fn wildcard_match(pat: &[char], s: &[char]) -> bool {
    let (mut p, mut i) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while i < s.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == s[i]) {
            p += 1;
            i += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = p;
            mark = i;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

/// A SUMIF / COUNTIF criterion.
struct Criterion {
    op: Op,
    operand: Value,
    pattern: Option<Vec<char>>,
}

impl Criterion {
    fn new(v: &Value) -> Criterion {
        let (op, operand) = match v {
            Value::Str(s) => {
                let (op, rest) = if let Some(r) = s.strip_prefix("<=") {
                    (Op::Le, r)
                } else if let Some(r) = s.strip_prefix(">=") {
                    (Op::Ge, r)
                } else if let Some(r) = s.strip_prefix("<>") {
                    (Op::Ne, r)
                } else if let Some(r) = s.strip_prefix('<') {
                    (Op::Lt, r)
                } else if let Some(r) = s.strip_prefix('>') {
                    (Op::Gt, r)
                } else if let Some(r) = s.strip_prefix('=') {
                    (Op::Eq, r)
                } else {
                    (Op::Eq, s.as_str())
                };
                let operand = match rest.trim().parse::<f64>() {
                    Ok(n) => Value::Num(n),
                    Err(_) => match rest.to_ascii_uppercase().as_str() {
                        "TRUE" => Value::Bool(true),
                        "FALSE" => Value::Bool(false),
                        _ => Value::Str(rest.to_string()),
                    },
                };
                (op, operand)
            }
            other => (Op::Eq, other.clone()),
        };
        let pattern = match &operand {
            Value::Str(s) if matches!(op, Op::Eq | Op::Ne) && (s.contains('*') || s.contains('?')) => Some(s.to_lowercase().chars().collect()),
            _ => None,
        };
        Criterion { op, operand, pattern }
    }

    fn matches(&self, v: &Value) -> bool {
        use std::cmp::Ordering::*;
        if let Some(p) = &self.pattern {
            let hit = match v {
                Value::Str(s) => wildcard_match(p, &s.to_lowercase().chars().collect::<Vec<_>>()),
                _ => false,
            };
            return if self.op == Op::Eq { hit } else { !hit };
        }
        // Different types never match (except for "<>").
        let same_type = matches!((&self.operand, v), (Value::Num(_), Value::Num(_)) | (Value::Str(_), Value::Str(_)) | (Value::Bool(_), Value::Bool(_)));
        if !same_type {
            return self.op == Op::Ne;
        }
        let ord = compare(v, &self.operand);
        match self.op {
            Op::Eq => ord == Equal,
            Op::Ne => ord != Equal,
            Op::Lt => ord == Less,
            Op::Gt => ord == Greater,
            Op::Le => ord != Greater,
            Op::Ge => ord != Less,
            _ => false,
        }
    }
}

struct Ev<'a> {
    cells: &'a dyn Cells,
    dr: i32,
    dc: i32,
    depth: u32,
}

type Rect = (u32, u32, u32, u32);

impl<'a> Ev<'a> {
    fn rect(&self, a: &CellRef, b: &CellRef) -> Option<Rect> {
        let (r1, c1) = a.shifted(self.dr, self.dc)?;
        let (r2, c2) = b.shifted(self.dr, self.dc)?;
        Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    }

    /// Evaluate to a scalar. A multi-cell range used as a scalar yields its top-left cell.
    fn eval(&mut self, e: &Expr) -> Value {
        let cost = if matches!(e, Expr::Func(..)) { 6 } else { 1 };
        self.depth += cost;
        if self.depth > 2000 || !self.cells.enter(cost) {
            self.depth -= cost;
            return Value::Err(ErrKind::Value);
        }
        let v = self.eval_inner(e);
        self.cells.leave(cost);
        self.depth -= cost;
        v
    }

    fn eval_inner(&mut self, e: &Expr) -> Value {
        match e {
            Expr::Num(n) => Value::Num(*n),
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Err(k) => Value::Err(*k),
            Expr::Missing => Value::Empty,
            Expr::Ref(sheet, r) => match r.shifted(self.dr, self.dc) {
                Some((row, col)) => self.cells.cell(sheet.as_deref(), row, col),
                None => Value::Err(ErrKind::Ref),
            },
            Expr::Range(sheet, a, b) => match self.rect(a, b) {
                Some((r1, c1, _, _)) => self.cells.cell(sheet.as_deref(), r1, c1),
                None => Value::Err(ErrKind::Ref),
            },
            Expr::Neg(x) => match to_num(&self.eval(x)) {
                Ok(n) => Value::Num(-n),
                Err(k) => Value::Err(k),
            },
            Expr::Percent(x) => match to_num(&self.eval(x)) {
                Ok(n) => Value::Num(n / 100.0),
                Err(k) => Value::Err(k),
            },
            Expr::Bin(op, l, r) => {
                let a = self.eval(l);
                let b = self.eval(r);
                if let Value::Err(k) = a {
                    return Value::Err(k);
                }
                if let Value::Err(k) = b {
                    return Value::Err(k);
                }
                match op {
                    Op::Concat => match (to_text(&a), to_text(&b)) {
                        (Ok(x), Ok(y)) => Value::Str(x + &y),
                        (Err(k), _) | (_, Err(k)) => Value::Err(k),
                    },
                    Op::Eq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge => {
                        use std::cmp::Ordering::*;
                        let ord = compare(&a, &b);
                        Value::Bool(match op {
                            Op::Eq => ord == Equal,
                            Op::Ne => ord != Equal,
                            Op::Lt => ord == Less,
                            Op::Gt => ord == Greater,
                            Op::Le => ord != Greater,
                            _ => ord != Less,
                        })
                    }
                    _ => {
                        let (x, y) = match (to_num(&a), to_num(&b)) {
                            (Ok(x), Ok(y)) => (x, y),
                            (Err(k), _) | (_, Err(k)) => return Value::Err(k),
                        };
                        let r = match op {
                            Op::Add => x + y,
                            Op::Sub => x - y,
                            Op::Mul => x * y,
                            Op::Div => {
                                if y == 0.0 {
                                    return Value::Err(ErrKind::Div0);
                                }
                                x / y
                            }
                            _ => x.powf(y),
                        };
                        if r.is_finite() {
                            Value::Num(r)
                        } else {
                            Value::Err(ErrKind::Num)
                        }
                    }
                }
            }
            Expr::Func(name, args) => self.func(name, args),
        }
    }

    /// Feed every value of the arguments to `f`. Range members are flagged so callers can
    /// apply Excel's "text and booleans inside ranges are ignored" rule.
    fn each(&mut self, args: &[Expr], f: &mut dyn FnMut(Value, bool)) {
        for a in args {
            match a {
                Expr::Range(sheet, x, y) => match self.rect(x, y) {
                    Some((r1, c1, r2, c2)) => self.cells.visit(sheet.as_deref(), r1, c1, r2, c2, &mut |_, _, v| f(v, true)),
                    None => f(Value::Err(ErrKind::Ref), true),
                },
                Expr::Ref(..) => {
                    let v = self.eval(a);
                    f(v, true)
                }
                Expr::Missing => {}
                other => {
                    let v = self.eval(other);
                    f(v, false)
                }
            }
        }
    }

    /// Numeric values of the arguments, following SUM's coercion rules.
    fn numbers(&mut self, args: &[Expr]) -> Result<Vec<f64>, ErrKind> {
        let mut out = Vec::new();
        let mut err = None;
        self.each(args, &mut |v, from_range| match v {
            Value::Num(n) => out.push(n),
            Value::Err(k) => err = err.or(Some(k)),
            Value::Empty => {}
            Value::Bool(b) => {
                if !from_range {
                    out.push(if b { 1.0 } else { 0.0 })
                }
            }
            Value::Str(s) => {
                if !from_range {
                    match to_num(&Value::Str(s)) {
                        Ok(n) => out.push(n),
                        Err(k) => err = err.or(Some(k)),
                    }
                }
            }
        });
        match err {
            Some(k) => Err(k),
            None => Ok(out),
        }
    }

    fn num_arg(&mut self, args: &[Expr], i: usize, default: Option<f64>) -> Result<f64, ErrKind> {
        match args.get(i) {
            Some(Expr::Missing) | None => default.ok_or(ErrKind::Value),
            Some(a) => to_num(&self.eval(a)),
        }
    }

    fn text_arg(&mut self, args: &[Expr], i: usize) -> Result<String, ErrKind> {
        match args.get(i) {
            Some(a) => to_text(&self.eval(a)),
            None => Err(ErrKind::Value),
        }
    }

    fn range_arg(&self, args: &[Expr], i: usize) -> Option<(Option<Box<str>>, Rect)> {
        match args.get(i)? {
            Expr::Range(sheet, a, b) => Some((sheet.clone(), self.rect(a, b)?)),
            Expr::Ref(sheet, a) => {
                let (r, c) = a.shifted(self.dr, self.dc)?;
                Some((sheet.clone(), (r, c, r, c)))
            }
            _ => None,
        }
    }

    fn func(&mut self, name: &str, args: &[Expr]) -> Value {
        match self.func_inner(name, args) {
            Ok(v) => v,
            Err(k) => Value::Err(k),
        }
    }

    fn func_inner(&mut self, name: &str, args: &[Expr]) -> Result<Value, ErrKind> {
        let num = |v: f64| -> Result<Value, ErrKind> {
            if v.is_finite() {
                Ok(Value::Num(v))
            } else {
                Err(ErrKind::Num)
            }
        };
        match name {
            "SUM" => num(self.numbers(args)?.iter().sum()),
            "AVERAGE" | "AVG" => {
                let v = self.numbers(args)?;
                if v.is_empty() {
                    return Err(ErrKind::Div0);
                }
                num(v.iter().sum::<f64>() / v.len() as f64)
            }
            "MIN" => num(self.numbers(args)?.into_iter().fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.min(x)))).unwrap_or(0.0)),
            "MAX" => num(self.numbers(args)?.into_iter().fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x)))).unwrap_or(0.0)),
            "PRODUCT" => num(self.numbers(args)?.iter().product()),
            "COUNT" => {
                let mut n = 0usize;
                self.each(args, &mut |v, from_range| match v {
                    Value::Num(_) => n += 1,
                    Value::Bool(_) if !from_range => n += 1,
                    Value::Str(s) if !from_range && s.trim().parse::<f64>().is_ok() => n += 1,
                    _ => {}
                });
                Ok(Value::Num(n as f64))
            }
            "COUNTA" => {
                let mut n = 0usize;
                self.each(args, &mut |v, _| {
                    if v != Value::Empty {
                        n += 1
                    }
                });
                Ok(Value::Num(n as f64))
            }
            "COUNTBLANK" => {
                let (sheet, (r1, c1, r2, c2)) = self.range_arg(args, 0).ok_or(ErrKind::Value)?;
                let mut filled = 0u64;
                self.cells.visit(sheet.as_deref(), r1, c1, r2, c2, &mut |_, _, v| {
                    if !matches!(&v, Value::Empty) && v != Value::Str(String::new()) {
                        filled += 1
                    }
                });
                Ok(Value::Num(((r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64).saturating_sub(filled) as f64))
            }
            "IF" => {
                let cond = to_bool(&self.eval(args.first().ok_or(ErrKind::Value)?))?;
                let branch = if cond { args.get(1) } else { args.get(2) };
                Ok(match branch {
                    Some(Expr::Missing) => Value::Num(0.0),
                    Some(b) => self.eval(b),
                    None => Value::Bool(cond),
                })
            }
            "IFERROR" | "IFNA" => {
                let v = self.eval(args.first().ok_or(ErrKind::Value)?);
                let caught = match (&v, name) {
                    (Value::Err(ErrKind::NA), _) => true,
                    (Value::Err(_), "IFERROR") => true,
                    _ => false,
                };
                Ok(if caught {
                    match args.get(1) {
                        Some(a) => self.eval(a),
                        None => Value::Empty,
                    }
                } else {
                    v
                })
            }
            "AND" | "OR" => {
                let is_and = name == "AND";
                let mut acc = is_and;
                let mut err = None;
                let mut seen = false;
                self.each(args, &mut |v, from_range| {
                    let b = match &v {
                        Value::Empty => return,
                        Value::Str(_) if from_range => return,
                        other => to_bool(other),
                    };
                    match b {
                        Ok(b) => {
                            seen = true;
                            acc = if is_and { acc && b } else { acc || b };
                        }
                        Err(k) => err = err.or(Some(k)),
                    }
                });
                match err {
                    Some(k) => Err(k),
                    None if !seen => Err(ErrKind::Value),
                    None => Ok(Value::Bool(acc)),
                }
            }
            "NOT" => Ok(Value::Bool(!to_bool(&self.eval(args.first().ok_or(ErrKind::Value)?))?)),
            "TRUE" => Ok(Value::Bool(true)),
            "FALSE" => Ok(Value::Bool(false)),
            "NA" => Err(ErrKind::NA),
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" | "TRUNC" => {
                let v = self.num_arg(args, 0, None)?;
                let d = self.num_arg(args, 1, Some(0.0))?.trunc().clamp(-15.0, 15.0) as i32;
                let p = 10f64.powi(d);
                let r = match name {
                    "ROUND" => numfmt::round_half_away(v, d),
                    "ROUNDUP" => {
                        let x = v * p;
                        // tolerate representation error (e.g. 1.1*10 = 11.000000000000002)
                        let nearest = x.round();
                        if (x - nearest).abs() < x.abs() * 1e-12 {
                            nearest / p
                        } else {
                            (x.abs().ceil()).copysign(x) / p
                        }
                    }
                    _ => {
                        let x = v * p;
                        let nearest = x.round();
                        if (x - nearest).abs() < x.abs() * 1e-12 {
                            nearest / p
                        } else {
                            x.trunc() / p
                        }
                    }
                };
                num(r)
            }
            "INT" => num(self.num_arg(args, 0, None)?.floor()),
            "ABS" => num(self.num_arg(args, 0, None)?.abs()),
            "SQRT" => {
                let v = self.num_arg(args, 0, None)?;
                if v < 0.0 {
                    return Err(ErrKind::Num);
                }
                num(v.sqrt())
            }
            "POWER" => num(self.num_arg(args, 0, None)?.powf(self.num_arg(args, 1, None)?)),
            "MOD" => {
                let a = self.num_arg(args, 0, None)?;
                let b = self.num_arg(args, 1, None)?;
                if b == 0.0 {
                    return Err(ErrKind::Div0);
                }
                num(a - b * (a / b).floor())
            }
            "SUMIF" | "COUNTIF" | "AVERAGEIF" => {
                let (sheet, (r1, c1, r2, c2)) = self.range_arg(args, 0).ok_or(ErrKind::Value)?;
                let crit_v = self.eval(args.get(1).ok_or(ErrKind::Value)?);
                if let Value::Err(k) = crit_v {
                    return Err(k);
                }
                let crit = Criterion::new(&crit_v);
                let sum_range = if name != "COUNTIF" && args.len() > 2 { self.range_arg(args, 2) } else { None };
                let mut hits: Vec<(u32, u32, Value)> = Vec::new();
                self.cells.visit(sheet.as_deref(), r1, c1, r2, c2, &mut |r, c, v| {
                    if crit.matches(&v) {
                        hits.push((r, c, v));
                    }
                });
                if name == "COUNTIF" {
                    return Ok(Value::Num(hits.len() as f64));
                }
                let (mut sum, mut cnt) = (0.0f64, 0usize);
                for (r, c, v) in hits {
                    let v = match &sum_range {
                        Some((s_sheet, (sr1, sc1, _, _))) => self.cells.cell(s_sheet.as_deref(), sr1 + (r - r1), sc1 + (c - c1)),
                        None => v,
                    };
                    match v {
                        Value::Num(n) => {
                            sum += n;
                            cnt += 1;
                        }
                        Value::Err(k) => return Err(k),
                        _ => {}
                    }
                }
                if name == "AVERAGEIF" {
                    if cnt == 0 {
                        return Err(ErrKind::Div0);
                    }
                    return num(sum / cnt as f64);
                }
                num(sum)
            }
            "CONCATENATE" | "CONCAT" => {
                let mut out = String::new();
                let mut err = None;
                self.each(args, &mut |v, _| match to_text(&v) {
                    Ok(s) => out.push_str(&s),
                    Err(k) => err = err.or(Some(k)),
                });
                match err {
                    Some(k) => Err(k),
                    None => Ok(Value::Str(out)),
                }
            }
            "LEN" => Ok(Value::Num(self.text_arg(args, 0)?.chars().count() as f64)),
            "LEFT" | "RIGHT" => {
                let s: Vec<char> = self.text_arg(args, 0)?.chars().collect();
                let n = self.num_arg(args, 1, Some(1.0))?;
                if n < 0.0 {
                    return Err(ErrKind::Value);
                }
                let n = (n as usize).min(s.len());
                Ok(Value::Str(if name == "LEFT" { s[..n].iter().collect() } else { s[s.len() - n..].iter().collect() }))
            }
            "MID" => {
                let s: Vec<char> = self.text_arg(args, 0)?.chars().collect();
                let start = self.num_arg(args, 1, None)?;
                let n = self.num_arg(args, 2, None)?;
                if start < 1.0 || n < 0.0 {
                    return Err(ErrKind::Value);
                }
                let st = ((start as usize) - 1).min(s.len());
                let en = st.saturating_add(n as usize).min(s.len());
                Ok(Value::Str(s[st..en].iter().collect()))
            }
            "UPPER" => Ok(Value::Str(self.text_arg(args, 0)?.to_uppercase())),
            "LOWER" => Ok(Value::Str(self.text_arg(args, 0)?.to_lowercase())),
            "TRIM" => Ok(Value::Str(self.text_arg(args, 0)?.split(' ').filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" "))),
            "VALUE" => num(to_num(&self.eval(args.first().ok_or(ErrKind::Value)?))?),
            "TEXT" => {
                let v = self.eval(args.first().ok_or(ErrKind::Value)?);
                let code = self.text_arg(args, 1)?;
                let nf = numfmt::NumFormat::parse(&code);
                Ok(Value::Str(match v {
                    Value::Str(s) => nf.format_text(&s).text,
                    Value::Err(k) => return Err(k),
                    other => nf.format(to_num(&other)?, self.cells.date1904()).text,
                }))
            }
            "ISBLANK" => Ok(Value::Bool(self.eval(args.first().ok_or(ErrKind::Value)?) == Value::Empty)),
            "ISNUMBER" => Ok(Value::Bool(matches!(self.eval(args.first().ok_or(ErrKind::Value)?), Value::Num(_)))),
            "ISTEXT" => Ok(Value::Bool(matches!(self.eval(args.first().ok_or(ErrKind::Value)?), Value::Str(_)))),
            "ISERROR" | "ISERR" => Ok(Value::Bool(matches!(self.eval(args.first().ok_or(ErrKind::Value)?), Value::Err(_)))),
            "ISNA" => Ok(Value::Bool(matches!(self.eval(args.first().ok_or(ErrKind::Value)?), Value::Err(ErrKind::NA)))),
            "DATE" => {
                let y = self.num_arg(args, 0, None)?.trunc();
                let m = self.num_arg(args, 1, None)?.trunc();
                let d = self.num_arg(args, 2, None)?.trunc();
                if !(0.0..=9999.0).contains(&y) || m.abs() > 120_000.0 || d.abs() > 4_000_000.0 {
                    return Err(ErrKind::Num);
                }
                let y = if y < 1900.0 { y + 1900.0 } else { y };
                // normalise month overflow, then add days
                let months = (y as i64) * 12 + (m as i64 - 1);
                let (yy, mm) = (months.div_euclid(12) as i32, months.rem_euclid(12) as u32 + 1);
                let serial = numfmt::ymd_to_serial(yy, mm, 1, self.cells.date1904()) + d as i64 - 1;
                num(serial as f64)
            }
            "YEAR" | "MONTH" | "DAY" => {
                let v = self.num_arg(args, 0, None)?;
                if !(0.0..2_958_466.0).contains(&v) {
                    return Err(ErrKind::Num);
                }
                let (y, m, d, _) = numfmt::serial_to_ymd(v.floor() as i64, self.cells.date1904());
                Ok(Value::Num(match name {
                    "YEAR" => y as f64,
                    "MONTH" => m as f64,
                    _ => d as f64,
                }))
            }
            "VLOOKUP" => {
                let key = self.eval(args.first().ok_or(ErrKind::Value)?);
                if let Value::Err(k) = key {
                    return Err(k);
                }
                let (sheet, (r1, c1, r2, c2)) = self.range_arg(args, 1).ok_or(ErrKind::Value)?;
                let idx = self.num_arg(args, 2, None)?;
                if idx < 1.0 || c1 + idx as u32 - 1 > c2 {
                    return Err(ErrKind::Ref);
                }
                let approx = match args.get(3) {
                    Some(Expr::Missing) | None => true,
                    Some(a) => to_bool(&self.eval(a))?,
                };
                let mut found: Option<u32> = None;
                let mut done = false;
                self.cells.visit(sheet.as_deref(), r1, c1, r2, c1, &mut |r, _, v| {
                    if done {
                        return;
                    }
                    let ord = compare(&v, &key);
                    let same_type = std::mem::discriminant(&v) == std::mem::discriminant(&key);
                    if approx {
                        if same_type && ord != std::cmp::Ordering::Greater {
                            found = Some(r);
                        } else if same_type {
                            done = true;
                        }
                    } else if same_type && ord == std::cmp::Ordering::Equal {
                        found = Some(r);
                        done = true;
                    }
                });
                match found {
                    Some(r) => Ok(self.cells.cell(sheet.as_deref(), r, c1 + idx as u32 - 1)),
                    None => Err(ErrKind::NA),
                }
            }
            _ => Err(ErrKind::Name),
        }
    }
}

/// Evaluate a parsed formula. `(dr, dc)` shifts relative references (shared formulas).
pub fn eval(expr: &Expr, cells: &dyn Cells, dr: i32, dc: i32) -> Value {
    let mut ev = Ev { cells, dr, dc, depth: 0 };
    match ev.eval(expr) {
        // A formula that returns a reference to an empty cell shows 0.
        Value::Empty => Value::Num(0.0),
        v => v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Grid(HashMap<(u32, u32), Value>);

    impl Cells for Grid {
        fn cell(&self, _sheet: Option<&str>, row: u32, col: u32) -> Value {
            self.0.get(&(row, col)).cloned().unwrap_or(Value::Empty)
        }
        fn visit(&self, _sheet: Option<&str>, r1: u32, c1: u32, r2: u32, c2: u32, f: &mut dyn FnMut(u32, u32, Value)) {
            let mut keys: Vec<_> = self.0.keys().copied().filter(|(r, c)| *r >= r1 && *r <= r2 && *c >= c1 && *c <= c2).collect();
            keys.sort();
            for k in keys {
                f(k.0, k.1, self.0[&k].clone());
            }
        }
    }

    fn grid() -> Grid {
        let mut m = HashMap::new();
        // A1..A5 = 10,20,30,"x",TRUE ; B1..B5 = 1..5 ; C1 = "apple", C2 = "banana", C3 = "apricot"
        for (i, v) in [10.0, 20.0, 30.0].iter().enumerate() {
            m.insert((i as u32 + 1, 1), Value::Num(*v));
        }
        m.insert((4, 1), Value::Str("x".into()));
        m.insert((5, 1), Value::Bool(true));
        for i in 1..=5u32 {
            m.insert((i, 2), Value::Num(i as f64));
        }
        m.insert((1, 3), Value::Str("apple".into()));
        m.insert((2, 3), Value::Str("banana".into()));
        m.insert((3, 3), Value::Str("apricot".into()));
        Grid(m)
    }

    fn ev(f: &str) -> Value {
        let g = grid();
        match parse(f) {
            Some(e) => eval(&e, &g, 0, 0),
            None => Value::Err(ErrKind::Name),
        }
    }

    fn n(f: &str) -> f64 {
        match ev(f) {
            Value::Num(v) => v,
            other => panic!("{} -> {:?}", f, other),
        }
    }

    #[test]
    fn arithmetic() {
        assert_eq!(n("1+2*3"), 7.0);
        assert_eq!(n("(1+2)*3"), 9.0);
        assert_eq!(n("-2^2"), 4.0);
        assert_eq!(n("2^3^2"), 64.0);
        assert_eq!(n("10/4"), 2.5);
        assert_eq!(n("50%"), 0.5);
        assert_eq!(n("=A1*B2"), 20.0);
        assert_eq!(n("$A$1+A2"), 30.0);
        assert_eq!(n("1.5E2+.5"), 150.5);
        assert_eq!(n("\"3\"+4"), 7.0);
        assert_eq!(ev("1/0"), Value::Err(ErrKind::Div0));
        assert_eq!(ev("\"a\"+1"), Value::Err(ErrKind::Value));
        assert_eq!(n("Z99+1"), 1.0);
    }

    #[test]
    fn comparison_and_text() {
        assert_eq!(ev("1<2"), Value::Bool(true));
        assert_eq!(ev("\"a\"=\"A\""), Value::Bool(true));
        assert_eq!(ev("1<>1"), Value::Bool(false));
        assert_eq!(ev("\"a\"&1&TRUE"), Value::Str("a1TRUE".into()));
        assert_eq!(ev("\"say \"\"hi\"\"\""), Value::Str("say \"hi\"".into()));
        assert_eq!(ev("LEFT(C1,3)&MID(C2,2,3)&RIGHT(C3,2)"), Value::Str("appanaot".into()));
        assert_eq!(n("LEN(C2)"), 6.0);
        assert_eq!(ev("UPPER(C1)"), Value::Str("APPLE".into()));
        assert_eq!(ev("TEXT(1234.5,\"#,##0.00\")"), Value::Str("1,234.50".into()));
        assert_eq!(ev("TEXT(0.25,\"0%\")"), Value::Str("25%".into()));
        assert_eq!(ev("CONCATENATE(\"a\",1,C1)"), Value::Str("a1apple".into()));
    }

    #[test]
    fn aggregates() {
        assert_eq!(n("SUM(A1:A5)"), 60.0);
        assert_eq!(n("SUM(A1:A3,B1:B5,100)"), 175.0);
        assert_eq!(n("SUM(A:A)"), 60.0);
        assert_eq!(n("AVERAGE(A1:A3)"), 20.0);
        assert_eq!(n("MIN(A1:B5)"), 1.0);
        assert_eq!(n("MAX(A1:B5)"), 30.0);
        assert_eq!(n("COUNT(A1:A5)"), 3.0);
        assert_eq!(n("COUNTA(A1:A6)"), 5.0);
        assert_eq!(n("SUM(Sheet2!A1:A3)"), 60.0);
        assert_eq!(n("SUM('My Sheet'!A1:A3)"), 60.0);
        assert_eq!(n("SUM()"), 0.0);
        assert_eq!(ev("AVERAGE(D1:D5)"), Value::Err(ErrKind::Div0));
    }

    #[test]
    fn logic() {
        assert_eq!(n("IF(A1>5,1,2)"), 1.0);
        assert_eq!(n("IF(A1>50,1,2)"), 2.0);
        assert_eq!(ev("IF(A1>50,1)"), Value::Bool(false));
        assert_eq!(ev("IF(A1>=10,\"ok\",\"ng\")"), Value::Str("ok".into()));
        assert_eq!(n("IF(A1>5,IF(B1=1,100,200),300)"), 100.0);
        assert_eq!(n("IFERROR(1/0,-1)"), -1.0);
        assert_eq!(n("IFERROR(5,-1)"), 5.0);
        assert_eq!(ev("AND(A1>5,B1=1)"), Value::Bool(true));
        assert_eq!(ev("OR(A1>50,B1=2)"), Value::Bool(false));
        assert_eq!(ev("NOT(TRUE)"), Value::Bool(false));
        // the untaken branch must not be evaluated into an error
        assert_eq!(n("IF(TRUE,1,1/0)"), 1.0);
    }

    #[test]
    fn rounding() {
        assert_eq!(n("ROUND(2.5,0)"), 3.0);
        assert_eq!(n("ROUND(-2.5,0)"), -3.0);
        assert_eq!(n("ROUND(1.005,2)"), 1.01);
        assert_eq!(n("ROUND(1234.5,-2)"), 1200.0);
        assert_eq!(n("ROUNDUP(1.21,1)"), 1.3);
        assert_eq!(n("ROUNDUP(1.1,1)"), 1.1);
        assert_eq!(n("ROUNDDOWN(1.29,1)"), 1.2);
        assert_eq!(n("ROUNDDOWN(-1.29,1)"), -1.2);
        assert_eq!(n("INT(-1.5)"), -2.0);
        assert_eq!(n("ABS(-3)"), 3.0);
        assert_eq!(n("MOD(10,3)"), 1.0);
        assert_eq!(n("MOD(-1,3)"), 2.0);
        assert_eq!(ev("MOD(1,0)"), Value::Err(ErrKind::Div0));
    }

    #[test]
    fn conditional_aggregates() {
        assert_eq!(n("COUNTIF(A1:A5,\">=20\")"), 2.0);
        assert_eq!(n("COUNTIF(C1:C3,\"ap*\")"), 2.0);
        assert_eq!(n("COUNTIF(C1:C3,\"banana\")"), 1.0);
        assert_eq!(n("COUNTIF(A1:A5,10)"), 1.0);
        assert_eq!(n("SUMIF(A1:A5,\">10\")"), 50.0);
        assert_eq!(n("SUMIF(C1:C3,\"ap*\",B1:B3)"), 4.0);
        assert_eq!(n("SUMIF(A1:A3,\"<>20\",B1:B3)"), 4.0);
    }

    #[test]
    fn lookups_and_dates() {
        assert_eq!(ev("VLOOKUP(20,A1:C3,3,FALSE)"), Value::Str("banana".into()));
        assert_eq!(ev("VLOOKUP(25,A1:C3,3)"), Value::Str("banana".into()));
        assert_eq!(ev("VLOOKUP(99,A1:C3,3,FALSE)"), Value::Err(ErrKind::NA));
        assert_eq!(n("DATE(2026,1,15)"), 46037.0);
        assert_eq!(n("YEAR(46037)"), 2026.0);
        assert_eq!(n("MONTH(DATE(2025,14,1))"), 2.0);
    }

    #[test]
    fn shared_formula_offsets() {
        let g = grid();
        let e = parse("A1*B1").unwrap();
        assert_eq!(eval(&e, &g, 1, 0), Value::Num(40.0));
        assert_eq!(eval(&e, &g, 2, 0), Value::Num(90.0));
        let e = parse("$A$1*B1").unwrap();
        assert_eq!(eval(&e, &g, 2, 0), Value::Num(30.0));
        let e = parse("A1").unwrap();
        assert_eq!(eval(&e, &g, -5, 0), Value::Err(ErrKind::Ref));
    }

    #[test]
    fn unsupported_and_garbage() {
        assert_eq!(ev("NOSUCHFUNC(1)"), Value::Err(ErrKind::Name));
        for f in ["", "(", ")", "1+", "SUM(", "SUM(1,", "{1,2}", "A1:B", "'x", "\"x", "Table1[Col]", "1 2", "#BAD!", ",", "A1:", "!A1", "@A1", "((((((((((1))))))))))"] {
            let _ = ev(f);
        }
        let deep = "(".repeat(5000) + "1" + &")".repeat(5000);
        let _ = ev(&deep);
        let neg = "-".repeat(5000) + "1";
        let _ = ev(&neg);
        assert_eq!(n("((1))"), 1.0);
    }
}
