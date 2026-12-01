//! `a:txBody` -> [`Paragraph`]s with the full property cascade applied.

use std::sync::Arc;

use crate::ir::{Bullet, Color, FamilyId, FontRole, FontSpec, HAlign, LineSpacing, Paragraph, TextDir, TextSpan, VertAlign};
use crate::ooxml::{attr, attr_f64, child, children, elements, local};

use super::rid;
use super::shape::Render;
use super::style::{Bu, BuSize, Cascade, Reader, RunProps, Spc};
use super::N;

/// Per-text-body inputs that are not part of the list-style cascade.
pub(crate) struct TextEnv {
    pub default_color: Color,
    /// Table-style text properties (lower priority than explicit run / paragraph properties).
    pub table: RunProps,
    /// `normAutofit/@lnSpcReduction` as a fraction.
    pub ln_reduction: f32,
}

pub(crate) fn font_spec(rp: &RunProps, default_color: Color) -> FontSpec {
    FontSpec {
        latin: rp.latin.unwrap_or(FamilyId(0)),
        ea: rp.ea.unwrap_or(FamilyId(0)),
        cs: rp.cs.unwrap_or(FamilyId(0)),
        role: FontRole::Sans,
        size: rp.sz.unwrap_or(18.0),
        bold: rp.b.unwrap_or(false),
        italic: rp.i.unwrap_or(false),
        underline: rp.u.unwrap_or(false),
        strike: rp.strike.unwrap_or(false),
        color: rp.color.unwrap_or(default_color),
        vert_align: match rp.baseline {
            Some(b) if b > 0.0 => VertAlign::Superscript,
            Some(b) if b < 0.0 => VertAlign::Subscript,
            _ => VertAlign::Baseline,
        },
    }
}

fn roman(mut n: u32, upper: bool) -> String {
    const T: [(u32, &str); 13] = [(1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"), (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i")];
    let mut s = String::new();
    for (v, r) in T {
        while n >= v {
            s.push_str(r);
            n -= v;
        }
    }
    if upper {
        s.to_uppercase()
    } else {
        s
    }
}

fn alpha(n: u32, upper: bool) -> String {
    // a..z, aa..zz, aaa.. (PowerPoint repeats the letter)
    let n = n.max(1) - 1;
    let ch = ((if upper { b'A' } else { b'a' }) + (n % 26) as u8) as char;
    std::iter::repeat(ch).take((n / 26 + 1) as usize).collect()
}

/// Text of an automatic number for the given `a:buAutoNum/@type` scheme.
pub(crate) fn auto_number(scheme: &str, n: u32) -> String {
    let (kind, suffix) = ["ParenBoth", "ParenR", "Period", "Plain", "Minus"].iter().find_map(|s| scheme.strip_suffix(s).map(|k| (k, *s))).unwrap_or((scheme, "Period"));
    let core = match kind {
        "alphaLc" => alpha(n, false),
        "alphaUc" => alpha(n, true),
        "romanLc" => roman(n, false),
        "romanUc" => roman(n, true),
        k if k.starts_with("circleNum") => {
            return match n {
                1..=20 => char::from_u32(0x2460 + n - 1).map(|c| c.to_string()).unwrap_or_default(),
                _ => n.to_string(),
            }
        }
        _ => n.to_string(),
    };
    match suffix {
        "ParenBoth" => format!("({})", core),
        "ParenR" => format!("{})", core),
        "Plain" => core,
        "Minus" => format!("- {} -", core),
        _ => format!("{}.", core),
    }
}

/// Translate a bullet character from a symbol font (Wingdings, Symbol, private-use code points)
/// to a regular Unicode character. Returns `(text, keep_font)`.
pub(crate) fn map_bullet(ch: &str, font: Option<&str>) -> (String, bool) {
    let first = ch.chars().next().unwrap_or('•');
    let low = font.map(|f| f.to_ascii_lowercase()).unwrap_or_default();
    let symbolic = low.contains("wingdings") || low.contains("webdings") || low == "symbol" || low.contains("marlett");
    let cp = first as u32;
    let code = if (0xF000..=0xF0FF).contains(&cp) { cp - 0xF000 } else { cp };
    if !symbolic && !(0xF000..=0xF0FF).contains(&cp) {
        return (ch.to_string(), true);
    }
    let mapped = if low == "symbol" {
        match code {
            0xB7 => '•',
            0xD8 => '◊',
            0xA8 => '♦',
            0xAE => '→',
            0xDE => '⇒',
            0x2D => '−',
            _ => '•',
        }
    } else if low.contains("wingdings 2") {
        match code {
            0x50 | 0x52 => '✓',
            0x4F | 0x51 => '✗',
            0x97 => '•',
            0xA2 => '■',
            _ => '•',
        }
    } else if low.contains("wingdings 3") {
        match code {
            0x7D | 0x75 => '▶',
            0xE2 => '➔',
            _ => '▶',
        }
    } else {
        match code {
            0x6C | 0x9F | 0x77 => '●',
            0x6E | 0xA7 => '■',
            0x6F | 0x70 | 0xA8 => '□',
            0x71 | 0x72 => '❑',
            0x73 | 0x74 | 0x75 => '◆',
            0x76 => '❖',
            0xA1 => '○',
            0xA4 => '◉',
            0xD8 => '➢',
            0xE0 | 0xE8 | 0xF0 => '➔',
            0xFC => '✓',
            0xFB => '✗',
            0xFE => '☑',
            0x46 => '☞',
            0xAB | 0xAC => '★',
            _ => '•',
        }
    };
    (mapped.to_string(), false)
}

