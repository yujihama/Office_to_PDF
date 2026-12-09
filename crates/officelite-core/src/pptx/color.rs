//! DrawingML colour resolution with slide colour maps (`p:clrMap` / `p:clrMapOvr`).

use crate::ir::Color;
use crate::ooxml::{attr, attr_f64, child, children, elements, hsl_to_rgb, local, rgb_to_hsl, Theme};

use super::N;

const MAP_KEYS: [&str; 12] = ["bg1", "tx1", "bg2", "tx2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6", "hlink", "folHlink"];
const THEME_KEYS: [&str; 12] = ["lt1", "dk1", "lt2", "dk2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6", "hlink", "folHlink"];

/// Maps the logical colour names used on slides (`bg1`, `tx1`, ...) to theme slots (`lt1`, `dk1`, ...).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ClrMap([u8; 12]);

impl Default for ClrMap {
    fn default() -> Self {
        ClrMap([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11])
    }
}

impl ClrMap {
    /// Parse a `p:clrMap` / `a:overrideClrMapping` element.
    pub fn parse(n: N) -> ClrMap {
        let mut m = ClrMap::default();
        for (i, key) in MAP_KEYS.iter().enumerate() {
            if let Some(v) = attr(n, key) {
                if let Some(t) = THEME_KEYS.iter().position(|k| *k == v) {
                    m.0[i] = t as u8;
                }
            }
        }
        m
    }

    /// Colour-map override of a slide or layout (`p:clrMapOvr/a:overrideClrMapping`).
    pub fn parse_override(root: N) -> Option<ClrMap> {
        let ovr = child(root, "clrMapOvr")?;
        child(ovr, "overrideClrMapping").map(ClrMap::parse)
    }

    fn theme_key<'k>(&self, key: &'k str) -> &'k str {
        match MAP_KEYS.iter().position(|k| *k == key) {
            Some(i) => THEME_KEYS[self.0[i] as usize],
            None => key,
        }
    }
}

/// Everything needed to turn a colour element into RGBA.
#[derive(Clone, Copy)]
pub(crate) struct ColorCtx<'a> {
    pub theme: &'a Theme,
    pub map: &'a ClrMap,
}

fn preset(name: &str) -> Option<Color> {
    let hex = match name {
        "white" => "FFFFFF",
        "black" => "000000",
        "red" => "FF0000",
        "green" => "008000",
        "blue" => "0000FF",
        "yellow" => "FFFF00",
        "cyan" | "aqua" => "00FFFF",
        "magenta" | "fuchsia" => "FF00FF",
        "gray" | "grey" => "808080",
        "ltGray" | "lightGray" | "lightGrey" => "D3D3D3",
        "dkGray" | "darkGray" | "darkGrey" => "A9A9A9",
        "orange" => "FFA500",
        "purple" => "800080",
        "navy" => "000080",
        "teal" => "008080",
        "maroon" => "800000",
        "olive" => "808000",
        "silver" => "C0C0C0",
        "lime" => "00FF00",
        "darkRed" | "dkRed" => "8B0000",
        "darkBlue" | "dkBlue" => "00008B",
        "darkGreen" | "dkGreen" => "006400",
        "brown" => "A52A2A",
        "pink" => "FFC0CB",
        "gold" => "FFD700",
        _ => return None,
    };
    Color::from_hex(hex)
}

impl<'a> ColorCtx<'a> {
    /// Scheme colour by logical name (`tx1`, `accent3`, `dk2`, ...), colour map applied.
    pub fn scheme(&self, key: &str) -> Option<Color> {
        self.theme.color(self.map.theme_key(key))
    }

