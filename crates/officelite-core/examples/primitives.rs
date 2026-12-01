//! Draws every primitive of the page description once. Handy for eyeballing the PDF writer:
//! `cargo run --release -p officelite-core --example primitives -- out.pdf`

use officelite_core::fonts::{FontCtx, FontSystem};
use officelite_core::ir::*;
use officelite_core::pdf::{PdfOptions, PdfWriter};

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "primitives.pdf".into());
    let mut ctx = FontCtx::new(FontSystem::global());
    let file = std::fs::File::create(&out).unwrap();
    let mut pdf = PdfWriter::new(file, PdfOptions::default());
    let mut p = Page::new(A4_W, A4_H);
    let blue = Color::rgb8(0x25, 0x63, 0xEB);
    p.cmds.push(Cmd::Rect { x: 40.0, y: 40.0, w: 120.0, h: 60.0, fill: Some(blue), stroke: None, radius: 0.0 });
    p.cmds.push(Cmd::Rect { x: 180.0, y: 40.0, w: 120.0, h: 60.0, fill: Some(Color::rgb8(255, 200, 0).with_alpha(0.5)), stroke: Some(Stroke { color: Color::BLACK, width: 1.5, dash: Dash::Dashed }), radius: 14.0 });
    p.cmds.push(Cmd::Ellipse { cx: 380.0, cy: 70.0, rx: 50.0, ry: 30.0, fill: Some(Color::rgb8(13, 148, 136)), stroke: Some(Stroke { color: Color::BLACK, width: 1.0, dash: Dash::Dotted }) });
    p.cmds.push(Cmd::rotate_flip(30.0, false, false, 500.0, 70.0));
    p.cmds.push(Cmd::Rect { x: 460.0, y: 50.0, w: 80.0, h: 40.0, fill: Some(Color::rgb8(220, 38, 38)), stroke: None, radius: 0.0 });
    let mut tb = TextBox::new(460.0, 50.0, 80.0, 40.0, vec![Paragraph::simple("rot 30°", FontSpec::sized(11.0).with_color(Color::WHITE), HAlign::Center)]);
    tb.valign = VAlign::Middle;
    p.cmds.push(Cmd::TextBox(Box::new(tb)));
    p.cmds.push(Cmd::Pop);
    p.cmds.push(Cmd::Polygon { points: vec![(40.0, 130.0), (120.0, 130.0), (140.0, 150.0), (120.0, 170.0), (40.0, 170.0)], fill: Some(Color::rgb8(124, 58, 237)), stroke: None, closed: true });
    p.cmds.push(Cmd::Path {
        segs: vec![PathSeg::MoveTo(180.0, 170.0), PathSeg::CurveTo(200.0, 110.0, 260.0, 110.0, 280.0, 170.0), PathSeg::LineTo(230.0, 150.0), PathSeg::Close],
        fill: Some(Color::rgb8(234, 88, 12)),
        stroke: Some(Stroke::solid(Color::BLACK, 0.75)),
    });
    p.cmds.push(Cmd::Line { x1: 320.0, y1: 130.0, x2: 540.0, y2: 170.0, stroke: Stroke::solid(blue, 2.0) });

    // `OL_FAMILY=Inter` renders the styled-text line with a specific family (e.g. to test CFF fonts).
    let family = std::env::var("OL_FAMILY").map(|f| ctx.family(&f)).unwrap_or_default();
    let base = FontSpec { latin: family, ..FontSpec::sized(11.0) };
    let mk = |t: &str, f: FontSpec| TextSpan::new(t, f);
    let para = Paragraph {
        spans: vec![
            mk("通常 Regular, ", base),
            mk("太字 Bold, ", FontSpec { bold: true, ..base }),
            mk("斜体 Italic, ", FontSpec { italic: true, ..base }),
            mk("下線 Underline", FontSpec { underline: true, ..base }),
            mk(", ", base),
            mk("取消 Strike", FontSpec { strike: true, ..base }),
            mk(", x", base),
            mk("2", FontSpec { vert_align: VertAlign::Superscript, ..base }),
            mk(" H", base),
            mk("2", FontSpec { vert_align: VertAlign::Subscript, ..base }),
            mk("O, ", base),
            TextSpan { text: "ハイライト".into(), font: base, highlight: Some(Color::rgb8(254, 240, 138)), link: None },
            mk("、色付き", FontSpec { color: Color::rgb8(220, 38, 38), ..base }),
        ],
        ..Default::default()
    };
    p.cmds.push(Cmd::TextBox(Box::new(TextBox::new(40.0, 200.0, 500.0, 40.0, vec![para]))));
    let long = "両端揃えの段落です。日本語の禁則処理（句読点や括弧「テスト」）と English words mixed in the same paragraph を確認します。The quick brown fox jumps over the lazy dog. 行末が揃っていれば成功です。";
    for (i, al) in [HAlign::Left, HAlign::Justify, HAlign::Center, HAlign::Right].into_iter().enumerate() {
        let x = 40.0 + (i as f32 % 2.0) * 260.0;
        let y = 250.0 + (i / 2) as f32 * 110.0;
        p.cmds.push(Cmd::Rect { x, y, w: 240.0, h: 100.0, fill: None, stroke: Some(Stroke::solid(Color::rgb8(200, 200, 200), 0.5)), radius: 0.0 });
        let mut tb = TextBox::new(x, y, 240.0, 100.0, vec![Paragraph::simple(long, FontSpec::sized(9.5), al)]);
        tb.pad = [4.0; 4];
        p.cmds.push(Cmd::TextBox(Box::new(tb)));
    }
    let bullets: Vec<Paragraph> = ["第一の項目は折り返しても字下げが揃うことを確認するための長い文章です。", "Second item", "三番目"]
        .iter()
        .enumerate()
        .map(|(i, t)| Paragraph { indent_left: 18.0, first_line_indent: -18.0, bullet: Some(Bullet { text: if i == 1 { "2.".into() } else { "•".into() }, font: None }), ..Paragraph::simple(*t, FontSpec::sized(10.5), HAlign::Left) })
        .collect();
    p.cmds.push(Cmd::TextBox(Box::new(TextBox::new(40.0, 480.0, 240.0, 90.0, bullets))));
    let mut shrink = TextBox::new(300.0, 480.0, 240.0, 40.0, vec![Paragraph::simple("自動縮小: この文章は枠に収まるように文字サイズが段階的に小さくなります。Shrink to fit keeps the text inside the box.", FontSpec::sized(14.0), HAlign::Left)]);
    shrink.shrink_to_fit = true;
    p.cmds.push(Cmd::Rect { x: 300.0, y: 480.0, w: 240.0, h: 40.0, fill: None, stroke: Some(Stroke::solid(Color::rgb8(200, 200, 200), 0.5)), radius: 0.0 });
    p.cmds.push(Cmd::TextBox(Box::new(shrink)));

    let series = |name: &str, v: &[f64]| ChartSeries { name: name.into(), values: v.to_vec(), ..Default::default() };
    let chart = |x: f32, y: f32, kind: ChartKind, grouping: ChartGrouping| Chart {
        x,
        y,
        w: 250.0,
        h: 120.0,
        kind,
        title: Some(format!("{:?} / {:?}", kind, grouping)),
        categories: vec!["Q1".into(), "Q2".into(), "Q3".into(), "第4".into()],
        series: vec![series("売上", &[120.0, 180.0, 90.0, 210.0]), series("利益", &[30.0, 60.0, -20.0, 80.0])],
        grouping,
        cat_reverse: false,
        has_legend: true,
        show_val_axis: true,
        val_max: None,
        show_frame: true,
        font: FontSpec::default(),
        palette: vec![],
    };
    p.cmds.push(Cmd::Chart(Box::new(chart(40.0, 580.0, ChartKind::Column, ChartGrouping::Clustered))));
    p.cmds.push(Cmd::Chart(Box::new(chart(300.0, 580.0, ChartKind::Bar, ChartGrouping::Stacked))));
    p.cmds.push(Cmd::Chart(Box::new(chart(40.0, 705.0, ChartKind::Line, ChartGrouping::Clustered))));
    let mut pie = chart(300.0, 705.0, ChartKind::Pie, ChartGrouping::Clustered);
    pie.series.truncate(1);
    p.cmds.push(Cmd::Chart(Box::new(pie)));
    pdf.add_page(&p, &mut ctx);
    pdf.finish().unwrap();
    println!("wrote {}", out);
}
