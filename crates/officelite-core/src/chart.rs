//! Lowers a [`Chart`] into plain vector drawing commands (bars, columns, lines, pies).

use crate::ir::{Chart, ChartGrouping, ChartKind, Cmd, Color, FontSpec, HAlign, LabelPos, Paragraph, Stroke, TextBox, VAlign};

const PALETTE: [Color; 6] = [
    Color::rgb8(0x44, 0x72, 0xC4),
    Color::rgb8(0xED, 0x7D, 0x31),
    Color::rgb8(0xA5, 0xA5, 0xA5),
    Color::rgb8(0xFF, 0xC0, 0x00),
    Color::rgb8(0x5B, 0x9B, 0xD5),
    Color::rgb8(0x70, 0xAD, 0x47),
];
const TEXT: Color = Color::rgb8(0x40, 0x40, 0x40);
const AXIS: Color = Color::rgb8(0x8C, 0x8C, 0x8C);
const GRID: Color = Color::rgb8(0xD9, 0xD9, 0xD9);

#[allow(clippy::too_many_arguments)]
fn label(chart: &Chart, x: f32, y: f32, w: f32, h: f32, text: &str, size: f32, bold: bool, color: Color, align: HAlign, valign: VAlign) -> Cmd {
    // Sizes at call sites are for an 8 pt base; scale everything with the chart's text size.
    let k = scale(chart);
    let (h2, w2) = (h * k, w * k.max(1.0));
    let y = match valign {
        VAlign::Top => y,
        VAlign::Middle => y + (h - h2) * 0.5,
        VAlign::Bottom => y + h - h2,
    };
    let x = match align {
        HAlign::Center => x + (w - w2) * 0.5,
        HAlign::Right => x + w - w2,
        _ => x,
    };
    let (w, h) = (w2, h2);
    let font = FontSpec { size: size * k, bold, color, ..chart.font };
    let mut tb = TextBox::new(x, y, w, h, vec![Paragraph::simple(text, font, align)]);
    tb.valign = valign;
    tb.wrap = false;
    Cmd::TextBox(Box::new(tb))
}

/// Text scale relative to the 8 pt base the layout constants below were tuned for.
/// `chart.font.size` is the chart's base text size (Office default 10 pt).
fn scale(chart: &Chart) -> f32 {
    (chart.font.size / 8.0).clamp(0.5, 3.0)
}