    /// Resolve a colour-choice element (`srgbClr`, `schemeClr`, `sysClr`, `prstClr`, `scrgbClr`, `hslClr`)
    /// including its transforms. `ph` substitutes `phClr`.
    pub fn node(&self, node: N, ph: Option<Color>) -> Option<Color> {
        let base = match local(node) {
            "srgbClr" => Color::from_hex(attr(node, "val")?)?,
            "schemeClr" => {
                let v = attr(node, "val")?;
                if v == "phClr" {
                    ph?
                } else {
                    self.scheme(v)?
                }
            }
            "sysClr" => attr(node, "lastClr").and_then(Color::from_hex).unwrap_or(match attr(node, "val") {
                Some("window") => Color::WHITE,
                _ => Color::BLACK,
            }),
            "prstClr" => preset(attr(node, "val")?)?,
            "scrgbClr" => {
                let p = |n: &str| (attr_f64(node, n).unwrap_or(0.0) / 100000.0) as f32;
                Color::rgb(p("r"), p("g"), p("b"))
            }
            "hslClr" => {
                let h = (attr_f64(node, "hue").unwrap_or(0.0) / 21_600_000.0) as f32;
                let s = (attr_f64(node, "sat").unwrap_or(0.0) / 100000.0) as f32;
                let l = (attr_f64(node, "lum").unwrap_or(0.0) / 100000.0) as f32;
                hsl_to_rgb(h, s, l, 1.0)
            }
            _ => return None,
        };
        Some(apply_transforms(base, node))
    }

    /// First colour-choice child of a container such as `a:solidFill`, `a:fillRef`, `a:gs`, `a:buClr`.
    pub fn first_in(&self, container: Option<N>, ph: Option<Color>) -> Option<Color> {
        elements(container?).find_map(|c| self.node(c, ph))
    }

    /// Flat approximation of a gradient: the average of its stops.
    pub fn gradient(&self, grad: N, ph: Option<Color>) -> Option<Color> {
        let lst = child(grad, "gsLst")?;
        let cols: Vec<Color> = children(lst, "gs").filter_map(|gs| self.first_in(Some(gs), ph)).collect();
        if cols.is_empty() {
            return None;
        }
        let n = cols.len() as f32;
        Some(Color {
            r: cols.iter().map(|c| c.r).sum::<f32>() / n,
            g: cols.iter().map(|c| c.g).sum::<f32>() / n,
            b: cols.iter().map(|c| c.b).sum::<f32>() / n,
            a: cols.iter().map(|c| c.a).sum::<f32>() / n,
        })
    }

    /// Solid-colour reading of a fill element (`solidFill`, `gradFill`, `pattFill`). `None` for anything else.
    pub fn fill_element(&self, el: N, ph: Option<Color>) -> Option<Color> {
        match local(el) {
            "solidFill" => self.first_in(Some(el), ph),
            "gradFill" => self.gradient(el, ph),
            "pattFill" => {
                let fg = self.first_in(child(el, "fgClr"), ph);
                let bg = self.first_in(child(el, "bgClr"), ph);
                match (fg, bg) {
                    (Some(f), Some(b)) => Some(mix(f, b, 0.5)),
                    (f, b) => f.or(b),
                }
            }
            _ => None,
        }
    }
}

pub(crate) fn mix(a: Color, b: Color, t: f32) -> Color {
    Color { r: a.r + (b.r - a.r) * t, g: a.g + (b.g - a.g) * t, b: a.b + (b.b - a.b) * t, a: a.a + (b.a - a.a) * t }
}

fn to_linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// DrawingML tint: keep `keep` of the colour and blend the rest towards white.
/// Office does this in linear light, which is why "accent 1, lighter 40 %" looks paler than a naive mix.
pub(crate) fn tint(c: Color, keep: f32) -> Color {
    let f = |v: f32| to_srgb(to_linear(v) * keep + (1.0 - keep));
    Color { r: f(c.r), g: f(c.g), b: f(c.b), a: c.a }
}

/// DrawingML shade: keep `keep` of the colour and blend the rest towards black (linear light).
pub(crate) fn shade(c: Color, keep: f32) -> Color {
    let f = |v: f32| to_srgb(to_linear(v) * keep);
    Color { r: f(c.r), g: f(c.g), b: f(c.b), a: c.a }
}

