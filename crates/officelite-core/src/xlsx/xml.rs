//! Tiny zero-copy pull scanner for the big, regular XML parts (worksheets, shared strings).
//!
//! It yields borrowed slices of the input and never builds a tree, so a worksheet with
//! millions of cells is processed in a single linear pass with no per-node allocation.
//! Element and attribute names are reported by local name (namespace prefix stripped).

use std::borrow::Cow;

pub enum Tok<'a> {
    Start { name: &'a str, attrs: &'a str, empty: bool },
    End { name: &'a str },
    /// Character data, still escaped.
    Text(&'a str),
    /// CDATA content (literal).
    CData(&'a str),
    Eof,
}

pub struct Scanner<'a> {
    s: &'a str,
    pos: usize,
}

fn local(name: &str) -> &str {
    match name.rfind(':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

impl<'a> Scanner<'a> {
    pub fn new(s: &'a str) -> Scanner<'a> {
        Scanner { s, pos: 0 }
    }

    pub fn next(&mut self) -> Tok<'a> {
        let b = self.s.as_bytes();
        loop {
            if self.pos >= b.len() {
                return Tok::Eof;
            }
            if b[self.pos] != b'<' {
                let start = self.pos;
                let end = match self.s[start..].find('<') {
                    Some(i) => start + i,
                    None => b.len(),
                };
                self.pos = end;
                return Tok::Text(&self.s[start..end]);
            }
            let rest = &self.s[self.pos..];
            if rest.starts_with("<!--") {
                self.pos = match rest.find("-->") {
                    Some(i) => self.pos + i + 3,
                    None => b.len(),
                };
                continue;
            }
            if rest.starts_with("<![CDATA[") {
                let start = self.pos + 9;
                let end = match self.s[start..].find("]]>") {
                    Some(i) => start + i,
                    None => b.len(),
                };
                self.pos = (end + 3).min(b.len());
                return Tok::CData(&self.s[start..end]);
            }
            if rest.starts_with("<?") || rest.starts_with("<!") {
                self.pos = match rest.find('>') {
                    Some(i) => self.pos + i + 1,
                    None => b.len(),
                };
                continue;
            }
            // Find the end of the tag; '>' may legally appear inside quoted attribute values.
            let mut i = self.pos + 1;
            let mut quote = 0u8;
            while i < b.len() {
                let c = b[i];
                if quote != 0 {
                    if c == quote {
                        quote = 0;
                    }
                } else if c == b'"' || c == b'\'' {
                    quote = c;
                } else if c == b'>' {
                    break;
                }
                i += 1;
            }
            if i >= b.len() {
                self.pos = b.len();
                return Tok::Eof;
            }
            let inner = &self.s[self.pos + 1..i];
            self.pos = i + 1;
            if let Some(name) = inner.strip_prefix('/') {
                return Tok::End { name: local(name.trim()) };
            }
            let (inner, empty) = match inner.strip_suffix('/') {
                Some(x) => (x, true),
                None => (inner, false),
            };
            let name_end = inner.find(|c: char| c.is_ascii_whitespace()).unwrap_or(inner.len());
            return Tok::Start { name: local(&inner[..name_end]), attrs: &inner[name_end..], empty };
        }
    }

    /// Skip everything up to and including the end tag matching an already consumed start tag `name`.
    pub fn skip(&mut self, name: &str) {
        let mut depth = 1u32;
        loop {
            match self.next() {
                Tok::Start { name: n, empty, .. } => {
                    if n == name && !empty {
                        depth += 1;
                    }
                }
                Tok::End { name: n } => {
                    if n == name {
                        depth -= 1;
                        if depth == 0 {
                            return;
                        }
                    }
                }
                Tok::Eof => return,
                _ => {}
            }
        }
    }

    /// Unescaped text content up to the end tag `name` (nested elements are ignored, their text is kept).
    pub fn text(&mut self, name: &str) -> String {
        let mut out = String::new();
        loop {
            match self.next() {
                Tok::Text(t) => out.push_str(&unescape(t)),
                Tok::CData(t) => out.push_str(t),
                Tok::End { name: n } if n == name => return out,
                Tok::Eof => return out,
                _ => {}
            }
        }
    }
}

/// Iterate `name="value"` pairs of a raw attribute string. Names are local names, values still escaped.
pub struct Attrs<'a> {
    b: &'a str,
    pos: usize,
}

pub fn attrs(raw: &str) -> Attrs<'_> {
    Attrs { b: raw, pos: 0 }
}

impl<'a> Iterator for Attrs<'a> {
    type Item = (&'a str, &'a str);
    fn next(&mut self) -> Option<(&'a str, &'a str)> {
        let b = self.b.as_bytes();
        let mut i = self.pos;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let ns = i;
        while i < b.len() && b[i] != b'=' && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || ns == i {
            self.pos = b.len();
            return None;
        }
        let name = &self.b[ns..i];
        while i < b.len() && b[i] != b'"' && b[i] != b'\'' {
            i += 1;
        }
        if i >= b.len() {
            self.pos = b.len();
            return None;
        }
        let q = b[i];
        let vs = i + 1;
        i = vs;
        while i < b.len() && b[i] != q {
            i += 1;
        }
        let value = &self.b[vs..i.min(b.len())];
        self.pos = (i + 1).min(b.len());
        Some((local(name), value))
    }
}

/// Value of one attribute (still escaped).
pub fn attr<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
    attrs(raw).find(|(n, _)| *n == name).map(|(_, v)| v)
}