/// PowerPoint stores `algn` physically; for right-to-left paragraphs the IR expects start/end.
pub(crate) fn logical_align(algn: HAlign, rtl: bool) -> HAlign {
    match (algn, rtl) {
        (HAlign::Left, true) => HAlign::Right,
        (HAlign::Right, true) => HAlign::Left,
        (a, _) => a,
    }
}

impl<'r, 'd> Render<'r, 'd> {
    /// Build the paragraphs of a text body. Returns `(paragraphs, has visible text)`.
    pub(crate) fn paragraphs(&mut self, tx_body: N, casc: &mut Cascade, env: &TextEnv) -> (Vec<Paragraph>, bool) {
        let rd = Reader { cc: self.cc(), theme: self.theme };
        let mut out: Vec<Paragraph> = Vec::new();
        let mut has_text = false;
        let mut counters = [0u32; 9];
        let mut auto_state: [Option<(String, u32)>; 9] = Default::default();

        for p in children(tx_body, "p") {
            let ppr = child(p, "pPr");
            let lvl = ppr.and_then(|n| attr_f64(n, "lvl")).map(|v| v.max(0.0) as usize).unwrap_or(0).min(8);
            let mut pp = ppr.map(|n| rd.para(n)).unwrap_or_default();
            let mut base = ppr.and_then(|n| child(n, "defRPr")).map(|n| rd.run(n, self.ctx)).unwrap_or_default();
            {
                let l = casc.level(lvl);
                pp.fill_from(&l.p);
                base.fill_from(&env.table);
                base.fill_from(&l.r);
            }

            let mut spans: Vec<TextSpan> = Vec::new();
            let mut visible = false;
            for c in elements(p) {
                match local(c) {
                    "r" | "fld" => {
                        let rpr = child(c, "rPr");
                        let mut rp = rpr.map(|n| rd.run(n, self.ctx)).unwrap_or_default();
                        let link: Option<Arc<str>> = rpr
                            .and_then(|n| child(n, "hlinkClick"))
                            .and_then(|h| rid(h, "id"))
                            .and_then(|id| self.rels.get(id))
                            .filter(|r| r.external && !r.target.is_empty())
                            .map(|r| Arc::from(r.target.as_str()));
                        if link.is_some() {
                            if rp.color.is_none() {
                                rp.color = rd.cc.scheme("hlink");
                            }
                            if rp.u.is_none() {
                                rp.u = Some(true);
                            }
                        }
                        rp.fill_from(&base);
                        let mut text = String::new();
                        for t in children(c, "t") {
                            for d in t.children().filter(|d| d.is_text()) {
                                text.push_str(d.text().unwrap_or(""));
                            }
                        }
                        if local(c) == "fld" && attr(c, "type") == Some("slidenum") {
                            text = self.slide_no.to_string();
                        }
                        if text.is_empty() {
                            continue;
                        }
                        if rp.caps == Some(true) {
                            text = text.to_uppercase();
                        }
                        visible = true;
                        let highlight = rpr.and_then(|n| child(n, "highlight")).and_then(|h| rd.cc.first_in(Some(h), None));
                        spans.push(TextSpan { text, font: font_spec(&rp, env.default_color), highlight, link });
                    }
                    "br" => {
                        let mut rp = child(c, "rPr").map(|n| rd.run(n, self.ctx)).unwrap_or_default();
                        rp.fill_from(&base);
                        spans.push(TextSpan::new("\n", font_spec(&rp, env.default_color)));
                    }
                    _ => {}
                }
            }
            if spans.is_empty() {
                // Empty paragraph: its height comes from endParaRPr (or the level default).
                let mut rp = child(p, "endParaRPr").map(|n| rd.run(n, self.ctx)).unwrap_or_default();
                rp.fill_from(&base);
                spans.push(TextSpan::new("", font_spec(&rp, env.default_color)));
            }
            has_text |= visible;
            let first = spans[0].font;

            // ---- bullet / numbering
            let mut bullet: Option<Bullet> = None;
            if visible {
                match &pp.bullet {
                    Some(Bu::Auto { scheme, start }) => {
                        if auto_state[lvl].as_ref().map(|(s, st)| s == scheme && st == start) != Some(true) {
                            counters[lvl] = 0;
                            auto_state[lvl] = Some((scheme.clone(), *start));
                        }
                        let n = *start + counters[lvl];
                        counters[lvl] += 1;
                        for l in lvl + 1..9 {
                            auto_state[l] = None;
                            counters[l] = 0;
                        }
                        let mut bf = first;
                        bf.underline = false;
                        bf.strike = false;
                        bf.vert_align = VertAlign::Baseline;
                        if let Some(Some(c)) = pp.bu_color {
                            bf.color = c;
                        }
                        bullet = Some(Bullet { text: auto_number(scheme, n), font: Some(bf) });
                    }
                    other => {
                        for l in lvl..9 {
                            auto_state[l] = None;
                            counters[l] = 0;
                        }
                        if let Some(Bu::Char(ch)) = other {
                            let font_name = pp.bu_font.clone().flatten();
                            let (text, keep_font) = map_bullet(ch, font_name.as_deref());
                            let mut bf = first;
                            bf.bold = false;
                            bf.italic = false;
                            bf.underline = false;
                            bf.strike = false;
                            bf.vert_align = VertAlign::Baseline;
                            match (&font_name, keep_font) {
                                (Some(name), true) if !name.is_empty() => {
                                    bf.latin = self.ctx.family(name);
                                    bf.ea = FamilyId(0);
                                }
                                (Some(_), false) => {
                                    bf.latin = FamilyId(0);
                                    bf.ea = FamilyId(0);
                                }
                                _ => {}
                            }
                            match pp.bu_size {
                                Some(BuSize::Pct(pct)) => bf.size = first.size * pct,
                                Some(BuSize::Pts(v)) => bf.size = v,
                                _ => {}
                            }
                            if let Some(Some(c)) = pp.bu_color {
                                bf.color = c;
                            }
                            bullet = Some(Bullet { text, font: Some(bf) });
                        }
                    }
                }
            }

            let max_size = spans.iter().map(|s| s.font.size).fold(0.0f32, f32::max).max(1.0);
            let spc = |s: Option<Spc>| match s {
                Some(Spc::Pts(v)) => v,
                Some(Spc::Pct(p)) => p * max_size * 1.2,
                None => 0.0,
            };
            let rtl = pp.rtl == Some(true);
            let align = logical_align(pp.algn.unwrap_or_default(), rtl);
            out.push(Paragraph {
                spans,
                align,
                dir: if rtl { TextDir::Rtl } else { TextDir::Ltr },
                spacing: match pp.ln_spc {
                    Some(Spc::Pct(p)) => LineSpacing::Auto((p - env.ln_reduction).max(0.1)),
                    Some(Spc::Pts(v)) => LineSpacing::Exact(v),
                    None => LineSpacing::Auto((1.0 - env.ln_reduction).max(0.1)),
                },
                grid_pitch: 0.0,
                space_before: spc(pp.spc_bef),
                space_after: spc(pp.spc_aft),
                indent_left: pp.mar_l.unwrap_or(0.0).max(0.0),
                indent_right: 0.0,
                first_line_indent: pp.indent.unwrap_or(0.0),
                bullet,
                tab_width: pp.def_tab.filter(|t| *t > 1.0).unwrap_or(72.0),
            });
        }
        (out, has_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtl_alignment_becomes_logical() {
        assert_eq!(logical_align(HAlign::Right, true), HAlign::Left);
        assert_eq!(logical_align(HAlign::Left, true), HAlign::Right);
        assert_eq!(logical_align(HAlign::Center, true), HAlign::Center);
        assert_eq!(logical_align(HAlign::Right, false), HAlign::Right);
    }

    #[test]
    fn auto_numbers() {
        assert_eq!(auto_number("arabicPeriod", 3), "3.");
        assert_eq!(auto_number("arabicParenR", 12), "12)");
        assert_eq!(auto_number("arabicParenBoth", 1), "(1)");
        assert_eq!(auto_number("alphaLcPeriod", 2), "b.");
        assert_eq!(auto_number("alphaUcParenR", 27), "AA)");
        assert_eq!(auto_number("romanUcPeriod", 14), "XIV.");
        assert_eq!(auto_number("romanLcParenR", 4), "iv)");
        assert_eq!(auto_number("circleNumDbPlain", 2), "②");
        assert_eq!(auto_number("arabicPlain", 7), "7");
    }

    #[test]
    fn symbol_font_bullets_become_unicode() {
        assert_eq!(map_bullet("l", Some("Wingdings")), ("●".to_string(), false));
        assert_eq!(map_bullet("\u{F0D8}", None), ("➢".to_string(), false));
        assert_eq!(map_bullet("ü", Some("Wingdings")), ("✓".to_string(), false));
        assert_eq!(map_bullet("•", Some("Arial")), ("•".to_string(), true));
        assert_eq!(map_bullet("–", None), ("–".to_string(), true));
    }
}