fn apply_transforms(mut c: Color, node: N) -> Color {
    for t in elements(node) {
        let v = (attr_f64(t, "val").unwrap_or(100000.0) / 100000.0) as f32;
        match local(t) {
            "lumMod" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb(h, s, (l * v).clamp(0.0, 1.0), c.a);
            }
            "lumOff" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb(h, s, (l + v).clamp(0.0, 1.0), c.a);
            }
            "lum" => {
                let (h, s, _) = rgb_to_hsl(c);
                c = hsl_to_rgb(h, s, v.clamp(0.0, 1.0), c.a);
            }
            "satMod" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb(h, (s * v).clamp(0.0, 1.0), l, c.a);
            }
            "satOff" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb(h, (s + v).clamp(0.0, 1.0), l, c.a);
            }
            "hueMod" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb((h * v).fract(), s, l, c.a);
            }
            "hueOff" => {
                let (h, s, l) = rgb_to_hsl(c);
                let off = (attr_f64(t, "val").unwrap_or(0.0) / 21_600_000.0) as f32;
                c = hsl_to_rgb((h + off).rem_euclid(1.0), s, l, c.a);
            }
            "tint" => c = tint(c, v),
            "shade" => c = shade(c, v),
            "alpha" => c.a = v.clamp(0.0, 1.0),
            "alphaMod" => c.a = (c.a * v).clamp(0.0, 1.0),
            "alphaOff" => c.a = (c.a + v).clamp(0.0, 1.0),
            "gray" => {
                let g = c.luminance();
                c = Color { r: g, g, b: g, a: c.a };
            }
            "inv" => c = Color { r: 1.0 - c.r, g: 1.0 - c.g, b: 1.0 - c.b, a: c.a },
            "comp" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb((h + 0.5).fract(), s, l, c.a);
            }
            _ => {}
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ooxml::parse_xml;

    #[test]
    fn colour_map_swaps_dark_and_light() {
        let theme = Theme::default();
        let doc = parse_xml(r#"<m bg1="dk1" tx1="lt1" bg2="dk2" tx2="lt2"/>"#).unwrap();
        let map = ClrMap::parse(doc.root_element());
        let cc = ColorCtx { theme: &theme, map: &map };
        assert_eq!(cc.scheme("bg1"), Some(Color::BLACK));
        assert_eq!(cc.scheme("tx1"), Some(Color::WHITE));
        assert_eq!(cc.scheme("dk1"), Some(Color::BLACK));
    }

    #[test]
    fn transforms_apply_in_order() {
        let theme = Theme::default();
        let map = ClrMap::default();
        let cc = ColorCtx { theme: &theme, map: &map };
        let doc = parse_xml(r#"<srgbClr val="FF0000"><tint val="50000"/><alpha val="40000"/></srgbClr>"#).unwrap();
        let c = cc.node(doc.root_element(), None).unwrap();
        // tint works in linear light: half of black-to-white is sRGB 0.735, not 0.5
        assert!((c.r - 1.0).abs() < 1e-3 && (c.g - 0.7354).abs() < 2e-3 && (c.a - 0.4).abs() < 1e-4);
        // the classic Office 2007 table banding colour: 4F81BD tinted 40 % = D0D8E8
        let t = tint(Color::from_hex("4F81BD").unwrap(), 0.4);
        assert_eq!(((t.r * 255.0).round() as u8, (t.g * 255.0).round() as u8, (t.b * 255.0).round() as u8), (0xD0, 0xD8, 0xE8));
        let doc = parse_xml(r#"<schemeClr val="phClr"/>"#).unwrap();
        assert_eq!(cc.node(doc.root_element(), Some(Color::WHITE)), Some(Color::WHITE));
        assert_eq!(cc.node(doc.root_element(), None), None);
    }
}
