//! Chart parts (`c:chartSpace`) -> [`ir::Chart`], using the cached series data.

use crate::ir::{Chart, ChartDataLabel, ChartGrouping, ChartKind, ChartSeries, Color, FontSpec, LabelPos};
use crate::numfmt::format_number;
use crate::ooxml::{attr, attr_bool, attr_f64, child, children, descendant, elements, local, parse_xml, path};

use super::shape::Render;
use super::N;

/// Values of a `c:strCache` / `c:numCache` (below `c:strRef` / `c:numRef` / `c:strLit` ...), by point index.
fn cache_points(parent: Option<N>) -> (Vec<Option<String>>, Option<String>) {
    let Some(parent) = parent else { return (Vec::new(), None) };
    let Some(cache) = parent.descendants().find(|n| n.is_element() && matches!(local(*n), "strCache" | "numCache" | "strLit" | "numLit")) else {
        // multi-level categories: take the innermost level
        if let Some(lvl) = descendant(parent, "lvl") {
            return points_of(lvl);
        }
        return (Vec::new(), None);
    };
    points_of(cache)
}

fn points_of(cache: N) -> (Vec<Option<String>>, Option<String>) {
    let count = child(cache, "ptCount").and_then(|n| attr_f64(n, "val")).map(|v| v as usize).unwrap_or(0).min(100_000);
    let mut out: Vec<Option<String>> = vec![None; count];
    for pt in children(cache, "pt") {
        let idx = attr_f64(pt, "idx").map(|v| v as usize).unwrap_or(out.len());
        if idx >= 100_000 {
            continue;
        }
        if idx >= out.len() {
            out.resize(idx + 1, None);
        }
        out[idx] = child(pt, "v").and_then(|v| v.text()).map(|s| s.to_string());
    }
    let fmt = child(cache, "formatCode").and_then(|n| n.text()).map(|s| s.to_string());
    (out, fmt)
}

fn bool_child(n: N, name: &str) -> Option<bool> {
    child(n, name).map(|c| attr_bool(c, "val").unwrap_or(true))
}

struct LabelCfg {
    show_val: bool,
    show_pct: bool,
    show_cat: bool,
    show_ser: bool,
    fmt: Option<String>,
    pos: LabelPos,
    sep: String,
    color: Option<Color>,
    bold: bool,
}

impl<'r, 'd> Render<'r, 'd> {
    fn label_cfg(&self, n: N, base: Option<&LabelCfg>) -> LabelCfg {
        let cc = self.cc();
        let rpr = path(n, &["txPr", "p", "pPr", "defRPr"]).or_else(|| descendant(n, "rPr"));
        let num_fmt = child(n, "numFmt").filter(|f| attr_bool(*f, "sourceLinked") != Some(true)).and_then(|f| attr(f, "formatCode")).map(|s| s.to_string());
        LabelCfg {
            show_val: bool_child(n, "showVal").or(base.map(|b| b.show_val)).unwrap_or(false),
            show_pct: bool_child(n, "showPercent").or(base.map(|b| b.show_pct)).unwrap_or(false),
            show_cat: bool_child(n, "showCatName").or(base.map(|b| b.show_cat)).unwrap_or(false),
            show_ser: bool_child(n, "showSerName").or(base.map(|b| b.show_ser)).unwrap_or(false),
            fmt: num_fmt.or_else(|| base.and_then(|b| b.fmt.clone())),
            pos: match child(n, "dLblPos").and_then(|p| attr(p, "val")) {
                Some("inEnd") | Some("inBase") => LabelPos::InEnd,
                Some("ctr") => LabelPos::Center,
                Some(_) => LabelPos::OutEnd,
                None => base.map(|b| b.pos).unwrap_or(LabelPos::OutEnd),
            },
            sep: child(n, "separator").and_then(|s| s.text()).map(|s| s.to_string()).or_else(|| base.map(|b| b.sep.clone())).unwrap_or_else(|| ", ".to_string()),
            color: rpr.and_then(|r| child(r, "solidFill")).and_then(|f| cc.first_in(Some(f), None)).or(base.and_then(|b| b.color)),
            bold: rpr.and_then(|r| attr_bool(r, "b")).or(base.map(|b| b.bold)).unwrap_or(false),
        }
    }

