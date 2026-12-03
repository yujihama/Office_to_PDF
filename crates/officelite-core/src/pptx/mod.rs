//! PresentationML (`.pptx`) parser: one [`Page`] per visible slide, at the exact slide size.
//!
//! Layouts, masters and themes are parsed once and reduced to owned style tables
//! ([`style::StyleCtx`]); each slide is then rendered in a single pass:
//! master shapes -> layout shapes -> slide shapes.

mod chart;
mod color;
mod geom;
mod shape;
mod style;
mod table;
mod text;

use std::sync::Arc;

use roxmltree::Document;
use rustc_hash::FxHashMap;

use crate::fonts::FontCtx;
use crate::image::ImageSource;
use crate::ir::{Cmd, Color, Page};
use crate::ooxml::{attr_bool, attr_f64, child, children, elements, emu_to_pt, local, parse_xml, path, Rels, Theme};
use crate::zip::Zip;
use crate::{EmitFn, Error, Options, ParseCtl};

use color::{ClrMap, ColorCtx};
use shape::{Render, Xf};
use style::StyleCtx;

/// Node whose document and source text share one lifetime.
pub(crate) type N<'a> = roxmltree::Node<'a, 'a>;

/// Relationship-namespace attribute (`r:id`, `r:embed`, ...) - needed where a plain attribute
/// with the same local name exists (e.g. `<p:sldId id="256" r:id="rId2"/>`).
pub(crate) fn rid<'a>(n: N<'a>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name && a.namespace().map(|ns| ns.contains("elationships")).unwrap_or(false)).map(|a| a.value())
}

pub(crate) struct Master<'d> {
    pub rels: Rels,
    pub doc: Option<&'d Document<'d>>,
    pub theme: Theme,
    pub ln_w: [f32; 3],
    pub map: ClrMap,
    /// `a:fmtScheme` of the theme (fill / line / background style lists for `fillRef` etc.).
    pub fmt: Option<N<'d>>,
}

pub(crate) struct Layout<'d> {
    pub rels: Rels,
    pub doc: Option<&'d Document<'d>>,
    pub master: Option<usize>,
    pub map_ovr: Option<ClrMap>,
    pub show_master_sp: bool,
}

pub(crate) struct Deck<'d> {
    pub zip: &'d Zip<'d>,
    pub masters: Vec<Master<'d>>,
    pub layouts: Vec<Layout<'d>>,
    pub default_text: Option<N<'d>>,
    pub table_styles: Option<&'d Document<'d>>,
}

pub(crate) type ImageCache = FxHashMap<String, Option<Arc<ImageSource>>>;

struct SlideRef {
    part: String,
    rels: Rels,
    layout: Option<usize>,
}

fn slide_number(name: &str) -> u32 {
    name.trim_end_matches(".xml").chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect::<String>().parse().unwrap_or(0)
}

fn is_east_asian_lang(tag: &str) -> bool {
    let low = tag.to_ascii_lowercase();
    ["ja", "zh", "ko"].iter().any(|p| low == *p || low.starts_with(&format!("{}-", p)))
}

/// East Asian language of the presentation (`ja-JP`, `zh-CN`, `zh-TW`, `ko-KR`, ...), taken from
/// `p:defaultTextStyle//a:defRPr/@altLang` or `@lang`. Used to choose Chinese / Japanese / Korean glyph styles.
pub fn east_asian_lang(zip: &Zip) -> Option<String> {
    let part = if zip.contains("ppt/presentation.xml") { "ppt/presentation.xml".to_string() } else { Rels::load(zip, "").first_of_type("/officeDocument")?.to_string() };
    let text = zip.read_text(&part)?;
    let doc = parse_xml(&text)?;
    let dts = child(doc.root_element(), "defaultTextStyle")?;
    let rprs: Vec<N> = dts.descendants().filter(|n| n.is_element() && local(*n) == "defRPr").collect();
    for key in ["altLang", "lang"] {
        if let Some(v) = rprs.iter().filter_map(|n| crate::ooxml::attr(*n, key)).find(|v| is_east_asian_lang(v)) {
            return Some(v.to_string());
        }
    }
    None
}

