//! Synthetic load for the shared text/PDF path: many small single-line text boxes, like a big spreadsheet.
//! `cargo run --release -p officelite-core --example stress -- [cells] [compress_level]`

use std::time::Instant;

use officelite_core::fonts::{FontCtx, FontSystem};
use officelite_core::ir::*;
use officelite_core::pdf::{PdfOptions, PdfWriter};

fn run_once(cells: usize, level: u8) -> (f64, f64, usize, usize) {
    let t0 = Instant::now();
    let mut ctx = FontCtx::new(FontSystem::global());
    let t_fonts = t0.elapsed();
    let mut out: Vec<u8> = Vec::new();
    let mut pdf = PdfWriter::new(&mut out, PdfOptions { compress_level: level, title: None });
    let texts = ["旅費交通費", "1,234,567", "営業部", "2026-01-15", "本システムは、文書変換処理の負荷を", "¥98,765", "12.5%", "佐藤"];
    let per_page = 12 * 45;
    let mut done = 0usize;
    let mut build = std::time::Duration::ZERO;
    let mut render = std::time::Duration::ZERO;
    while done < cells {
        let tb0 = Instant::now();
        let mut page = Page::new(A4_H, A4_W);
        for i in 0..per_page.min(cells - done) {
            let (r, c) = (i / 12, i % 12);
            let (x, y) = (30.0 + c as f32 * 64.0, 30.0 + r as f32 * 12.0);
            page.cmds.push(Cmd::Rect { x, y, w: 64.0, h: 12.0, fill: if r % 2 == 0 { Some(Color::rgb8(241, 245, 249)) } else { None }, stroke: Some(Stroke::solid(Color::rgb8(148, 163, 184), 0.5)), radius: 0.0 });
            let mut tb = TextBox::new(x, y, 64.0, 12.0, vec![Paragraph::simple(texts[(i + done) % texts.len()], FontSpec::sized(8.0), if c % 2 == 0 { HAlign::Left } else { HAlign::Right })]);
            tb.wrap = false;
            tb.clip = true;
            tb.valign = VAlign::Bottom;
            tb.pad = [2.0, 1.0, 2.0, 1.0];
            page.cmds.push(Cmd::TextBox(Box::new(tb)));
        }
        done += per_page.min(cells - done);
        build += tb0.elapsed();
        let tr = Instant::now();
        pdf.add_page(&page, &mut ctx);
        render += tr.elapsed();
    }
    let pages = pdf.page_count();
    let tf = Instant::now();
    pdf.finish().unwrap();
    let finish = tf.elapsed();
    let _ = (t_fonts, build, finish);
    if let Ok(path) = std::env::var("STRESS_OUT") {
        std::fs::write(path, &out).unwrap();
    }
    (render.as_secs_f64() * 1e3, t0.elapsed().as_secs_f64() * 1e3, pages, out.len())
}

fn main() {
    let cells: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(72_000);
    let level: u8 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(3);
    let repeat: usize = std::env::args().nth(3).and_then(|s| s.parse().ok()).unwrap_or(1);
    // Best of N: the minimum is the least disturbed measurement on a shared machine.
    let mut best = (f64::MAX, f64::MAX, 0, 0);
    for _ in 0..repeat {
        let r = run_once(cells, level);
        if r.1 < best.1 {
            best = r;
        }
    }
    println!("{} cells, {} pages, level {}: render pages {:.2} ms, total {:.2} ms, pdf {:.1} KiB (best of {})", cells, best.2, level, best.0, best.1, best.3 as f64 / 1024.0, repeat);
}
