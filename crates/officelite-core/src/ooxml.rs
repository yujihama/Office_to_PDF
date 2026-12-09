//! Helpers shared by the three OOXML parsers: XML navigation, relationships,
//! theme colours, DrawingML colour resolution and unit conversions.

use roxmltree::{Document, Node};
use rustc_hash::FxHashMap;

use crate::ir::{Color, FontRole};
use crate::zip::{rels_path, resolve_target, Zip};

pub const EMU_PER_PT: f32 = 12700.0;

pub fn emu_to_pt(emu: f64) -> f32 {
    (emu / 12700.0) as f32
}
pub fn twips_to_pt(twips: f64) -> f32 {
    (twips / 20.0) as f32
}

// ---------------------------------------------------------------- XML navigation
//
// Element and attribute names are matched by *local name* only. This keeps lookups
// cheap and transparently supports both Transitional and Strict OOXML namespaces.

/// Parse an XML part. Returns `None` for malformed XML (DTDs are rejected, so no entity expansion attacks).
pub fn parse_xml(text: &str) -> Option<Document<'_>> {
    Document::parse(text).ok()
}

/// First child element with the given local name.
pub fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.is_element() && c.tag_name().name() == name)
}

/// Follow a path of child element names, e.g. `path(sp, &["spPr", "xfrm", "off"])`.
pub fn path<'a, 'i>(n: Node<'a, 'i>, names: &[&str]) -> Option<Node<'a, 'i>> {
    let mut cur = n;
    for name in names {
        cur = child(cur, name)?;
    }
    Some(cur)
}

/// All child elements with the given local name.
pub fn children<'a, 'i: 'a>(n: Node<'a, 'i>, name: &'a str) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    n.children().filter(move |c| c.is_element() && c.tag_name().name() == name)
}

/// All child elements.
pub fn elements<'a, 'i: 'a>(n: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> + 'a {
    n.children().filter(|c| c.is_element())
}

/// First descendant element with the given local name (document order).
pub fn descendant<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.descendants().find(|c| c.is_element() && c.tag_name().name() == name)
}

/// Local name of an element.
pub fn local<'a>(n: Node<'a, '_>) -> &'a str {
    n.tag_name().name()
}

/// Attribute by local name (namespace prefix ignored: `w:val`, `r:id`, `val` all match by their local part).
pub fn attr<'a>(n: Node<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name).map(|a| a.value())
}

pub fn attr_f64(n: Node, name: &str) -> Option<f64> {
    attr(n, name)?.trim().parse::<f64>().ok()
}

pub fn attr_i64(n: Node, name: &str) -> Option<i64> {
    let v = attr(n, name)?.trim();
    v.parse::<i64>().ok().or_else(|| v.parse::<f64>().ok().map(|f| f as i64))
}

/// OOXML boolean attribute (`1`, `true`, `on`). Missing attribute -> `None`.
pub fn attr_bool(n: Node, name: &str) -> Option<bool> {
    attr(n, name).map(|v| matches!(v, "1" | "true" | "on" | "t"))
}

/// Word-style toggle element (`<w:b/>`, `<w:b w:val="0"/>`): presence means true unless `val` says otherwise.
pub fn toggle(parent: Node, name: &str) -> Option<bool> {
    let el = child(parent, name)?;
    Some(!matches!(attr(el, "val"), Some("0") | Some("false") | Some("off") | Some("none")))
}

/// Concatenated text content of all descendant text nodes.
pub fn text_of(n: Node) -> String {
    let mut s = String::new();
    for d in n.descendants() {
        if d.is_text() {
            if let Some(t) = d.text() {
                s.push_str(t);
            }
        }
    }
    s
}

// ---------------------------------------------------------------- relationships

#[derive(Clone, Debug)]
pub struct Rel {
    pub rel_type: String,
    /// Resolved package path for internal targets, raw URL for external ones.
    pub target: String,
    pub external: bool,
}

/// Relationships of one part, keyed by relationship id.
#[derive(Default, Debug)]
pub struct Rels {
    map: FxHashMap<String, Rel>,
}

impl Rels {
    /// Load the `.rels` belonging to `part` (empty if there is none).
    pub fn load(zip: &Zip, part: &str) -> Rels {
        let mut map = FxHashMap::default();
        if let Some(text) = zip.read_text(&rels_path(part)) {
            if let Some(doc) = parse_xml(&text) {
                for r in elements(doc.root_element()) {
                    let (Some(id), Some(target)) = (attr(r, "Id"), attr(r, "Target")) else { continue };
                    let external = attr(r, "TargetMode") == Some("External");
                    let target = if external { target.to_string() } else { resolve_target(part, target) };
                    map.insert(id.to_string(), Rel { rel_type: attr(r, "Type").unwrap_or("").to_string(), target, external });
                }
            }
        }
        Rels { map }
    }

    pub fn get(&self, id: &str) -> Option<&Rel> {
        self.map.get(id)
    }

    /// Package path of an internal target.
    pub fn target(&self, id: &str) -> Option<&str> {
        self.map.get(id).filter(|r| !r.external).map(|r| r.target.as_str())
    }