pub fn convert(zip: &Zip, ctx: &mut FontCtx, _opts: &Options, ctl: &ParseCtl, emit: &mut EmitFn) -> Result<(), Error> {
    // ---- presentation part
    let pres_part = if zip.contains("ppt/presentation.xml") {
        "ppt/presentation.xml".to_string()
    } else {
        Rels::load(zip, "").first_of_type("/officeDocument").map(|s| s.to_string()).ok_or_else(|| Error::Malformed("presentation part not found".into()))?
    };
    // A damaged presentation part is not fatal: fall back to the default slide size and to the
    // slides found in the package.
    let pres_text = zip.read_text(&pres_part).unwrap_or_default();
    let pres_doc = parse_xml(&pres_text).or_else(|| parse_xml("<presentation/>")).ok_or_else(|| Error::Malformed("presentation part is not valid XML".into()))?;
    let pres_rels = Rels::load(zip, &pres_part);
    let pres = pres_doc.root_element();

    let (mut slide_w, mut slide_h) = (720.0f32, 540.0f32);
    if let Some(sz) = child(pres, "sldSz") {
        if let (Some(cx), Some(cy)) = (attr_f64(sz, "cx"), attr_f64(sz, "cy")) {
            if cx > 0.0 && cy > 0.0 {
                slide_w = emu_to_pt(cx);
                slide_h = emu_to_pt(cy);
            }
        }
    }
    let first_no = attr_f64(pres, "firstSlideNum").map(|v| v as i64).unwrap_or(1);

    // ---- slide order
    let mut slide_parts: Vec<String> = Vec::new();
    if let Some(lst) = child(pres, "sldIdLst") {
        for s in children(lst, "sldId") {
            if let Some(t) = rid(s, "id").and_then(|id| pres_rels.target(id)) {
                slide_parts.push(t.to_string());
            }
        }
    }
    if slide_parts.is_empty() {
        let mut found: Vec<String> = zip.names().filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml")).map(|s| s.to_string()).collect();
        found.sort_by_key(|n| slide_number(n));
        slide_parts = found;
    }

    // ---- which layouts / masters / themes are needed
    let mut layout_names: Vec<String> = Vec::new();
    let mut slides: Vec<SlideRef> = Vec::with_capacity(slide_parts.len());
    for part in slide_parts {
        let rels = Rels::load(zip, &part);
        let layout = rels.first_of_type("/slideLayout").map(|l| match layout_names.iter().position(|n| n == l) {
            Some(i) => i,
            None => {
                layout_names.push(l.to_string());
                layout_names.len() - 1
            }
        });
        slides.push(SlideRef { part, rels, layout });
    }
    let layout_rels: Vec<Rels> = layout_names.iter().map(|n| Rels::load(zip, n)).collect();
    let mut master_names: Vec<String> = Vec::new();
    let layout_master: Vec<Option<usize>> = layout_rels
        .iter()
        .map(|r| {
            r.first_of_type("/slideMaster").map(|m| match master_names.iter().position(|n| n == m) {
                Some(i) => i,
                None => {
                    master_names.push(m.to_string());
                    master_names.len() - 1
                }
            })
        })
        .collect();

    // Texts first, documents second: the documents borrow the texts.
    let layout_texts: Vec<Option<String>> = layout_names.iter().map(|n| zip.read_text(n)).collect();
    let master_texts: Vec<Option<String>> = master_names.iter().map(|n| zip.read_text(n)).collect();
    let layout_docs: Vec<Option<Document>> = layout_texts.iter().map(|t| t.as_deref().and_then(parse_xml)).collect();
    let master_docs: Vec<Option<Document>> = master_texts.iter().map(|t| t.as_deref().and_then(parse_xml)).collect();
    let table_styles_text = zip.read_text("ppt/tableStyles.xml").filter(|t| t.contains("tblStyle "));
    let table_styles_doc = table_styles_text.as_deref().and_then(parse_xml);

    let master_rels: Vec<Rels> = master_names.iter().map(|n| Rels::load(zip, n)).collect();
    let theme_texts: Vec<Option<String>> = master_rels.iter().map(|r| r.first_of_type("/theme").and_then(|t| zip.read_text(t))).collect();
    let theme_docs: Vec<Option<Document>> = theme_texts.iter().map(|t| t.as_deref().and_then(parse_xml)).collect();
    let mut masters: Vec<Master> = Vec::with_capacity(master_names.len());
    for (i, rels) in master_rels.into_iter().enumerate() {
        let (theme, ln_w) = match &theme_texts[i] {
            Some(t) => (Theme::parse(t), style::theme_line_widths(t)),
            None => (Theme::default(), [0.75, 1.5, 2.25]),
        };
        let fmt = theme_docs[i].as_ref().and_then(|d| crate::ooxml::descendant(d.root_element(), "fmtScheme"));
        let doc = master_docs[i].as_ref();
        let map = doc.and_then(|d| child(d.root_element(), "clrMap")).map(ClrMap::parse).unwrap_or_default();
        masters.push(Master { rels, doc, theme, ln_w, map, fmt });
    }
    let mut layouts: Vec<Layout> = Vec::with_capacity(layout_names.len());
    for (i, rels) in layout_rels.into_iter().enumerate() {
        let doc = layout_docs[i].as_ref();
        let root = doc.map(|d| d.root_element());
        layouts.push(Layout {
            rels,
            doc,
            master: layout_master[i],
            map_ovr: root.and_then(ClrMap::parse_override),
            show_master_sp: root.and_then(|r| attr_bool(r, "showMasterSp")).unwrap_or(true),
        });
    }
    let deck = Deck { zip, masters, layouts, default_text: child(pres, "defaultTextStyle"), table_styles: table_styles_doc.as_ref() };

    let fallback_theme = Theme::default();
    let empty_rels = Rels::default();
    let mut style_cache: Vec<Option<StyleCtx>> = (0..deck.layouts.len() + 1).map(|_| None).collect();
    let mut images: ImageCache = FxHashMap::default();

    for (index, slide) in slides.iter().enumerate() {
        if ctl.done() {
            break;
        }
        let Some(text) = zip.read_text(&slide.part) else { continue };
        let Some(doc) = parse_xml(&text) else { continue };
        let root = doc.root_element();
        if attr_bool(root, "show") == Some(false) {
            continue;
        }
        let layout = slide.layout.map(|i| &deck.layouts[i]);
        let master = layout.and_then(|l| l.master).map(|i| &deck.masters[i]);
        let theme = master.map(|m| &m.theme).unwrap_or(&fallback_theme);
        let ln_w = master.map(|m| m.ln_w).unwrap_or([0.75, 1.5, 2.25]);
        let fmt = master.and_then(|m| m.fmt);
        let master_root = master.and_then(|m| m.doc).map(|d| d.root_element());
        let layout_root = layout.and_then(|l| l.doc).map(|d| d.root_element());

        // Style tables: cached per layout unless the slide overrides the colour map.
        let slide_map = ClrMap::parse_override(root);
        let base_map = layout.and_then(|l| l.map_ovr).or(master.map(|m| m.map)).unwrap_or_default();
        let own_style;
        let style: &StyleCtx = match slide_map {
            Some(map) if map != base_map => {
                own_style = StyleCtx::build(master_root, layout_root, deck.default_text, theme, map, ctx);
                &own_style
            }
            _ => {
                let slot = slide.layout.unwrap_or(deck.layouts.len());
                if style_cache[slot].is_none() {
                    style_cache[slot] = Some(StyleCtx::build(master_root, layout_root, deck.default_text, theme, base_map, ctx));
                }
                style_cache[slot].as_ref().unwrap()
            }
        };
        // Master and layout shapes use their own colour maps.
        let master_map = master.map(|m| m.map).unwrap_or_default();

        let mut page = Page::new(slide_w, slide_h);
        page.background = Some(Color::WHITE);
        let slide_no = (first_no + index as i64).max(0) as u32;

        // ---- background: slide, then layout, then master
        {
            let candidates: [(Option<N>, &ClrMap, &Rels); 3] =
                [(Some(root), &style.map, &slide.rels), (layout_root, &base_map, layout.map(|l| &l.rels).unwrap_or(&empty_rels)), (master_root, &master_map, master.map(|m| &m.rels).unwrap_or(&empty_rels))];
            for (r, map, rels) in candidates {
                let Some(bg) = r.and_then(|r| path(r, &["cSld", "bg"])) else { continue };
                let cc = ColorCtx { theme, map };
                if let Some(pr) = child(bg, "bgPr") {
                    for f in elements(pr) {
                        match local(f) {
                            "solidFill" | "gradFill" | "pattFill" => {
                                if let Some(c) = cc.fill_element(f, None) {
                                    page.background = Some(Color { a: 1.0, ..c });
                                }
                            }
                            "blipFill" => {
                                let img = child(f, "blip").and_then(|b| rid(b, "embed")).and_then(|id| rels.target(id)).and_then(|t| shape::load_image(zip, &mut images, t));
                                if let Some(image) = img {
                                    page.cmds.push(Cmd::Image { x: 0.0, y: 0.0, w: slide_w, h: slide_h, image, crop: shape::src_rect(child(f, "srcRect")) });
                                }
                            }
                            _ => continue,
                        }
                        break;
                    }
                } else if let Some(r) = child(bg, "bgRef") {
                    let ph = cc.first_in(Some(r), None);
                    let idx = attr_f64(r, "idx").unwrap_or(0.0) as usize;
                    let styled = shape::style_list_fill(master.and_then(|m| m.fmt), idx, &cc, ph);
                    if let Some(c) = styled.unwrap_or(ph) {
                        page.background = Some(Color { a: 1.0, ..c });
                    }
                }
                break;
            }
        }

        let show_master = attr_bool(root, "showMasterSp").unwrap_or(true);
        let xf = Xf::identity();
        // ---- master shapes (non-placeholders)
        if show_master && layout.map(|l| l.show_master_sp).unwrap_or(true) {
            if let (Some(m), Some(tree)) = (master, master_root.and_then(|r| path(r, &["cSld", "spTree"]))) {
                let mut r = Render { deck: &deck, style, map: &master_map, theme, ln_w, fmt, rels: &m.rels, images: &mut images, ctx: &mut *ctx, cmds: &mut page.cmds, slide_no, is_slide: false };
                r.tree(tree, xf, (false, false), None, 0);
            }
        }
        // ---- layout shapes (non-placeholders)
        if show_master {
            if let (Some(l), Some(tree)) = (layout, layout_root.and_then(|r| path(r, &["cSld", "spTree"]))) {
                let mut r = Render { deck: &deck, style, map: &base_map, theme, ln_w, fmt, rels: &l.rels, images: &mut images, ctx: &mut *ctx, cmds: &mut page.cmds, slide_no, is_slide: false };
                r.tree(tree, xf, (false, false), None, 0);
            }
        }
        // ---- slide shapes
        if let Some(tree) = path(root, &["cSld", "spTree"]) {
            let mut r = Render { deck: &deck, style, map: &style.map, theme, ln_w, fmt, rels: &slide.rels, images: &mut images, ctx: &mut *ctx, cmds: &mut page.cmds, slide_no, is_slide: true };
            r.tree(tree, xf, (false, false), None, 0);
        }
        emit(ctx, page);
    }
    Ok(())
}