pub fn attr_f(raw: &str, name: &str) -> Option<f64> {
    attr(raw, name)?.trim().parse().ok()
}

pub fn attr_u(raw: &str, name: &str) -> Option<u32> {
    let v = attr(raw, name)?.trim();
    v.parse::<u32>().ok().or_else(|| v.parse::<f64>().ok().filter(|f| *f >= 0.0).map(|f| f as u32))
}

pub fn attr_bool(raw: &str, name: &str) -> Option<bool> {
    attr(raw, name).map(|v| matches!(v, "1" | "true" | "on"))
}

/// Resolve the five predefined entities and numeric character references.
pub fn unescape(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = ent.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Decode Excel's `_xHHHH_` escapes (used for control characters in strings).
pub fn decode_x_escapes(s: &mut String) {
    if !s.contains("_x") {
        return;
    }
    let src = std::mem::take(s);
    let b = src.as_bytes();
    let mut i = 0;
    let mut last = 0;
    while i + 7 <= b.len() {
        if b[i] == b'_' && b[i + 1] == b'x' && b[i + 6] == b'_' && b[i + 2..i + 6].iter().all(|c| c.is_ascii_hexdigit()) {
            s.push_str(&src[last..i]);
            let code = u32::from_str_radix(&src[i + 2..i + 6], 16).unwrap_or(0);
            match code {
                0x0D => {}
                0x0A => s.push('\n'),
                0x09 => s.push('\t'),
                c if c >= 0x20 => {
                    if let Some(ch) = char::from_u32(c) {
                        s.push(ch)
                    }
                }
                _ => {}
            }
            i += 7;
            last = i;
        } else {
            i += 1;
        }
    }
    s.push_str(&src[last..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_tags_text_and_attrs() {
        let mut sc = Scanner::new("<?xml version=\"1.0\"?><x:a p=\"1\" q='a>b'><!-- c --><b/>t&amp;x<![CDATA[<raw>]]></x:a>");
        match sc.next() {
            Tok::Start { name, attrs: a, empty } => {
                assert_eq!(name, "a");
                assert!(!empty);
                assert_eq!(attr(a, "p"), Some("1"));
                assert_eq!(attr(a, "q"), Some("a>b"));
                assert_eq!(attr(a, "zz"), None);
            }
            _ => panic!(),
        }
        assert!(matches!(sc.next(), Tok::Start { name: "b", empty: true, .. }));
        assert!(matches!(sc.next(), Tok::Text("t&amp;x")));
        assert!(matches!(sc.next(), Tok::CData("<raw>")));
        assert!(matches!(sc.next(), Tok::End { name: "a" }));
        assert!(matches!(sc.next(), Tok::Eof));
    }

    #[test]
    fn unescapes() {
        assert_eq!(unescape("a&lt;b&amp;&#65;&#x3042;&bogus;&"), "a<b&Aあ&bogus;&");
        let mut s = "a_x000D__x000A_b_x0041_".to_string();
        decode_x_escapes(&mut s);
        assert_eq!(s, "a\nbA");
    }

    #[test]
    fn truncated_input_terminates() {
        for src in ["<a", "<a b=\"", "<a><b", "</", "<!--", "<![CDATA[x", "&", "<a b=1>"] {
            let mut sc = Scanner::new(src);
            for _ in 0..10 {
                if matches!(sc.next(), Tok::Eof) {
                    break;
                }
            }
        }
    }
}