    /// First internal relationship whose type URI ends with `suffix` (e.g. `"/slideLayout"`).
    pub fn first_of_type(&self, suffix: &str) -> Option<&str> {
        let mut found: Vec<&Rel> = self.map.values().filter(|r| !r.external && r.rel_type.ends_with(suffix)).collect();
        found.sort_by(|a, b| a.target.cmp(&b.target));
        found.first().map(|r| r.target.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Rel)> {
        self.map.iter().map(|(k, v)| (k.as_str(), v))
    }
}

// ---------------------------------------------------------------- theme

/// Colour scheme + font scheme of a DrawingML theme.
#[derive(Clone, Debug)]
pub struct Theme {
    colors: FxHashMap<String, Color>,
    pub major_latin: String,
    pub major_ea: String,
    pub minor_latin: String,
    pub minor_ea: String,
    /// Complex-script fonts (`a:cs`, or the Arabic per-script font when `a:cs` is empty).
    pub major_cs: String,
    pub minor_cs: String,
}

impl Default for Theme {
    fn default() -> Self {
        let mut colors = FxHashMap::default();
        for (k, v) in [
            ("dk1", "000000"),
            ("lt1", "FFFFFF"),
            ("dk2", "44546A"),
            ("lt2", "E7E6E6"),
            ("accent1", "4472C4"),
            ("accent2", "ED7D31"),
            ("accent3", "A5A5A5"),
            ("accent4", "FFC000"),
            ("accent5", "5B9BD5"),
            ("accent6", "70AD47"),
            ("hlink", "0563C1"),
            ("folHlink", "954F72"),
        ] {
            colors.insert(k.to_string(), Color::from_hex(v).unwrap());
        }
        Theme {
            colors,
            major_latin: String::new(),
            major_ea: String::new(),
            minor_latin: String::new(),
            minor_ea: String::new(),
            major_cs: String::new(),
            minor_cs: String::new(),
        }
    }
}

impl Theme {
    /// Parse a `theme1.xml` part. Missing pieces keep Office defaults.
    pub fn parse(xml: &str) -> Theme {
        let mut theme = Theme::default();
        let Some(doc) = parse_xml(xml) else { return theme };
        let root = doc.root_element();
        if let Some(scheme) = descendant(root, "clrScheme") {
            for c in elements(scheme) {
                let col = if let Some(s) = child(c, "srgbClr") {
                    attr(s, "val").and_then(Color::from_hex)
                } else if let Some(s) = child(c, "sysClr") {
                    attr(s, "lastClr").and_then(Color::from_hex).or_else(|| match attr(s, "val") {
                        Some("window") => Some(Color::WHITE),
                        _ => Some(Color::BLACK),
                    })
                } else {
                    None
                };
                if let Some(col) = col {
                    theme.colors.insert(local(c).to_string(), col);
                }
            }
        }
        if let Some(fs) = descendant(root, "fontScheme") {
            let read_cs = |parent: &str| -> String {
                let Some(p) = child(fs, parent) else { return String::new() };
                let cs = child(p, "cs").and_then(|n| attr(n, "typeface")).unwrap_or("").to_string();
                if !cs.is_empty() {
                    return cs;
                }
                children(p, "font").find(|f| attr(*f, "script") == Some("Arab")).and_then(|f| attr(f, "typeface")).unwrap_or("").to_string()
            };
            theme.major_cs = read_cs("majorFont");
            theme.minor_cs = read_cs("minorFont");
            let read = |parent: &str| -> (String, String) {
                let Some(p) = child(fs, parent) else { return (String::new(), String::new()) };
                let latin = child(p, "latin").and_then(|n| attr(n, "typeface")).unwrap_or("").to_string();
                let mut ea = child(p, "ea").and_then(|n| attr(n, "typeface")).unwrap_or("").to_string();
                if ea.is_empty() {
                    // Per-script fallbacks: prefer Japanese.
                    for f in children(p, "font") {
                        if attr(f, "script") == Some("Jpan") {
                            ea = attr(f, "typeface").unwrap_or("").to_string();
                        }
                    }
                }
                (latin, ea)
            };
            (theme.major_latin, theme.major_ea) = read("majorFont");
            (theme.minor_latin, theme.minor_ea) = read("minorFont");
        }
        theme
    }

    /// Look up a scheme colour (`accent1`, `tx1`, `bg2`, `dark1`, ... all aliases accepted).
    pub fn color(&self, key: &str) -> Option<Color> {
        let k = match key {
            "tx1" | "dark1" | "text1" => "dk1",
            "tx2" | "dark2" | "text2" => "dk2",
            "bg1" | "light1" | "background1" => "lt1",
            "bg2" | "light2" | "background2" => "lt2",
            "hyperlink" => "hlink",
            "followedHyperlink" => "folHlink",
            other => other,
        };
        self.colors.get(k).copied()
    }