    /// Parse the chart part `part` into a drawable chart placed at the given rectangle.
    pub(crate) fn chart(&mut self, part: &str, x: f32, y: f32, w: f32, h: f32) -> Option<Chart> {
        let text = self.deck.zip.read_text(part)?;
        let doc = parse_xml(&text)?;
        let space = doc.root_element();
        let chart = child(space, "chart")?;
        let plot = child(chart, "plotArea")?;
        let cc = self.cc();

        let type_node = elements(plot).find(|n| local(*n).ends_with("Chart"))?;
        let mut grouping = ChartGrouping::Clustered;
        let kind = match local(type_node) {
            "barChart" | "bar3DChart" => {
                grouping = match child(type_node, "grouping").and_then(|g| attr(g, "val")) {
                    Some("stacked") => ChartGrouping::Stacked,
                    Some("percentStacked") => ChartGrouping::PercentStacked,
                    _ => ChartGrouping::Clustered,
                };
                if child(type_node, "barDir").and_then(|d| attr(d, "val")) == Some("bar") {
                    ChartKind::Bar
                } else {
                    ChartKind::Column
                }
            }
            "pieChart" | "pie3DChart" | "doughnutChart" | "ofPieChart" => ChartKind::Pie,
            "lineChart" | "line3DChart" | "areaChart" | "area3DChart" | "scatterChart" | "radarChart" | "stockChart" => ChartKind::Line,
            _ => return None,
        };
        let is_line = kind == ChartKind::Line;
        let is_pie = kind == ChartKind::Pie;
        let palette: Vec<Color> = ["accent1", "accent2", "accent3", "accent4", "accent5", "accent6"].iter().filter_map(|k| cc.scheme(k)).collect();
        let type_labels = child(type_node, "dLbls").filter(|d| bool_child(*d, "delete") != Some(true)).map(|d| self.label_cfg(d, None));
        let sers: Vec<N> = children(type_node, "ser").collect();
        let vary = bool_child(type_node, "varyColors").unwrap_or(false);

        let mut categories: Vec<String> = Vec::new();
        let mut series: Vec<ChartSeries> = Vec::with_capacity(sers.len());
        for (si, ser) in sers.iter().enumerate() {
            let name = child(*ser, "tx").and_then(|t| descendant(t, "v")).and_then(|v| v.text()).map(|s| s.to_string()).unwrap_or_default();
            let (cats, _) = cache_points(child(*ser, "cat").or_else(|| child(*ser, "xVal")));
            if categories.is_empty() && !cats.is_empty() {
                categories = cats.into_iter().map(|c| c.unwrap_or_default()).collect();
            }
            let (raw_vals, cache_fmt) = cache_points(child(*ser, "val").or_else(|| child(*ser, "yVal")));
            let values: Vec<f64> = raw_vals.iter().map(|v| v.as_deref().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0)).collect();

            let sp_pr = child(*ser, "spPr");
            let no_fill = !is_line && sp_pr.map(|p| child(p, "noFill").is_some()).unwrap_or(false);
            let color = if is_line {
                sp_pr.and_then(|p| child(p, "ln")).and_then(|ln| elements(ln).find_map(|f| cc.fill_element(f, None))).or_else(|| sp_pr.and_then(|p| elements(p).find_map(|f| cc.fill_element(f, None))))
            } else {
                sp_pr.and_then(|p| elements(p).find_map(|f| cc.fill_element(f, None)))
            };
            let mut point_colors: Vec<(usize, Color)> = Vec::new();
            for dp in children(*ser, "dPt") {
                let Some(idx) = child(dp, "idx").and_then(|i| attr_f64(i, "val")).map(|v| v as usize) else { continue };
                if let Some(c) = child(dp, "spPr").and_then(|p| elements(p).find_map(|f| cc.fill_element(f, None))) {
                    point_colors.push((idx, c));
                }
            }
            if vary && sers.len() == 1 && !is_pie && !is_line && !palette.is_empty() {
                for i in 0..values.len() {
                    if !point_colors.iter().any(|(k, _)| *k == i) {
                        point_colors.push((i, palette[i % palette.len()]));
                    }
                }
            }
            point_colors.sort_by_key(|(i, _)| *i);

            // ---- data labels
            let mut data_labels: Vec<(usize, ChartDataLabel)> = Vec::new();
            let ser_lbls = child(*ser, "dLbls");
            let ser_cfg = match ser_lbls {
                Some(d) if bool_child(d, "delete") == Some(true) => None,
                Some(d) => Some(self.label_cfg(d, type_labels.as_ref())),
                None => type_labels.as_ref().map(|t| LabelCfg { fmt: t.fmt.clone(), sep: t.sep.clone(), ..*t }),
            };
            let total: f64 = values.iter().map(|v| v.abs()).sum();
            let label_text = |cfg: &LabelCfg, i: usize| -> String {
                let mut parts: Vec<String> = Vec::new();
                if cfg.show_ser && !name.is_empty() {
                    parts.push(name.clone());
                }
                if cfg.show_cat {
                    if let Some(c) = categories.get(i).filter(|c| !c.is_empty()) {
                        parts.push(c.clone());
                    }
                }
                if cfg.show_val {
                    let code = cfg.fmt.as_deref().or(cache_fmt.as_deref()).unwrap_or("General");
                    parts.push(format_number(values[i], code));
                }
                if cfg.show_pct && total > 0.0 {
                    let pct = values[i].abs() / total;
                    parts.push(match cfg.fmt.as_deref().filter(|f| f.contains('%')) {
                        Some(code) => format_number(pct, code),
                        None => format!("{:.0}%", pct * 100.0),
                    });
                }
                parts.join(&cfg.sep)
            };
            if let Some(cfg) = &ser_cfg {
                if cfg.show_val || cfg.show_pct || cfg.show_cat || cfg.show_ser {
                    for i in 0..values.len() {
                        if raw_vals[i].is_none() {
                            continue;
                        }
                        let t = label_text(cfg, i);
                        if !t.is_empty() {
                            data_labels.push((i, ChartDataLabel { text: t, position: cfg.pos, color: cfg.color, bold: cfg.bold }));
                        }
                    }
                }
            }
            if let Some(d) = ser_lbls {
                for dl in children(d, "dLbl") {
                    let Some(i) = child(dl, "idx").and_then(|n| attr_f64(n, "val")).map(|v| v as usize) else { continue };
                    data_labels.retain(|(k, _)| *k != i);
                    if bool_child(dl, "delete") == Some(true) || i >= values.len() {
                        continue;
                    }
                    let cfg = self.label_cfg(dl, ser_cfg.as_ref());
                    let rich: String = child(dl, "tx").map(|t| t.descendants().filter(|n| n.is_element() && local(*n) == "t").filter_map(|n| n.text()).collect::<Vec<_>>().join("")).unwrap_or_default();
                    let t = if !rich.trim().is_empty() { rich.trim().to_string() } else { label_text(&cfg, i) };
                    if !t.is_empty() {
                        data_labels.push((i, ChartDataLabel { text: t, position: cfg.pos, color: cfg.color, bold: cfg.bold }));
                    }
                }
                data_labels.sort_by_key(|(i, _)| *i);
            }
            let _ = si;
            series.push(ChartSeries { name, values, color, no_fill, point_colors, data_labels });
        }
        if series.is_empty() {
            return None;
        }

