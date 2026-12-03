//! Worksheet drawings: anchored pictures, charts and shapes (flowcharts, text boxes, arrows).

use std::sync::Arc;

use roxmltree::Node;
use rustc_hash::FxHashMap;

use super::Wb;
use crate::formula::{self, Cells, Expr, Value};
use crate::image::ImageSource;
use crate::fonts::FontCtx;
use crate::ir::{Cmd, Chart, ChartDataLabel, ChartGrouping, ChartKind, ChartSeries, FontSpec, LabelPos};
use crate::numfmt::NumFormat;
use crate::ooxml::{attr, attr_f64, child, children, descendant, elements, emu_to_pt, local, parse_xml, path, resolve_color_in, text_of, Rels};
use crate::pptx::ShapeHost;

/// Cell-relative position: zero-based column / row plus an offset in points.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Marker {
    pub col: u32,
    pub col_off: f32,
    pub row: u32,
    pub row_off: f32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Anchor {
    TwoCell(Marker, Marker),
    OneCell(Marker, f32, f32),
    Absolute(f32, f32, f32, f32),
}

pub(crate) enum Content {
    Image(Arc<ImageSource>, Option<[f32; 4]>),
    Chart(Box<Chart>),
    /// Shapes drawn at their natural size `(w, h)` points with the frame's top-left at the origin;
    /// placement scales them onto the anchor rectangle.
    Shapes(Vec<Cmd>, f32, f32),
}

pub(crate) struct Drawing {
    pub anchor: Anchor,
    pub content: Content,
    /// A connector or line (cheap to cut across when a page break is chosen).
    pub line: bool,
}

fn marker(n: Option<Node>) -> Option<Marker> {
    let n = n?;
    let num = |name: &str| -> f64 { child(n, name).and_then(|c| c.text()).and_then(|t| t.trim().parse::<f64>().ok()).unwrap_or(0.0) };
    Some(Marker { col: num("col").clamp(0.0, 16383.0) as u32, col_off: emu_to_pt(num("colOff")), row: num("row").clamp(0.0, 1_048_575.0) as u32, row_off: emu_to_pt(num("rowOff")) })
}