/// Draws DrawingML shapes that live outside a presentation — worksheet drawings (flowcharts,
/// text boxes, arrows, grouped shapes). Re-uses the slide shape renderer with an empty master.
pub(crate) struct ShapeHost<'d> {
    deck: Deck<'d>,
    style: StyleCtx,
    theme: &'d Theme,
    ln_w: [f32; 3],
    fmt: Option<N<'d>>,
    images: ImageCache,
}

impl<'d> ShapeHost<'d> {
    /// Line widths of the theme's line style list (`a:lnRef idx` 1..3).
    pub(crate) fn theme_line_widths(theme_xml: &str) -> [f32; 3] {
        style::theme_line_widths(theme_xml)
    }

    /// `fmt` = the theme's `a:fmtScheme` (for `a:fillRef` / `a:lnRef` styles), `ln_w` its line widths.
    pub(crate) fn new(zip: &'d Zip<'d>, theme: &'d Theme, fmt: Option<N<'d>>, ln_w: [f32; 3], ctx: &mut FontCtx) -> ShapeHost<'d> {
        // Spreadsheet shape text defaults to 11 pt in the theme's body fonts (PowerPoint uses 18 pt).
        let mut xml = String::from(r#"<a:lstStyle xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">"#);
        for i in 1..=9 {
            xml.push_str(&format!(r#"<a:lvl{i}pPr><a:defRPr sz="1100"><a:latin typeface="+mn-lt"/><a:ea typeface="+mn-ea"/><a:cs typeface="+mn-cs"/></a:defRPr></a:lvl{i}pPr>"#));
        }
        xml.push_str("</a:lstStyle>");
        let doc = parse_xml(&xml);
        let style = StyleCtx::build(None, None, doc.as_ref().map(|d| d.root_element()), theme, ClrMap::default(), ctx);
        ShapeHost { deck: Deck { zip, masters: Vec::new(), layouts: Vec::new(), default_text: None, table_styles: None }, style, theme, ln_w, fmt, images: FxHashMap::default() }
    }

    /// Render the shapes directly inside `container` (a drawing anchor) at their natural size, with
    /// the frame of the first shape at the origin. Returns the commands and that frame's size in points
    /// (the caller scales it onto the anchor rectangle).
    pub(crate) fn render(&mut self, container: N, rels: &Rels, ctx: &mut FontCtx) -> (Vec<Cmd>, (f32, f32)) {
        let first = elements(container).find(|e| matches!(local(*e), "sp" | "cxnSp" | "grpSp" | "pic" | "graphicFrame"));
        let frame = first.and_then(|f| match local(f) {
            "grpSp" => child(f, "grpSpPr").and_then(|p| child(p, "xfrm")),
            "graphicFrame" => child(f, "xfrm"),
            _ => child(f, "spPr").and_then(|p| child(p, "xfrm")),
        });
        let k = 1.0 / 12700.0;
        let x = style::Xfrm::read(frame).unwrap_or_default();
        let xf = Xf { sx: k, sy: k, ox: -(x.x as f32) * k, oy: -(x.y as f32) * k };
        let size = (x.cx as f32 * k, x.cy as f32 * k);
        let mut cmds = Vec::new();
        let mut r = Render {
            deck: &self.deck,
            style: &self.style,
            map: &self.style.map,
            theme: self.theme,
            ln_w: self.ln_w,
            fmt: self.fmt,
            rels,
            images: &mut self.images,
            ctx,
            cmds: &mut cmds,
            slide_no: 0,
            is_slide: true,
        };
        r.tree(container, xf, (false, false), None, 0);
        (cmds, size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ooxml::attr;

    #[test]
    fn east_asian_language_tags() {
        assert!(is_east_asian_lang("ja-JP") && is_east_asian_lang("zh-CN") && is_east_asian_lang("ko") && is_east_asian_lang("ZH-tw"));
        assert!(!is_east_asian_lang("en-US") && !is_east_asian_lang("jav") && !is_east_asian_lang("ar-SA"));
    }

    #[test]
    fn slide_numbers_sort_numerically() {
        assert_eq!(slide_number("ppt/slides/slide12.xml"), 12);
        assert_eq!(slide_number("ppt/slides/slide2.xml"), 2);
        assert_eq!(slide_number("ppt/slides/slide.xml"), 0);
    }

    #[test]
    fn rid_ignores_plain_id() {
        let doc = parse_xml(r#"<p:sldId xmlns:p="urn:p" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" id="256" r:id="rId7"/>"#).unwrap();
        assert_eq!(rid(doc.root_element(), "id"), Some("rId7"));
        assert_eq!(attr(doc.root_element(), "id"), Some("256"));
    }
}