        // ---- title
        let auto_deleted = child(chart, "autoTitleDeleted").map(|n| attr_bool(n, "val").unwrap_or(true));
        let title = match child(chart, "title") {
            Some(t) => {
                let s: String = t.descendants().filter(|n| n.is_element() && local(*n) == "t").filter_map(|n| n.text()).collect::<Vec<_>>().join("");
                let s = s.trim().to_string();
                if !s.is_empty() {
                    Some(s)
                } else if series.len() == 1 && !series[0].name.is_empty() {
                    Some(series[0].name.clone())
                } else {
                    None
                }
            }
            // Office shows the series name as an automatic title on single-series charts.
            None if auto_deleted == Some(false) && series.len() == 1 && !series[0].name.is_empty() => Some(series[0].name.clone()),
            None => None,
        };

        let val_ax = children(plot, "valAx").next();
        let show_val_axis = val_ax.map(|a| bool_child(a, "delete") != Some(true) && child(a, "tickLblPos").and_then(|t| attr(t, "val")) != Some("none")).unwrap_or(!is_pie);
        let val_max = val_ax.and_then(|a| path(a, &["scaling", "max"])).and_then(|m| attr_f64(m, "val"));
        let cat_reverse = child(plot, "catAx").and_then(|a| path(a, &["scaling", "orientation"])).and_then(|o| attr(o, "val")) == Some("maxMin");
        let show_frame = child(space, "spPr").and_then(|p| child(p, "ln")).map(|ln| child(ln, "noFill").is_none() && elements(ln).next().is_some()).unwrap_or(false);
        let has_legend = child(chart, "legend").is_some() && (is_pie || series.len() > 1 || child(chart, "legend").is_some());

        // Base text size of the chart (Office default 10 pt); all chart labels are scaled from it.
        let base_size = path(space, &["txPr", "p", "pPr", "defRPr"]).and_then(|r| attr_f64(r, "sz")).map(|v| (v / 100.0) as f32).filter(|v| *v > 1.0).unwrap_or(10.0);
        let font = FontSpec { latin: self.ctx.family(&self.theme.minor_latin), ea: self.ctx.family(&self.theme.minor_ea), size: base_size, ..FontSpec::default() };
        Some(Chart { x, y, w, h, kind, title, categories, series, grouping, cat_reverse, has_legend, show_val_axis, val_max, show_frame, font, palette })
    }
}