/// Load the drawing part referenced by a worksheet. Unsupported objects are skipped silently.
pub(crate) fn load_drawings(wb: &Wb, si: u32, rid: &str, font: FontSpec, images: &mut FxHashMap<String, Arc<ImageSource>>, ctx: &mut FontCtx) -> Vec<Drawing> {
    let mut out = Vec::new();
    let zip = wb.zip();
    let sheet_path = wb.sheets[si as usize].path.clone();
    let sheet_rels = Rels::load(zip, &sheet_path);
    let Some(dpath) = sheet_rels.target(rid).map(|s| s.to_string()) else { return out };
    let Some(text) = zip.read_text(&dpath) else { return out };
    let Some(doc) = parse_xml(&text) else { return out };
    let rels = Rels::load(zip, &dpath);
    // Theme style lists, only needed (and parsed) when the drawing holds shapes.
    let theme_text = zip.read_text("xl/theme/theme1.xml");
    let theme_doc = theme_text.as_deref().and_then(parse_xml);
    let mut host: Option<ShapeHost> = None;
    for a in elements(doc.root_element()) {
        if out.len() >= 2000 {
            break;
        }
        let ext = child(a, "ext").map(|e| (emu_to_pt(attr_f64(e, "cx").unwrap_or(0.0)), emu_to_pt(attr_f64(e, "cy").unwrap_or(0.0))));
        let anchor = match local(a) {
            "twoCellAnchor" => match (marker(child(a, "from")), marker(child(a, "to"))) {
                (Some(f), Some(t)) => Anchor::TwoCell(f, t),
                _ => continue,
            },
            "oneCellAnchor" => match (marker(child(a, "from")), ext) {
                (Some(f), Some((w, h))) => Anchor::OneCell(f, w, h),
                _ => continue,
            },
            "absoluteAnchor" => {
                let pos = child(a, "pos").map(|p| (emu_to_pt(attr_f64(p, "x").unwrap_or(0.0)), emu_to_pt(attr_f64(p, "y").unwrap_or(0.0))));
                match (pos, ext) {
                    (Some((x, y)), Some((w, h))) => Anchor::Absolute(x, y, w, h),
                    _ => continue,
                }
            }
            _ => continue,
        };
        // What the anchor holds: the first drawable child (an `mc:AlternateContent` resolves to its
        // fallback, which is plain DrawingML, or else its first choice).
        let mut item = elements(a).find(|e| matches!(local(*e), "sp" | "cxnSp" | "grpSp" | "pic" | "graphicFrame" | "AlternateContent"));
        let mut holder = a;
        if let Some(ac) = item.filter(|e| local(*e) == "AlternateContent") {
            let branch = child(ac, "Fallback").filter(|f| elements(*f).next().is_some()).or_else(|| child(ac, "Choice"));
            holder = branch.unwrap_or(ac);
            item = branch.and_then(|b| elements(b).find(|e| matches!(local(*e), "sp" | "cxnSp" | "grpSp" | "pic" | "graphicFrame")));
        }
        let Some(item) = item else { continue };
        if matches!(local(item), "sp" | "cxnSp" | "grpSp") {
            let host = host.get_or_insert_with(|| {
                let fmt = theme_doc.as_ref().and_then(|d| descendant(d.root_element(), "fmtScheme"));
                let ln_w = theme_text.as_deref().map(ShapeHost::theme_line_widths).unwrap_or([0.75, 1.5, 2.25]);
                ShapeHost::new(zip, &wb.theme, fmt, ln_w, ctx)
            });
            let (cmds, (w, h)) = host.render(holder, &rels, ctx);
            if !cmds.is_empty() {
                out.push(Drawing { anchor, content: Content::Shapes(cmds, w, h), line: local(item) == "cxnSp" });
            }
            continue;
        }
        if let Some(pic) = (local(item) == "pic").then_some(item) {
            let Some(blip_fill) = child(pic, "blipFill") else { continue };
            let Some(embed) = child(blip_fill, "blip").and_then(|b| attr(b, "embed")) else { continue };
            let Some(target) = rels.target(embed) else { continue };
            let img = match images.get(target) {
                Some(i) => i.clone(),
                None => {
                    let Some(bytes) = zip.read(target) else { continue };
                    let i = Arc::new(ImageSource::new(bytes));
                    images.insert(target.to_string(), i.clone());
                    i
                }
            };
            let crop = child(blip_fill, "srcRect").map(|r| {
                let v = |n: &str| (attr_f64(r, n).unwrap_or(0.0) / 100000.0) as f32;
                [v("l"), v("t"), v("r"), v("b")]
            });
            out.push(Drawing { anchor, content: Content::Image(img, crop), line: false });
        } else if let Some(gf) = (local(item) == "graphicFrame").then_some(item) {
            let Some(cid) = descendant(gf, "chart").and_then(|c| attr(c, "id")) else { continue };
            let Some(cpath) = rels.target(cid) else { continue };
            let Some(ctext) = zip.read_text(cpath) else { continue };
            if let Some(chart) = parse_chart(wb, si, &ctext, font) {
                out.push(Drawing { anchor, content: Content::Chart(Box::new(chart)), line: false });
            }
        }
    }
    out
}

/// Values of a chart data source: cached points, literal points, or — when the file has no cache
/// (e.g. written by openpyxl) — read straight from the referenced cells.
struct Source {
    values: Vec<Value>,
    format: Option<String>,
}

fn read_source(wb: &Wb, si: u32, container: Option<Node>) -> Source {
    let mut src = Source { values: Vec::new(), format: None };
    let Some(container) = container else { return src };
    let Some(reference) = elements(container).find(|e| matches!(local(*e), "numRef" | "strRef" | "numLit" | "strLit" | "multiLvlStrRef")) else {
        // <c:tx><c:v>literal</c:v></c:tx>
        if let Some(v) = child(container, "v").and_then(|v| v.text()) {
            src.values.push(Value::Str(v.to_string()));
        }
        return src;
    };
    let numeric = matches!(local(reference), "numRef" | "numLit");
    let cache = match local(reference) {
        "numRef" => child(reference, "numCache"),
        "strRef" => child(reference, "strCache"),
        "multiLvlStrRef" => child(reference, "multiLvlStrCache").and_then(|c| child(c, "lvl")),
        _ => Some(reference),
    };
    if let Some(cache) = cache {
        src.format = child(cache, "formatCode").and_then(|f| f.text()).map(|s| s.to_string());
        let count = child(cache, "ptCount").and_then(|p| attr_f64(p, "val")).unwrap_or(0.0).clamp(0.0, 100_000.0) as usize;
        let mut vals: Vec<Value> = vec![Value::Empty; count];
        for pt in children(cache, "pt") {
            let idx = attr_f64(pt, "idx").unwrap_or(0.0).max(0.0) as usize;
            if idx >= 100_000 {
                continue;
            }
            if idx >= vals.len() {
                vals.resize(idx + 1, Value::Empty);
            }
            let text = child(pt, "v").and_then(|v| v.text()).unwrap_or("");
            vals[idx] = if numeric {
                text.trim().parse::<f64>().map(Value::Num).unwrap_or(Value::Empty)
            } else {
                Value::Str(text.to_string())
            };
        }
        if !vals.is_empty() {
            src.values = vals;
            return src;
        }
    }
    // No cache: resolve the reference formula against the workbook.
    if let Some(f) = child(reference, "f").and_then(|f| f.text()) {
        let view = wb.view(si);
        match formula::parse(f) {
            Some(Expr::Range(sheet, a, b)) => {
                let (r1, r2) = (a.row.min(b.row), a.row.max(b.row));
                let (c1, c2) = (a.col.min(b.col), a.col.max(b.col));
                if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 <= 20_000 {
                    for r in r1..=r2 {
                        for c in c1..=c2 {
                            src.values.push(view.cell(sheet.as_deref(), r, c));
                        }
                    }
                }
            }
            Some(Expr::Ref(sheet, a)) => src.values.push(view.cell(sheet.as_deref(), a.row, a.col)),
            _ => {}
        }
    }
    src
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Err(e) => e.as_str().to_string(),
        other => formula::to_text(other).unwrap_or_default(),
    }
}