    /// Resolve DrawingML theme font references (`+mj-lt`, `+mn-ea`, ...) to a concrete family name.
    pub fn resolve_font<'a>(&'a self, typeface: &'a str) -> &'a str {
        match typeface {
            "+mj-lt" => &self.major_latin,
            "+mn-lt" => &self.minor_latin,
            "+mj-ea" => &self.major_ea,
            "+mn-ea" => &self.minor_ea,
            "+mj-cs" => &self.major_cs,
            "+mn-cs" => &self.minor_cs,
            other => other,
        }
    }
}

// ---------------------------------------------------------------- colours

pub fn rgb_to_hsl(c: Color) -> (f32, f32, f32) {
    let (r, g, b) = (c.r, c.g, c.b);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if (max - min).abs() < 1e-6 {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h / 6.0, s, l)
}

pub fn hsl_to_rgb(h: f32, s: f32, l: f32, a: f32) -> Color {
    if s <= 1e-6 {
        return Color { r: l, g: l, b: l, a };
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f32| -> f32 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    Color { r: f(h + 1.0 / 3.0), g: f(h), b: f(h - 1.0 / 3.0), a }
}

/// Context for `phClr` (placeholder colour) substitution inside theme style matrices.
pub type PhColor = Option<Color>;

/// Resolve a DrawingML colour *choice element* (`srgbClr`, `schemeClr`, `sysClr`, `prstClr`, `scrgbClr`, `hslClr`)
/// including its child transforms (`lumMod`, `lumOff`, `tint`, `shade`, `alpha`, `satMod`).
pub fn resolve_color_node(node: Node, theme: &Theme, ph: PhColor) -> Option<Color> {
    let base = match local(node) {
        "srgbClr" => Color::from_hex(attr(node, "val")?)?,
        "schemeClr" => {
            let v = attr(node, "val")?;
            if v == "phClr" {
                ph?
            } else {
                theme.color(v)?
            }
        }
        "sysClr" => attr(node, "lastClr").and_then(Color::from_hex).unwrap_or(match attr(node, "val") {
            Some("window") => Color::WHITE,
            _ => Color::BLACK,
        }),
        "prstClr" => preset_color(attr(node, "val")?)?,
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
    let mut c = base;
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
            "satMod" => {
                let (h, s, l) = rgb_to_hsl(c);
                c = hsl_to_rgb(h, (s * v).clamp(0.0, 1.0), l, c.a);
            }
            "tint" => {
                c = Color { r: 1.0 - (1.0 - c.r) * v, g: 1.0 - (1.0 - c.g) * v, b: 1.0 - (1.0 - c.b) * v, a: c.a };
            }
            "shade" => {
                c = Color { r: c.r * v, g: c.g * v, b: c.b * v, a: c.a };
            }
            "alpha" => c.a = v.clamp(0.0, 1.0),
            _ => {}
        }
    }
    Some(c)
}

/// Resolve the colour inside a container such as `<a:solidFill>`, `<a:fillRef>`, `<a:gs>` or `<a:ln>`'s fill:
/// takes the first colour-choice child.
pub fn resolve_color_in(container: Option<Node>, theme: &Theme, ph: PhColor) -> Option<Color> {
    let container = container?;
    elements(container).find_map(|c| resolve_color_node(c, theme, ph))
}

/// Approximate a `<a:gradFill>` by the average of its stops (keeps flat-colour rendering cheap).
pub fn gradient_average(grad: Node, theme: &Theme, ph: PhColor) -> Option<Color> {
    let lst = child(grad, "gsLst")?;
    let cols: Vec<Color> = children(lst, "gs").filter_map(|gs| resolve_color_in(Some(gs), theme, ph)).collect();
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

fn preset_color(name: &str) -> Option<Color> {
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

/// SpreadsheetML / WordprocessingML tint (-1.0..=1.0) applied in HSL space.
pub fn apply_tint(c: Color, tint: f32) -> Color {
    if tint.abs() < 1e-5 {
        return c;
    }
    let (h, s, l) = rgb_to_hsl(c);
    let l = if tint < 0.0 { l * (1.0 + tint) } else { l * (1.0 - tint) + tint };
    hsl_to_rgb(h, s, l.clamp(0.0, 1.0), c.a)
}

// ---------------------------------------------------------------- fonts

/// Guess the generic role of a font family from its name (used only for fallback selection).
pub fn classify_font_role(family: &str) -> FontRole {
    let low = family.to_lowercase();
    const MONO: [&str; 9] = ["mono", "consolas", "courier", "menlo", "fira code", "等幅", "terminal", "lucida console", "source code"];
    const SERIF: [&str; 16] = [
        "mincho", "明朝", "serif", "times", "georgia", "cambria", "garamond", "century", "palatino", "book antiqua", "bookman", "song", "宋", "batang", "minion", "教科書",
    ];
    if MONO.iter().any(|k| low.contains(k)) {
        return FontRole::Mono;
    }
    if low.contains("sans") {
        return FontRole::Sans;
    }
    if SERIF.iter().any(|k| low.contains(k)) {
        return FontRole::Serif;
    }
    FontRole::Sans
}