fn fmt_value(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if v.abs() >= 10.0 || v.fract() == 0.0 {
        with_thousands(v.round() as i64)
    } else {
        let s = format!("{:.2}", v);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn with_thousands(n: i64) -> String {
    let digits = n.abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 {
        format!("-{}", out)
    } else {
        out
    }
}

/// Format a value the way Excel's "General" format would show it in a data label.
pub fn fmt_general(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let s = format!("{:.6}", v);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub fn decompose(chart: &Chart) -> Vec<Cmd> {
    let mut cmds: Vec<Cmd> = Vec::new();
    let (x, y, w, h) = (chart.x, chart.y, chart.w, chart.h);
    if w < 30.0 || h < 30.0 || chart.series.is_empty() {
        return cmds;
    }
    let pal = |i: usize| -> Color {
        if chart.palette.is_empty() {
            PALETTE[i % PALETTE.len()]
        } else {
            chart.palette[i % chart.palette.len()]
        }
    };
    if chart.show_frame {
        cmds.push(Cmd::Rect { x, y, w, h, fill: Some(Color::WHITE), stroke: Some(Stroke::solid(GRID, 0.75)), radius: 0.0 });
    }
    let k = scale(chart);
    let mut cur_y = y + 4.0;
    if let Some(title) = &chart.title {
        // Titles wrap inside the chart frame (Office does the same); the number of lines is estimated
        // from the character widths because chart lowering has no access to font metrics.
        let size = 11.2 * k;
        let avail = (w - 16.0).max(20.0);
        let est: f32 = title.chars().map(|c| if c.is_ascii() { 0.55 } else if crate::text::is_cjk(c) { 1.0 } else { 0.6 }).sum::<f32>() * size;
        let lines = (est / avail).ceil().clamp(1.0, 3.0);
        let line_h = size * 1.3;
        let mut tb = TextBox::new(x + 8.0, cur_y, avail, line_h * lines + 2.0, vec![Paragraph::simple(title.as_str(), FontSpec { size, bold: false, color: TEXT, ..chart.font }, HAlign::Center)]);
        tb.valign = VAlign::Top;
        tb.wrap = true;
        cmds.push(Cmd::TextBox(Box::new(tb)));
        cur_y += line_h * lines + 4.0 * k;
    }

    // Legend
    let mut legend: Vec<(String, Color)> = Vec::new();
    if chart.has_legend {
        if chart.kind == ChartKind::Pie {
            let s0 = &chart.series[0];
            for i in 0..s0.values.len() {
                let name = chart.categories.get(i).cloned().unwrap_or_else(|| format!("#{}", i + 1));
                legend.push((name, s0.point_color(i).unwrap_or(pal(i))));
            }
        } else {
            for (i, s) in chart.series.iter().enumerate() {
                if !s.no_fill {
                    legend.push((if s.name.is_empty() { format!("Series {}", i + 1) } else { s.name.clone() }, s.color.unwrap_or(pal(i))));
                }
            }
        }
    }
    let legend_h = if legend.is_empty() { 0.0 } else { 16.0 * k };
    let bottom = y + h - 4.0 - legend_h;
    if !legend.is_empty() {
        // Centred row at the bottom, like Office's default legend position for these charts.
        let n = legend.len().min(8);
        let step = ((w - 24.0) / n as f32).min(110.0 * k);
        let mut lx = x + (w - step * n as f32) * 0.5;
        let ly = y + h - 4.0 - legend_h;
        for (name, col) in legend.iter().take(n) {
            cmds.push(Cmd::Rect { x: lx, y: ly + (legend_h - 7.0 * k) * 0.5, w: 7.0 * k, h: 7.0 * k, fill: Some(*col), stroke: None, radius: 0.0 });
            cmds.push(label(chart, lx + 10.0 * k, ly + legend_h * 0.5 - 8.0, (step - 12.0 * k).max(20.0) / k.max(1.0), 16.0, name, 8.0, false, TEXT, HAlign::Left, VAlign::Middle));
            lx += step;
        }
    }

    if chart.kind == ChartKind::Pie {
        let plot_w = (w - 20.0).max(20.0);
        let plot_h = (bottom - cur_y).max(20.0);
        let s0 = &chart.series[0];
        let total: f64 = s0.values.iter().map(|v| v.max(0.0)).sum();
        if total <= 0.0 {
            return cmds;
        }
        let cx = x + w * 0.5;
        let cy = cur_y + plot_h * 0.5;
        let radius = plot_w.min(plot_h) * 0.46;
        let mut angle = -std::f32::consts::FRAC_PI_2;
        for (i, v) in s0.values.iter().enumerate() {
            let v = v.max(0.0);
            let sweep = (v / total) as f32 * std::f32::consts::TAU;
            if sweep <= 1e-4 {
                continue;
            }
            let steps = ((sweep * 18.0) as usize).max(8);
            let mut pts = Vec::with_capacity(steps + 2);
            pts.push((cx, cy));
            for st in 0..=steps {
                let a = angle + sweep * (st as f32 / steps as f32);
                pts.push((cx + radius * a.cos(), cy + radius * a.sin()));
            }
            let col = s0.point_color(i).or(if s0.values.len() == 1 { s0.color } else { None }).unwrap_or(pal(i));
            cmds.push(Cmd::Polygon { points: pts, fill: Some(col), stroke: Some(Stroke::solid(Color::WHITE, 1.0)), closed: true });
            let mid = angle + sweep * 0.5;
            let text = match s0.data_label(i) {
                Some(dl) => Some((dl.text.clone(), dl.color, dl.bold)),
                None => None,
            };
            if let Some((t, c, b)) = text {
                let lx = cx + radius * 0.65 * mid.cos() - 30.0;
                let ly = cy + radius * 0.65 * mid.sin() - 7.0;
                let fg = c.unwrap_or(if col.luminance() < 0.55 { Color::WHITE } else { TEXT });
                cmds.push(label(chart, lx, ly, 60.0, 14.0, &t, 8.5, b, fg, HAlign::Center, VAlign::Middle));
            }
            angle += sweep;
        }
        return cmds;
    }

    let n_cats = chart.series.iter().map(|s| s.values.len()).max().unwrap_or(0);
    if n_cats == 0 {
        return cmds;
    }
    let cat = |i: usize| -> String { chart.categories.get(i).cloned().unwrap_or_else(|| format!("{}", i + 1)) };
    let stacked = chart.grouping != ChartGrouping::Clustered && chart.kind != ChartKind::Line;
    let percent = chart.grouping == ChartGrouping::PercentStacked && chart.kind != ChartKind::Line;
    let val = |s: usize, c: usize| -> f64 {
        let v = chart.series[s].values.get(c).copied().unwrap_or(0.0);
        if percent {
            let tot: f64 = chart.series.iter().map(|x| x.values.get(c).copied().unwrap_or(0.0).abs()).sum();
            if tot > 0.0 {
                v / tot * 100.0
            } else {
                0.0
            }
        } else {
            v
        }
    };

    // Value domain
    let (mut raw_max, mut raw_min) = (0.0f64, 0.0f64);
    if stacked {
        for c in 0..n_cats {
            let (mut pos, mut neg) = (0.0, 0.0);
            for s in 0..chart.series.len() {
                let v = val(s, c);
                if v >= 0.0 {
                    pos += v
                } else {
                    neg += v
                }
            }
            raw_max = raw_max.max(pos);
            raw_min = raw_min.min(neg);
        }
    } else {
        for s in 0..chart.series.len() {
            for c in 0..chart.series[s].values.len() {
                let v = val(s, c);
                raw_max = raw_max.max(v);
                raw_min = raw_min.min(v);
            }
        }
    }
    let (v_min, v_max, step) = if percent {
        (0.0, 100.0, 20.0)
    } else {
        let hi = chart.val_max.filter(|m| *m > 0.0).unwrap_or(raw_max);
        let span = if hi - raw_min > 0.0 { hi - raw_min } else { 1.0 };
        let mag = 10f64.powf(span.log10().floor());
        let mut step = mag;
        for m in [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0] {
            if span / (mag * m) <= 8.0 {
                step = mag * m;
                break;
            }
        }
        let lo = if raw_min < 0.0 { (raw_min / step).floor() * step } else { 0.0 };
        let mut top = match chart.val_max.filter(|m| *m > 0.0) {
            Some(m) => m,
            None => (raw_max / step).ceil() * step,
        };
        if top <= lo {
            top = lo + step;
        }
        (lo, top, step)
    };
    let range = (v_max - v_min) as f32;
    let frac = |v: f64| -> f32 { ((v - v_min) as f32 / range).clamp(-0.05, 1.05) };
    let ticks: Vec<f64> = {
        let n = (((v_max - v_min) / step).round() as usize).clamp(1, 20);
        (0..=n).map(|i| v_min + step * i as f64).collect()
    };
    let tick_label = |v: f64| -> String {
        if percent {
            format!("{}%", v.round() as i64)
        } else {
            fmt_value(v)
        }
    };
    let series_color = |s: usize, c: usize| -> Color { chart.series[s].point_color(c).or(chart.series[s].color).unwrap_or(pal(s)) };

    if chart.kind == ChartKind::Bar {
        // ---- horizontal bars
        let max_chars = (0..n_cats).map(|i| cat(i).chars().map(|ch| if ch.is_ascii() { 0.55 } else { 1.0 }).sum::<f32>()).fold(2.0, f32::max);
        let label_w = (max_chars * 8.5 * k + 10.0).clamp(30.0, w * 0.35);
        let axis_h = if chart.show_val_axis { 16.0 * k } else { 4.0 };
        let plot_x = x + label_w;
        let plot_y = cur_y + 4.0;
        let plot_w = (w - label_w - 30.0).max(24.0);
        let plot_h = (bottom - axis_h - plot_y).max(24.0);
        let row_h = plot_h / n_cats as f32;
        if chart.show_val_axis {
            for t in &ticks {
                let gx = plot_x + plot_w * frac(*t);
                cmds.push(Cmd::Line { x1: gx, y1: plot_y, x2: gx, y2: plot_y + plot_h, stroke: Stroke::solid(GRID, 0.5) });
                cmds.push(label(chart, gx - 30.0, plot_y + plot_h + 2.0, 60.0, 12.0, &tick_label(*t), 8.0, false, TEXT, HAlign::Center, VAlign::Top));
            }
        }
        let zero_x = plot_x + plot_w * frac(0.0);
        for slot in 0..n_cats {
            // Office draws the first category at the bottom unless the axis is reversed.
            let c = if chart.cat_reverse { slot } else { n_cats - 1 - slot };
            let ry = plot_y + slot as f32 * row_h;
            cmds.push(label(chart, x + 2.0, ry, label_w - 6.0, row_h, &cat(c), 8.5, false, TEXT, HAlign::Right, VAlign::Middle));
            if stacked {
                let thick = row_h * 0.62;
                let by = ry + (row_h - thick) * 0.5;
                let (mut pos, mut neg) = (0.0f64, 0.0f64);
                for s in 0..chart.series.len() {
                    let v = val(s, c);
                    let (a, b) = if v >= 0.0 {
                        let r = (pos, pos + v);
                        pos += v;
                        r
                    } else {
                        let r = (neg, neg + v);
                        neg += v;
                        r
                    };
                    let (x0, x1) = (plot_x + plot_w * frac(a), plot_x + plot_w * frac(b));
                    let ser = &chart.series[s];
                    if !ser.no_fill && (x1 - x0).abs() > 0.3 {
                        cmds.push(Cmd::Rect { x: x0.min(x1), y: by, w: (x1 - x0).abs(), h: thick, fill: Some(series_color(s, c)), stroke: None, radius: 0.0 });
                    }
                    if let Some(dl) = ser.data_label(c) {
                        let (lx, al, fg) = match dl.position {
                            LabelPos::OutEnd => (x0.max(x1) + 3.0, HAlign::Left, TEXT),
                            _ => (x0.min(x1), HAlign::Center, if series_color(s, c).luminance() < 0.55 { Color::WHITE } else { TEXT }),
                        };
                        let lw = if dl.position == LabelPos::OutEnd { 60.0 } else { (x1 - x0).abs().max(20.0) };
                        cmds.push(label(chart, lx, by, lw, thick, &dl.text, 8.5, dl.bold, dl.color.unwrap_or(fg), al, VAlign::Middle));
                    }
                }
            } else {
                let n_ser = chart.series.len() as f32;
                let usable = row_h * 0.64;
                let bh = usable / n_ser;
                let gy = ry + (row_h - usable) * 0.5;
                for s in 0..chart.series.len() {
                    // Within a category the first series is drawn at the bottom, mirroring the category order.
                    let pos = if chart.cat_reverse { s } else { chart.series.len() - 1 - s };
                    let v = val(s, c);
                    let vx = plot_x + plot_w * frac(v);
                    let left = zero_x.min(vx);
                    let bw = (vx - zero_x).abs().max(0.5);
                    let ser = &chart.series[s];
                    let by = gy + pos as f32 * bh;
                    if !ser.no_fill {
                        cmds.push(Cmd::Rect { x: left, y: by, w: bw, h: (bh - 0.5).max(1.0), fill: Some(series_color(s, c)), stroke: None, radius: 0.0 });
                    }
                    if let Some(dl) = ser.data_label(c) {
                        cmds.push(label(chart, left + bw + 3.0, by - 2.0, 60.0, bh + 4.0, &dl.text, 8.5, dl.bold, dl.color.unwrap_or(TEXT), HAlign::Left, VAlign::Middle));
                    }
                }
            }
        }
        cmds.push(Cmd::Line { x1: zero_x, y1: plot_y, x2: zero_x, y2: plot_y + plot_h, stroke: Stroke::solid(AXIS, 0.75) });
        return cmds;
    }

    // ---- vertical columns / lines
    let axis_w = if chart.show_val_axis { ticks.iter().map(|t| tick_label(*t).len()).max().unwrap_or(1) as f32 * 4.6 * k + 10.0 } else { 8.0 };
    let plot_x = x + axis_w;
    let plot_y = cur_y + 8.0;
    let plot_w = (w - axis_w - 10.0).max(20.0);
    let plot_h = (bottom - 16.0 * k - plot_y).max(20.0);
    if chart.show_val_axis {
        for t in &ticks {
            let gy = plot_y + plot_h * (1.0 - frac(*t));
            cmds.push(Cmd::Line { x1: plot_x, y1: gy, x2: plot_x + plot_w, y2: gy, stroke: Stroke::solid(GRID, 0.5) });
            cmds.push(label(chart, x + 2.0, gy - 6.0, axis_w - 6.0, 12.0, &tick_label(*t), 8.0, false, TEXT, HAlign::Right, VAlign::Middle));
        }
    }
    let group_w = plot_w / n_cats as f32;
    let zero_y = plot_y + plot_h * (1.0 - frac(0.0));

    if chart.kind == ChartKind::Column {
        if stacked {
            let bar_w = group_w * 0.62;
            for c in 0..n_cats {
                let bx = plot_x + c as f32 * group_w + (group_w - bar_w) * 0.5;
                let (mut pos, mut neg) = (0.0f64, 0.0f64);
                for s in 0..chart.series.len() {
                    let v = val(s, c);
                    let (a, b) = if v >= 0.0 {
                        let r = (pos, pos + v);
                        pos += v;
                        r
                    } else {
                        let r = (neg, neg + v);
                        neg += v;
                        r
                    };
                    let y0 = plot_y + plot_h * (1.0 - frac(a));
                    let y1 = plot_y + plot_h * (1.0 - frac(b));
                    let top = y0.min(y1);
                    let bh = (y1 - y0).abs().max(0.5);
                    let ser = &chart.series[s];
                    if !ser.no_fill && v.abs() > 1e-9 {
                        cmds.push(Cmd::Rect { x: bx, y: top, w: bar_w, h: bh, fill: Some(series_color(s, c)), stroke: None, radius: 0.0 });
                    }
                    if let Some(dl) = ser.data_label(c) {
                        let (ly, fg) = match dl.position {
                            LabelPos::InEnd => (top + 2.0, if series_color(s, c).luminance() < 0.55 { Color::WHITE } else { TEXT }),
                            LabelPos::Center => (top + bh * 0.5 - 6.5, if series_color(s, c).luminance() < 0.55 && !ser.no_fill { Color::WHITE } else { TEXT }),
                            LabelPos::OutEnd => (top - 14.0 * k, TEXT),
                        };
                        cmds.push(label(chart, bx - 14.0, ly, bar_w + 28.0, 13.0, &dl.text, 8.5, dl.bold, dl.color.unwrap_or(fg), HAlign::Center, VAlign::Middle));
                    }
                }
            }
        } else {
            let n_ser = chart.series.len() as f32;
            let usable = group_w * 0.68;
            let bar_w = usable / n_ser;
            for c in 0..n_cats {
                let gx = plot_x + c as f32 * group_w + (group_w - usable) * 0.5;
                for s in 0..chart.series.len() {
                    let v = val(s, c);
                    let vy = plot_y + plot_h * (1.0 - frac(v));
                    let top = zero_y.min(vy);
                    let bh = (zero_y - vy).abs().max(0.5);
                    let ser = &chart.series[s];
                    let bx = gx + s as f32 * bar_w;
                    if !ser.no_fill {
                        cmds.push(Cmd::Rect { x: bx, y: top, w: (bar_w - 1.0).max(1.0), h: bh, fill: Some(series_color(s, c)), stroke: None, radius: 0.0 });
                    }
                    if let Some(dl) = ser.data_label(c) {
                        let ly = if dl.position == LabelPos::InEnd { top + 2.0 } else { top - 13.0 * k };
                        cmds.push(label(chart, bx - 16.0, ly, bar_w + 32.0, 13.0, &dl.text, 8.0, dl.bold, dl.color.unwrap_or(TEXT), HAlign::Center, VAlign::Middle));
                    }
                }
            }
        }
    } else {
        for s in 0..chart.series.len() {
            let ser = &chart.series[s];
            let col = ser.color.unwrap_or(pal(s));
            let pts: Vec<(f32, f32)> =
                (0..ser.values.len().min(n_cats)).map(|c| (plot_x + (c as f32 + 0.5) * group_w, plot_y + plot_h * (1.0 - frac(ser.values[c])))).collect();
            if pts.len() >= 2 {
                cmds.push(Cmd::Polygon { points: pts.clone(), fill: None, stroke: Some(Stroke::solid(col, 1.8)), closed: false });
            }
            for (c, (px, py)) in pts.iter().enumerate() {
                cmds.push(Cmd::Ellipse { cx: *px, cy: *py, rx: 2.4, ry: 2.4, fill: Some(col), stroke: None });
                if let Some(dl) = ser.data_label(c) {
                    cmds.push(label(chart, px - 30.0, py - 3.0 - 12.0 * k, 60.0, 12.0, &dl.text, 8.0, dl.bold, dl.color.unwrap_or(TEXT), HAlign::Center, VAlign::Middle));
                }
            }
        }
    }
    for c in 0..n_cats {
        cmds.push(label(chart, plot_x + c as f32 * group_w - 4.0, plot_y + plot_h + 3.0, group_w + 8.0, 14.0, &cat(c), 8.0, false, TEXT, HAlign::Center, VAlign::Top));
    }
    cmds.push(Cmd::Line { x1: plot_x, y1: zero_y, x2: plot_x + plot_w, y2: zero_y, stroke: Stroke::solid(AXIS, 0.75) });
    cmds
}