fn on(n: Option<Node>, default: bool) -> bool {
    match n {
        Some(n) => !matches!(attr(n, "val"), Some("0") | Some("false")),
        None => default,
    }
}

fn parse_chart(wb: &Wb, si: u32, xml: &str, font: FontSpec) -> Option<Chart> {
    let doc = parse_xml(xml)?;
    let space = doc.root_element();
    let chart = child(space, "chart")?;
    let plot = child(chart, "plotArea")?;
    let theme = &wb.theme;
    let (node, kind) = elements(plot).find_map(|e| {
        let k = match local(e) {
            "barChart" | "bar3DChart" => ChartKind::Column,
            "lineChart" | "line3DChart" | "areaChart" | "area3DChart" | "scatterChart" | "radarChart" => ChartKind::Line,
            "pieChart" | "pie3DChart" | "doughnutChart" | "ofPieChart" => ChartKind::Pie,
            _ => return None,
        };
        Some((e, k))
    })?;
    let kind = if kind == ChartKind::Column && child(node, "barDir").and_then(|b| attr(b, "val")) == Some("bar") { ChartKind::Bar } else { kind };
    let grouping = match child(node, "grouping").and_then(|g| attr(g, "val")) {
        Some("stacked") => ChartGrouping::Stacked,
        Some("percentStacked") => ChartGrouping::PercentStacked,
        _ => ChartGrouping::Clustered,
    };
    let chart_labels = child(node, "dLbls");
    let mut categories: Vec<String> = Vec::new();
    let mut series: Vec<ChartSeries> = Vec::new();
    for ser in children(node, "ser").take(64) {
        let name = read_source(wb, si, child(ser, "tx")).values.first().map(value_text).unwrap_or_default();
        if categories.is_empty() {
            let cats = read_source(wb, si, child(ser, "cat").or_else(|| child(ser, "xVal")));
            let fmt = cats.format.as_deref().filter(|f| !f.eq_ignore_ascii_case("general")).map(NumFormat::parse);
            categories = cats
                .values
                .iter()
                .map(|v| match (v, &fmt) {
                    (Value::Num(n), Some(f)) => f.format(*n, wb.date1904).text,
                    _ => value_text(v),
                })
                .collect();
        }
        let vals_src = read_source(wb, si, child(ser, "val").or_else(|| child(ser, "yVal")));
        let values: Vec<f64> = vals_src
            .values
            .iter()
            .map(|v| match v {
                Value::Num(n) => *n,
                Value::Str(s) => s.trim().parse().unwrap_or(0.0),
                Value::Bool(true) => 1.0,
                _ => 0.0,
            })
            .collect();
        let sp_pr = child(ser, "spPr");
        let no_fill = kind != ChartKind::Line && sp_pr.map(|s| child(s, "noFill").is_some()).unwrap_or(false);
        let color = if kind == ChartKind::Line {
            resolve_color_in(sp_pr.and_then(|s| path(s, &["ln", "solidFill"])), theme, None).or_else(|| resolve_color_in(sp_pr.and_then(|s| child(s, "solidFill")), theme, None))
        } else {
            resolve_color_in(sp_pr.and_then(|s| child(s, "solidFill")), theme, None)
        };
        let mut point_colors = Vec::new();
        for dp in children(ser, "dPt") {
            let idx = child(dp, "idx").and_then(|i| attr_f64(i, "val")).unwrap_or(-1.0);
            if let (true, Some(c)) = (idx >= 0.0, resolve_color_in(path(dp, &["spPr", "solidFill"]), theme, None)) {
                point_colors.push((idx as usize, c));
            }
        }
        point_colors.sort_by_key(|(i, _)| *i);

        // Data labels
        let mut data_labels: Vec<(usize, ChartDataLabel)> = Vec::new();
        let labels = child(ser, "dLbls").or(chart_labels);
        if let Some(dl) = labels {
            if !on(child(dl, "delete"), false) {
                let show_val = on(child(dl, "showVal"), false);
                let show_pct = on(child(dl, "showPercent"), false);
                let show_cat = on(child(dl, "showCatName"), false);
                if show_val || show_pct || show_cat {
                    let code = child(dl, "numFmt").and_then(|n| attr(n, "formatCode")).map(|s| s.to_string()).or_else(|| vals_src.format.clone());
                    let fmt = code.as_deref().filter(|f| !f.eq_ignore_ascii_case("general")).map(NumFormat::parse);
                    let position = match child(dl, "dLblPos").and_then(|p| attr(p, "val")) {
                        Some("inEnd") | Some("inBase") => LabelPos::InEnd,
                        Some("ctr") => LabelPos::Center,
                        Some("outEnd") | Some("t") | Some("r") => LabelPos::OutEnd,
                        _ => {
                            if grouping != ChartGrouping::Clustered {
                                LabelPos::Center
                            } else {
                                LabelPos::OutEnd
                            }
                        }
                    };
                    let total: f64 = values.iter().map(|v| v.max(0.0)).sum();
                    for (i, v) in values.iter().enumerate() {
                        let mut parts: Vec<String> = Vec::new();
                        if show_cat {
                            parts.push(categories.get(i).cloned().unwrap_or_default());
                        }
                        if show_val {
                            parts.push(match &fmt {
                                Some(f) => f.format(*v, wb.date1904).text,
                                None => crate::numfmt::format_general(*v),
                            });
                        }
                        if show_pct && total > 0.0 {
                            parts.push(format!("{:.0}%", v.max(0.0) / total * 100.0));
                        }
                        let text = parts.join("; ");
                        if !text.is_empty() {
                            data_labels.push((i, ChartDataLabel { text, position, color: None, bold: false }));
                        }
                    }
                }
            }
        }
        series.push(ChartSeries { name, values, color, no_fill, point_colors, data_labels });
    }
    if series.is_empty() || series.iter().all(|s| s.values.is_empty()) {
        return None;
    }

    let title_node = child(chart, "title");
    let auto_deleted = on(child(chart, "autoTitleDeleted"), false);
    let title = match title_node {
        Some(t) => {
            let text = child(t, "tx").map(text_of).map(|s| s.trim().to_string()).unwrap_or_default();
            if !text.is_empty() {
                Some(text)
            } else if series.len() == 1 && !series[0].name.is_empty() {
                Some(series[0].name.clone())
            } else {
                None
            }
        }
        None => {
            // Excel adds an automatic title to single-series charts unless it was deleted.
            if !auto_deleted && series.len() == 1 && !series[0].name.is_empty() && kind == ChartKind::Pie {
                Some(series[0].name.clone())
            } else {
                None
            }
        }
    };
    let val_ax = children(plot, "valAx").next();
    let cat_ax = child(plot, "catAx").or_else(|| child(plot, "dateAx"));
    let show_val_axis = val_ax.map(|v| !on(child(v, "delete"), false) && child(v, "tickLblPos").and_then(|t| attr(t, "val")) != Some("none")).unwrap_or(true);
    let val_max = val_ax.and_then(|v| path(v, &["scaling", "max"])).and_then(|m| attr_f64(m, "val"));
    let cat_reverse = cat_ax.and_then(|c| path(c, &["scaling", "orientation"])).and_then(|o| attr(o, "val")) == Some("maxMin");
    let show_frame = match child(space, "spPr") {
        Some(sp) => !child(sp, "ln").map(|l| child(l, "noFill").is_some()).unwrap_or(false),
        None => true,
    };
    let palette = ["accent1", "accent2", "accent3", "accent4", "accent5", "accent6"].iter().filter_map(|k| theme.color(k)).collect();
    Some(Chart {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
        kind,
        title,
        categories,
        series,
        grouping,
        cat_reverse,
        has_legend: child(chart, "legend").is_some(),
        show_val_axis,
        val_max,
        show_frame,
        font,
        palette,
    })
}
