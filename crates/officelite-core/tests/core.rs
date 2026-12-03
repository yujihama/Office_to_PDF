//! Tests of the format-independent core: ZIP reader, text layout, images and the PDF writer.

use std::sync::Arc;

use officelite_core::fonts::{FontCtx, FontSystem};
use officelite_core::image::{to_pdf_image, ImageKind, ImageSource};
use officelite_core::ir::{Cmd, Color, FontSpec, HAlign, Page, Paragraph, Stroke, TextBox, TextSpan};
use officelite_core::pdf::{PdfOptions, PdfWriter};
use officelite_core::text::layout_paragraph;
use officelite_core::zip::{rels_path, resolve_target, Zip};

fn ctx() -> Option<FontCtx> {
    let sys = FontSystem::global();
    if sys.face_count() == 0 {
        eprintln!("no system fonts found; skipping");
        return None;
    }
    Some(FontCtx::new(sys))
}

/// Build a ZIP archive in memory (method 0 = stored, 8 = deflate).
fn make_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data, method) in entries {
        let comp = if *method == 8 { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.to_vec() };
        let offset = out.len() as u32;
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04, 20, 0, 0, 0]);
        hdr.extend_from_slice(&method.to_le_bytes());
        hdr.extend_from_slice(&[0; 8]); // time, date, crc
        hdr.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        hdr.extend_from_slice(&(data.len() as u32).to_le_bytes());
        hdr.extend_from_slice(&(name.len() as u16).to_le_bytes());
        hdr.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&hdr);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&comp);
        central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02, 20, 0, 20, 0, 0, 0]);
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&[0; 8]);
        central.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_len = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

#[test]
fn zip_reads_stored_and_deflated_entries() {
    let big = "<a>".repeat(5000);
    let data = make_zip(&[("word/document.xml", big.as_bytes(), 8), ("docProps/app.xml", b"plain", 0)]);
    let zip = Zip::open(&data).unwrap();
    assert!(zip.contains("word/document.xml"));
    assert!(zip.contains("/word/document.xml"));
    assert!(zip.contains("WORD/Document.xml"), "part names are case-insensitive");
    assert_eq!(zip.read("word/document.xml").unwrap(), big.as_bytes());
    assert_eq!(zip.read_text("docProps/app.xml").unwrap(), "plain");
    assert!(zip.read("missing.xml").is_none());
}

#[test]
fn zip_rejects_garbage_and_enforces_size_limit() {
    assert!(Zip::open(b"not a zip").is_err());
    assert!(Zip::open(&[]).is_err());
    let big = vec![b'x'; 200_000];
    let data = make_zip(&[("a.xml", &big, 8)]);
    let zip = Zip::open_with_limits(&data, 1000, 1000).unwrap();
    assert!(zip.read("a.xml").is_none(), "entries above the limit must not be inflated");
    // A truncated archive must not panic.
    for cut in [10, data.len() / 2, data.len() - 5] {
        let _ = Zip::open(&data[..cut]).map(|z| z.read("a.xml"));
    }
}

#[test]
fn relationship_paths() {
    assert_eq!(rels_path("ppt/slides/slide1.xml"), "ppt/slides/_rels/slide1.xml.rels");
    assert_eq!(rels_path(""), "_rels/.rels");
    assert_eq!(resolve_target("ppt/slides/slide1.xml", "../media/image1.png"), "ppt/media/image1.png");
    assert_eq!(resolve_target("word/document.xml", "media/a.png"), "word/media/a.png");
    assert_eq!(resolve_target("word/document.xml", "/word/media/a.png"), "word/media/a.png");
}

fn line_texts(ctx: &mut FontCtx, text: &str, width: f32, align: HAlign) -> Vec<String> {
    let para = Paragraph::simple(text, FontSpec::sized(10.0), align);
    layout_paragraph(ctx, &para, width, 1.0, true).lines.iter().map(|l| l.runs.iter().map(|r| r.text.as_str()).collect::<String>()).collect()
}

#[test]
fn kinsoku_rules_are_respected() {
    let Some(mut ctx) = ctx() else { return };
    let text = "あいうえお、かきくけこ。さしすせそ「たちつてと」なにぬねの。はひふへほ";
    for width in (30..200).step_by(7) {
        let lines = line_texts(&mut ctx, text, width as f32, HAlign::Left);
        assert_eq!(lines.concat(), text, "no characters may be lost (width {})", width);
        for l in &lines {
            let first = l.chars().next().unwrap();
            let last = l.chars().last().unwrap();
            // Only checked when a line holds more than one character (narrow boxes force breaks).
            if l.chars().count() > 2 {
                assert!(!"、。」".contains(first), "line starts with closing punctuation: {:?} (width {})", l, width);
                assert!(last != '「', "line ends with an opening bracket: {:?} (width {})", l, width);
            }
        }
    }
}

#[test]
fn latin_words_stay_together_and_long_words_split() {
    let Some(mut ctx) = ctx() else { return };
    let lines = line_texts(&mut ctx, "The quick brown fox jumps over the lazy dog", 80.0, HAlign::Left);
    assert!(lines.len() > 1);
    for l in &lines {
        for w in l.split(' ') {
            assert!(["The", "quick", "brown", "fox", "jumps", "over", "the", "lazy", "dog", ""].contains(&w), "word was split: {:?}", l);
        }
        assert!(!l.starts_with(' ') && !l.ends_with(' '), "wrapped lines must not keep edge spaces: {:?}", l);
    }
    let long = line_texts(&mut ctx, "Pneumonoultramicroscopicsilicovolcanoconiosis", 60.0, HAlign::Left);
    assert!(long.len() > 1, "a word wider than the box must be broken");
    assert_eq!(long.concat(), "Pneumonoultramicroscopicsilicovolcanoconiosis");
}

#[test]
fn explicit_line_breaks_alignment_and_justification() {
    let Some(mut ctx) = ctx() else { return };
    let para = Paragraph::simple("one\ntwo\n", FontSpec::sized(10.0), HAlign::Right);
    let lay = layout_paragraph(&mut ctx, &para, 200.0, 1.0, true);
    assert_eq!(lay.lines.len(), 3, "a trailing line break yields an empty last line");
    let run = &lay.lines[0].runs[0];
    assert!((run.x + run.width - 200.0).abs() < 0.01, "right aligned text must end at the right edge");

    let text = "aaa bbb ccc ddd eee fff ggg hhh iii jjj kkk";
    let para = Paragraph::simple(text, FontSpec::sized(10.0), HAlign::Justify);
    let lay = layout_paragraph(&mut ctx, &para, 100.0, 1.0, true);
    assert!(lay.lines.len() >= 2);
    let first = &lay.lines[0];
    let end = first.runs.iter().map(|r| r.x + r.width).fold(0.0, f32::max);
    assert!((end - 100.0).abs() < 0.5, "justified line must span the full width, ends at {}", end);
    let last = lay.lines.last().unwrap();
    assert!(last.runs.iter().map(|r| r.x + r.width).fold(0.0, f32::max) < 99.0, "the last line stays left aligned");
}

#[test]
fn mixed_script_text_uses_font_fallback() {
    let Some(mut ctx) = ctx() else { return };
    let para = Paragraph { spans: vec![TextSpan::new("ABC日本語def", FontSpec::sized(12.0))], ..Default::default() };
    let lay = layout_paragraph(&mut ctx, &para, 500.0, 1.0, true);
    let runs = &lay.lines[0].runs;
    assert_eq!(runs.iter().map(|r| r.text.as_str()).collect::<String>(), "ABC日本語def");
    // Every character must have found a glyph somewhere (glyph id 0 = missing).
    let has_cjk_font = FontSystem::global().families().iter().any(|f| f.contains("gothic") || f.contains("cjk") || f.contains("ゴシック") || f.contains("unifont"));
    if has_cjk_font {
        for r in runs {
            assert!(r.glyphs.iter().all(|g| *g != 0), "missing glyph in run {:?}", r.text);
        }
    }
    assert!(lay.height > 12.0);
}

fn tiny_jpeg(w: u16, h: u16) -> Vec<u8> {
    let mut d = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    d.extend_from_slice(b"JFIF\0\x01\x01\x01\x00\x48\x00\x48\x00\x00");
    d.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
    d.extend_from_slice(&h.to_be_bytes());
    d.extend_from_slice(&w.to_be_bytes());
    d.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    d.extend_from_slice(&[0xFF, 0xD9]);
    d
}

fn tiny_png(w: u32, h: u32, color_type: u8) -> Vec<u8> {
    let ch = match color_type {
        2 => 3,
        6 => 4,
        _ => 1,
    };
    let mut raw = Vec::new();
    for y in 0..h {
        raw.push(0u8);
        for x in 0..w {
            for c in 0..ch {
                raw.push(if c == 3 { if (x + y) % 2 == 0 { 255 } else { 64 } } else { (x * 40 + y * 20 + c * 60) as u8 });
            }
        }
    }
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    let mut d = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |typ: &[u8; 4], body: &[u8]| {
        d.extend_from_slice(&(body.len() as u32).to_be_bytes());
        d.extend_from_slice(typ);
        d.extend_from_slice(body);
        d.extend_from_slice(&[0; 4]);
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    d
}

#[test]
fn jpeg_is_embedded_without_reencoding() {
    let jpg = tiny_jpeg(640, 480);
    let src = ImageSource::new(jpg.clone());
    assert_eq!(src.kind, ImageKind::Jpeg);
    assert_eq!((src.width, src.height), (640, 480));
    assert_eq!(src.dpi, (72.0, 72.0));
    let img = to_pdf_image(&src, 3).unwrap();
    assert_eq!(img.filter, "/DCTDecode");
    assert_eq!(img.data, jpg, "JPEG bytes must be passed through untouched");
    assert!(img.smask.is_none());
}

#[test]
fn png_without_alpha_reuses_its_compressed_stream() {
    let png = tiny_png(5, 4, 2);
    let src = ImageSource::new(png.clone());
    assert_eq!(src.kind, ImageKind::Png);
    let img = to_pdf_image(&src, 3).unwrap();
    assert_eq!(img.filter, "/FlateDecode");
    assert!(img.extra.contains("/Predictor 15") && img.extra.contains("/Colors 3") && img.extra.contains("/Columns 5"));
    // The stream is exactly the PNG's IDAT payload.
    assert!(png.windows(img.data.len()).any(|w| w == img.data.as_slice()));
    assert!(img.smask.is_none());
}

#[test]
fn png_with_alpha_gets_a_soft_mask() {
    let src = ImageSource::new(tiny_png(6, 3, 6));
    let img = to_pdf_image(&src, 3).unwrap();
    assert_eq!(img.colorspace, "/DeviceRGB");
    let mask = img.smask.expect("alpha channel must become a soft mask");
    let alpha = miniz_oxide::inflate::decompress_to_vec_zlib(&mask).unwrap();
    assert_eq!(alpha.len(), (6 + 1) * 3, "one predictor byte per row");
}

#[test]
fn unknown_image_data_is_rejected_gracefully() {
    for bytes in [&b""[..], b"GIF89a", b"\x89PNG\r\n\x1a\n", b"\xFF\xD8\xFF", b"random bytes that are no image at all"] {
        let src = ImageSource::new(bytes.to_vec());
        assert_eq!(src.kind, ImageKind::Unsupported);
        assert!(to_pdf_image(&src, 3).is_none());
    }
}

/// Minimal structural validation: every xref entry must point at the matching "N 0 obj".
fn check_pdf_structure(pdf: &[u8]) -> usize {
    assert!(pdf.starts_with(b"%PDF-1."));
    let tail = String::from_utf8_lossy(&pdf[pdf.len().saturating_sub(64)..]).to_string();
    assert!(tail.trim_end().ends_with("%%EOF"));
    let sx = pdf.windows(9).rposition(|w| w == b"startxref").unwrap();
    let xref_pos: usize = String::from_utf8_lossy(&pdf[sx + 9..]).split_whitespace().next().unwrap().parse().unwrap();
    let xref = String::from_utf8_lossy(&pdf[xref_pos..sx]).to_string();
    let mut lines = xref.lines();
    assert_eq!(lines.next(), Some("xref"));
    let count: usize = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut checked = 0;
    for (id, line) in lines.take(count).enumerate() {
        if id == 0 {
            continue;
        }
        let off: usize = line[..10].parse().unwrap();
        let expect = format!("{} 0 obj", id);
        assert!(pdf[off..].starts_with(expect.as_bytes()), "object {} is not at offset {}", id, off);
        checked += 1;
    }
    checked
}

#[test]
fn pdf_writer_produces_a_consistent_file() {
    let Some(mut ctx) = ctx() else { return };
    let mut out = Vec::new();
    let mut pdf = PdfWriter::new(&mut out, PdfOptions { compress_level: 0, title: Some("テスト Title".into()) });
    let image = Arc::new(ImageSource::new(tiny_png(6, 3, 6)));
    for i in 0..3 {
        let mut page = Page::new(300.0, 200.0);
        page.background = Some(Color::rgb8(240, 240, 255));
        page.cmds.push(Cmd::Rect { x: 10.0, y: 10.0, w: 100.0, h: 40.0, fill: Some(Color::rgb8(255, 0, 0).with_alpha(0.5)), stroke: Some(Stroke::solid(Color::BLACK, 1.0)), radius: 6.0 });
        page.cmds.push(Cmd::rotate_flip(30.0, false, false, 150.0, 100.0));
        page.cmds.push(Cmd::Ellipse { cx: 150.0, cy: 100.0, rx: 40.0, ry: 20.0, fill: None, stroke: Some(Stroke::solid(Color::rgb8(0, 0, 255), 2.0)) });
        page.cmds.push(Cmd::Pop);
        page.cmds.push(Cmd::Image { x: 200.0, y: 20.0, w: 60.0, h: 30.0, image: image.clone(), crop: Some([0.1, 0.0, 0.1, 0.0]) });
        let mut span = TextSpan::new(format!("Page {} ページ", i + 1), FontSpec { bold: true, underline: true, ..FontSpec::sized(14.0) });
        span.link = Some(Arc::from("https://example.com/a(b)"));
        page.cmds.push(Cmd::TextBox(Box::new(TextBox::new(20.0, 120.0, 260.0, 60.0, vec![Paragraph { spans: vec![span], ..Default::default() }]))));
        // Unbalanced push must not corrupt the following page.
        page.cmds.push(Cmd::PushClip { x: 0.0, y: 0.0, w: 10.0, h: 10.0 });
        pdf.add_page(&page, &mut ctx);
    }
    assert_eq!(pdf.page_count(), 3);
    pdf.finish().unwrap();
    let objects = check_pdf_structure(&out);
    assert!(objects > 10);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("/Count 3"));
    assert!(text.contains("/Subtype /Link") && text.contains("https://example.com/a\\(b\\)"));
    assert!(text.contains("/SMask"), "transparent PNG keeps its alpha");
    assert_eq!(text.matches("/Subtype /Image /Width 6").count(), 2, "the shared image (colour + mask) is embedded once, not per page");
    assert!(text.contains("/ca 0.5"), "fill opacity is preserved");
    assert!(text.contains("/Title <FEFF"), "non-ASCII titles are written as UTF-16");
    assert!(text.contains("/ToUnicode"));
}

#[test]
fn empty_document_still_yields_one_page() {
    let mut out = Vec::new();
    let pdf = PdfWriter::new(&mut out, PdfOptions::default());
    pdf.finish().unwrap();
    check_pdf_structure(&out);
    assert!(String::from_utf8_lossy(&out).contains("/Count 1"));
}

#[test]
fn output_is_deterministic() {
    let Some(mut ctx) = ctx() else { return };
    let render = |ctx: &mut FontCtx| {
        let mut out = Vec::new();
        let mut pdf = PdfWriter::new(&mut out, PdfOptions::default());
        let mut page = Page::new(300.0, 200.0);
        page.cmds.push(Cmd::TextBox(Box::new(TextBox::new(20.0, 20.0, 260.0, 60.0, vec![Paragraph::simple("同じ入力は同じ出力 same in, same out", FontSpec::sized(11.0), HAlign::Center)]))));
        pdf.add_page(&page, ctx);
        pdf.finish().unwrap();
        out
    };
    let a = render(&mut ctx);
    let b = render(&mut ctx);
    assert_eq!(a, b, "identical input must give byte-identical PDFs");
}

// ---------------------------------------------------------------- multilingual text

fn has_family(part: &str) -> bool {
    FontSystem::global().families().iter().any(|f| f.contains(part))
}

fn layout_one(ctx: &mut FontCtx, text: &str, dir: officelite_core::ir::TextDir, width: f32) -> officelite_core::text::ParaLayout {
    let para = Paragraph { dir, ..Paragraph::simple(text, FontSpec::sized(12.0), HAlign::Left) };
    layout_paragraph(ctx, &para, width, 1.0, true)
}

#[test]
fn arabic_is_shaped_and_laid_out_right_to_left() {
    let Some(mut ctx) = ctx() else { return };
    if !has_family("arabic") && !has_family("dejavu sans") {
        return;
    }
    let lay = layout_one(&mut ctx, "مرحبا بالعالم", officelite_core::ir::TextDir::Rtl, 300.0);
    assert_eq!(lay.lines.len(), 1);
    let runs = &lay.lines[0].runs;
    assert!(runs.iter().all(|r| r.shaped.as_ref().map(|s| s.rtl).unwrap_or(false)), "Arabic must go through the shaping engine as RTL");
    assert!(runs.iter().all(|r| r.glyphs.iter().all(|g| *g != 0)), "every Arabic letter must have a glyph");
    // Contextual forms: the two occurrences of "ل" (lam) in different positions use different glyphs,
    // so the number of distinct glyphs is larger than in an unshaped mapping would suggest; at least
    // check that the text keeps reading order and the line is right aligned (start = right).
    let text: String = runs.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().concat();
    assert!(text.contains("مرحبا") && text.contains("بالعالم"));
    let right = runs.iter().map(|r| r.x + r.width).fold(0.0, f32::max);
    assert!((right - 300.0).abs() < 0.5, "RTL paragraph must start at the right edge, ends at {}", right);
    // Reading order: the first word is drawn to the right of the second one (when they ended up in
    // separate runs; inside one RTL run the glyphs themselves are in visual order).
    let run_of = |w: &str| runs.iter().position(|r| r.text.contains(w)).unwrap();
    let (a, b) = (run_of("مرحبا"), run_of("بالعالم"));
    if a != b {
        assert!(runs[a].x > runs[b].x);
    } else {
        assert!(runs[a].text.starts_with("مرحبا"), "run text is kept in reading order");
    }
}

#[test]
fn mixed_direction_keeps_latin_and_numbers_left_to_right() {
    let Some(mut ctx) = ctx() else { return };
    if !has_family("hebrew") && !has_family("dejavu sans") {
        return;
    }
    let lay = layout_one(&mut ctx, "שלום ABC 123 עולם", officelite_core::ir::TextDir::Rtl, 400.0);
    let runs = &lay.lines[0].runs;
    let pos = |w: &str| runs.iter().find(|r| r.text.contains(w)).map(|r| r.x).unwrap_or_else(|| panic!("{} missing in {:?}", w, runs));
    // UAX #9: "ABC 123" forms one left-to-right sequence inside the right-to-left line, so the
    // visual order from left to right is: עולם, ABC 123, שלום.
    assert!(pos("שלום") > pos("123"));
    assert!(pos("123") >= pos("ABC"));
    assert!(pos("ABC") > pos("עולם"));
    let ltr = runs.iter().find(|r| r.text.contains("ABC")).unwrap();
    if ltr.text.contains("123") {
        assert!(ltr.text.find("ABC") < ltr.text.find("123"), "the LTR sequence keeps its internal order");
    }
    let abc = runs.iter().find(|r| r.text.contains("ABC")).unwrap();
    assert!(abc.shaped.as_ref().map(|s| !s.rtl).unwrap_or(true), "Latin inside RTL text stays left-to-right");
}

#[test]
fn indic_and_thai_are_shaped() {
    let Some(mut ctx) = ctx() else { return };
    if has_family("devanagari") {
        let lay = layout_one(&mut ctx, "क्षत्रिय", officelite_core::ir::TextDir::Ltr, 300.0);
        let runs = &lay.lines[0].runs;
        let glyphs: usize = runs.iter().map(|r| r.glyphs.len()).sum();
        // 8 code points; conjuncts (क्ष, त्र) collapse into fewer glyphs.
        assert!(glyphs < "क्षत्रिय".chars().count(), "Devanagari conjuncts must be formed (got {} glyphs)", glyphs);
        assert!(runs.iter().all(|r| r.shaped.is_some()));
    }
    if has_family("thai") {
        let lay = layout_one(&mut ctx, "สวัสดีครับ ยินดีต้อนรับ", officelite_core::ir::TextDir::Ltr, 1000.0);
        assert!(lay.lines[0].runs.iter().any(|r| r.shaped.is_some()));
        assert!(lay.lines[0].runs.iter().all(|r| r.glyphs.iter().all(|g| *g != 0)));
    }
}

#[test]
fn every_script_finds_a_font() {
    let Some(mut ctx) = ctx() else { return };
    // Only scripts for which some installed font has glyphs are checked.
    let samples = [
        ("Ж", "dejavu"),
        ("Ω", "dejavu"),
        ("ễ", "liberation"),
        ("中文", "cjk"),
        ("한국어", "cjk"),
        ("ไทย", "thai"),
        ("ქართ", "georgian"),
        ("Հայ", "armenian"),
        ("አማ", "ethiopic"),
        ("ខ្មែរ", "khmer"),
        ("বাংলা", "bengali"),
        ("தமிழ்", "tamil"),
        ("→✓★", "dejavu"),
    ];
    for (text, family) in samples {
        if !has_family(family) {
            continue;
        }
        let lay = layout_one(&mut ctx, text, officelite_core::ir::TextDir::Auto, 500.0);
        for r in &lay.lines[0].runs {
            assert!(r.glyphs.iter().all(|g| *g != 0), "{:?} rendered with missing glyphs (font {})", text, r.face.ps_name);
        }
    }
}

#[test]
fn han_glyph_style_follows_the_document_language() {
    let Some(mut ctx) = ctx() else { return };
    if !(has_family("noto sans cjk sc") && has_family("noto sans cjk jp")) {
        return;
    }
    use officelite_core::script::CjkLang;
    let face_for = |ctx: &mut FontCtx, lang: CjkLang| {
        ctx.set_cjk_lang(lang);
        let lay = layout_one(ctx, "骨直角", officelite_core::ir::TextDir::Auto, 500.0);
        lay.lines[0].runs[0].face.ps_name.to_lowercase()
    };
    assert!(face_for(&mut ctx, CjkLang::Ja).contains("jp"));
    assert!(face_for(&mut ctx, CjkLang::ZhHans).contains("sc"));
    assert!(face_for(&mut ctx, CjkLang::ZhHant).contains("tc"));
    assert!(face_for(&mut ctx, CjkLang::Ko).contains("kr"));
}

#[test]
fn shaped_text_survives_pdf_output() {
    let Some(mut ctx) = ctx() else { return };
    let mut out = Vec::new();
    let mut pdf = PdfWriter::new(&mut out, PdfOptions { compress_level: 0, title: None });
    let mut page = Page::new(400.0, 200.0);
    for (i, (t, dir)) in [("مرحبا بالعالم 2026", officelite_core::ir::TextDir::Rtl), ("नमस्ते दुनिया", officelite_core::ir::TextDir::Ltr), ("שלום English", officelite_core::ir::TextDir::Auto)].into_iter().enumerate() {
        let para = Paragraph { dir, ..Paragraph::simple(t, FontSpec::sized(12.0), HAlign::Left) };
        page.cmds.push(Cmd::TextBox(Box::new(TextBox::new(10.0, 10.0 + i as f32 * 40.0, 380.0, 40.0, vec![para]))));
    }
    pdf.add_page(&page, &mut ctx);
    pdf.finish().unwrap();
    check_pdf_structure(&out);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("] TJ"), "shaped runs are positioned glyph by glyph");
    assert!(!text.contains("Ts [<") || text.contains("0 Ts"), "text rise must be reset after marks");
}

#[test]
fn cjk_after_rtl_text_still_breaks_between_characters() {
    let Some(mut ctx) = ctx() else { return };
    let text = "Global summary / ملخص عالمي / 全球摘要";
    let full = layout_one(&mut ctx, text, officelite_core::ir::TextDir::Ltr, 2000.0).lines[0].width;
    // A width that cuts into the CJK word: the line must break inside it, not before it.
    let lay = layout_one(&mut ctx, text, officelite_core::ir::TextDir::Ltr, full - 14.0);
    let first: String = lay.lines[0].runs.iter().map(|r| r.text.as_str()).collect();
    assert!(first.contains('全'), "first line should end inside the CJK word: {:?}", first);
}

// ---------------------------------------------------------------- image output

fn dark_pixels(img: &officelite_core::raster::RgbImage) -> usize {
    img.data.chunks(3).filter(|p| p[0] < 128 && p[1] < 128 && p[2] < 128).count()
}

#[test]
fn raster_draws_text_in_rotated_and_clipped_boxes() {
    let Some(mut ctx) = ctx() else { return };
    use officelite_core::raster::Rasterizer;
    let mut counts = Vec::new();
    for deg in [0.0f32, 30.0, 90.0, 180.0] {
        let mut p = Page::new(200.0, 200.0);
        p.cmds.push(Cmd::rotate_flip(deg, false, false, 100.0, 100.0));
        p.cmds.push(Cmd::PushClip { x: 40.0, y: 80.0, w: 120.0, h: 40.0 });
        p.cmds.push(Cmd::TextBox(Box::new(TextBox::new(40.0, 80.0, 120.0, 40.0, vec![Paragraph::simple("HELLO WORLD", FontSpec::sized(14.0), HAlign::Left)]))));
        p.cmds.push(Cmd::Pop);
        p.cmds.push(Cmd::Pop);
        let img = Rasterizer::new().render(&p, &mut ctx, 144.0, 1 << 30);
        assert_eq!((img.width, img.height), (400, 400));
        counts.push(dark_pixels(&img));
    }
    // The same text drawn at any angle covers a similar number of pixels.
    let base = counts[0] as f32;
    assert!(base > 200.0, "text must be visible: {:?}", counts);
    for c in &counts {
        assert!((*c as f32 - base).abs() / base < 0.35, "rotated text differs too much: {:?}", counts);
    }
}

#[test]
fn raster_respects_clip_and_background() {
    let Some(mut ctx) = ctx() else { return };
    use officelite_core::raster::Rasterizer;
    let mut p = Page::new(100.0, 100.0);
    p.background = Some(Color::rgb8(0, 0, 255));
    p.cmds.push(Cmd::PushClip { x: 0.0, y: 0.0, w: 50.0, h: 100.0 });
    p.cmds.push(Cmd::Rect { x: 0.0, y: 0.0, w: 100.0, h: 100.0, fill: Some(Color::rgb8(255, 0, 0)), stroke: None, radius: 0.0 });
    p.cmds.push(Cmd::Pop);
    let img = Rasterizer::new().render(&p, &mut ctx, 72.0, 1 << 30);
    let px = |x: usize, y: usize| &img.data[(y * 100 + x) * 3..(y * 100 + x) * 3 + 3];
    assert_eq!(px(10, 50), &[255, 0, 0], "inside the clip");
    assert_eq!(px(90, 50), &[0, 0, 255], "outside the clip keeps the background");
}

// ---------------------------------------------------------------- worksheet shapes

/// A worksheet drawing with shapes (no pictures or charts) — e.g. a flowchart built from
/// rectangles and connectors — must be drawn, not skipped.
#[test]
fn worksheet_shapes_and_connectors_are_drawn() {
    if ctx().is_none() {
        return;
    }
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    let wb = br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Flow" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
    let sheet = br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData/><drawing r:id="rId1"/></worksheet>"#;
    let sheet_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/></Relationships>"#;
    // Red rectangle at (100,100)-(200,150) pt, a blue vertical connector below it, and a green
    // ellipse anchored to cells (B10:D14) - inside a group to exercise group transforms.
    let drawing = br#"<?xml version="1.0" encoding="UTF-8"?><xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
<xdr:absoluteAnchor><xdr:pos x="1270000" y="1270000"/><xdr:ext cx="1270000" cy="635000"/><xdr:sp><xdr:nvSpPr><xdr:cNvPr id="2" name="box"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="1270000" y="1270000"/><a:ext cx="1270000" cy="635000"/></a:xfrm><a:prstGeom prst="roundRect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></xdr:spPr><xdr:txBody><a:bodyPr anchor="ctr"/><a:p><a:r><a:rPr sz="1100"/><a:t>Start</a:t></a:r></a:p></xdr:txBody></xdr:sp><xdr:clientData/></xdr:absoluteAnchor>
<xdr:absoluteAnchor><xdr:pos x="1905000" y="1905000"/><xdr:ext cx="1" cy="635000"/><xdr:cxnSp macro=""><xdr:nvCxnSpPr><xdr:cNvPr id="3" name="edge"/><xdr:cNvCxnSpPr/></xdr:nvCxnSpPr><xdr:spPr><a:xfrm><a:off x="1905000" y="1905000"/><a:ext cx="0" cy="635000"/></a:xfrm><a:prstGeom prst="straightConnector1"><a:avLst/></a:prstGeom><a:ln w="38100"><a:solidFill><a:srgbClr val="0000FF"/></a:solidFill><a:tailEnd type="triangle"/></a:ln></xdr:spPr></xdr:cxnSp><xdr:clientData/></xdr:absoluteAnchor>
<xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>14</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>18</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="4" name="g"/><xdr:cNvGrpSpPr/></xdr:nvGrpSpPr><xdr:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1219200" cy="762000"/><a:chOff x="0" y="0"/><a:chExt cx="1219200" cy="762000"/></a:xfrm></xdr:grpSpPr><xdr:sp><xdr:nvSpPr><xdr:cNvPr id="5" name="oval"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1219200" cy="762000"/></a:xfrm><a:prstGeom prst="ellipse"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="00FF00"/></a:solidFill></xdr:spPr></xdr:sp></xdr:grpSp><xdr:clientData/></xdr:twoCellAnchor>
</xdr:wsDr>"#;
    let zip = make_zip(&[
        ("[Content_Types].xml", ct, 8),
        ("_rels/.rels", rels, 8),
        ("xl/workbook.xml", wb, 8),
        ("xl/_rels/workbook.xml.rels", wb_rels, 8),
        ("xl/worksheets/sheet1.xml", sheet, 8),
        ("xl/worksheets/_rels/sheet1.xml.rels", sheet_rels, 8),
        ("xl/drawings/drawing1.xml", drawing, 8),
    ]);
    let conv = officelite_core::Converter::new(officelite_core::Options::default());
    let opts = officelite_core::raster::ImageOptions { format: officelite_core::raster::ImageFormat::Png, dpi: 72.0, threads: 1, ..Default::default() };
    let mut pages = Vec::new();
    conv.convert_to_images(&zip, Some("flow.xlsx"), &opts, &mut |_, png| {
        pages.push(png);
        Ok(())
    })
    .expect("conversion succeeds");
    assert_eq!(pages.len(), 1);
    let img = officelite_core::image::decode_rgba(&ImageSource::new(pages.remove(0)), 1 << 30).expect("valid png");
    let count = |pred: &dyn Fn(&[u8]) -> bool| img.data.chunks(4).filter(|p| pred(p)).count();
    let red = count(&|p| p[0] > 200 && p[1] < 60 && p[2] < 60);
    let blue = count(&|p| p[2] > 200 && p[0] < 60 && p[1] < 60);
    let green = count(&|p| p[1] > 200 && p[0] < 60 && p[2] < 60);
    // 100 x 50 pt box (minus rounded corners and its label), a 3 pt x ~50 pt line, a ~96 x 60 pt ellipse.
    assert!(red > 3500, "rectangle missing: {red} red pixels");
    assert!(blue > 100, "connector missing: {blue} blue pixels");
    assert!(green > 3000, "grouped ellipse missing: {green} green pixels");
}

// ---------------------------------------------------------------- automatic sheet layout

/// A one-sheet workbook: a bold header row, then `rows` data rows of `cols` columns, with a blank
/// row after every `block` rows.
fn table_xlsx(rows: u32, cols: u32, block: u32) -> Vec<u8> {
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    let wb = br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="T" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;
    let styles = br#"<?xml version="1.0" encoding="UTF-8"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="2"><font><sz val="11"/><name val="Calibri"/></font><font><b/><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellXfs count="2"><xf fontId="0" fillId="0" borderId="0"/><xf fontId="1" fillId="0" borderId="0" applyFont="1"/></cellXfs></styleSheet>"#;
    let col = |c: u32| -> String { ((b'A' + c as u8) as char).to_string() };
    let mut sheet = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1">"#);
    for c in 0..cols {
        sheet.push_str(&format!(r#"<c r="{}1" t="inlineStr" s="1"><is><t>Head{}</t></is></c>"#, col(c), c));
    }
    sheet.push_str("</row>");
    let mut r = 2;
    for i in 0..rows {
        if block > 0 && i > 0 && i % block == 0 {
            r += 1; // blank row between blocks
        }
        sheet.push_str(&format!(r#"<row r="{}">"#, r));
        for c in 0..cols {
            sheet.push_str(&format!(r#"<c r="{}{}"><v>{}</v></c>"#, col(c), r, i * 10 + c));
        }
        sheet.push_str("</row>");
        r += 1;
    }
    sheet.push_str("</sheetData></worksheet>");
    make_zip(&[
        ("[Content_Types].xml", ct, 8),
        ("_rels/.rels", rels, 8),
        ("xl/workbook.xml", wb, 8),
        ("xl/_rels/workbook.xml.rels", wb_rels, 8),
        ("xl/styles.xml", styles, 8),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes(), 8),
    ])
}

/// Page sizes (points) of a converted workbook, read from the PDF's MediaBox entries.
fn page_sizes(data: &[u8], layout: officelite_core::SheetLayout) -> Vec<(f32, f32)> {
    let opts = officelite_core::Options { sheet_layout: layout, compress_level: 0, ..Default::default() };
    let (pdf, _) = officelite_core::Converter::new(opts).convert_to_vec(data, Some("t.xlsx")).expect("converts");
    let text = String::from_utf8_lossy(&pdf);
    text.match_indices("/MediaBox [0 0 ")
        .map(|(i, m)| {
            let rest = &text[i + m.len()..];
            let mut it = rest.split(|c: char| c == ' ' || c == ']').filter(|s| !s.is_empty());
            (it.next().unwrap().parse().unwrap(), it.next().unwrap().parse().unwrap())
        })
        .collect()
}

#[test]
fn automatic_sheet_layouts() {
    if ctx().is_none() {
        return;
    }
    use officelite_core::SheetLayout;
    // 12 columns x 30 rows: wider than A4 portrait at 100 %; the automatic layout keeps one page.
    let small = table_xlsx(30, 12, 0);
    assert!(page_sizes(&small, SheetLayout::Print).len() >= 2, "print settings split it by columns");
    let auto = page_sizes(&small, SheetLayout::Auto);
    assert_eq!(auto.len(), 1, "fits one readable page: {:?}", auto);
    assert!(auto[0].0 > auto[0].1, "landscape suits a wide table");
    // Content layout: the page is as large as the table plus small margins.
    let content = page_sizes(&small, SheetLayout::Content);
    assert_eq!(content.len(), 1);
    assert!(content[0].0 < 900.0 && content[0].1 < 600.0, "{:?}", content);
    // 400 rows: one page would be unreadable, so readable A4 pages are used instead.
    let long = table_xlsx(400, 6, 25);
    let pages = page_sizes(&long, SheetLayout::Auto);
    assert!(pages.len() >= 5, "{:?}", pages.len());
    assert!(pages.iter().all(|p| (p.0 - 595.28).abs() < 0.5 && (p.1 - 841.89).abs() < 0.5), "A4 portrait throughout");
    assert_eq!(page_sizes(&long, SheetLayout::OnePage).len(), 1);
}

#[test]
fn per_sheet_rules_and_descriptions() {
    if ctx().is_none() {
        return;
    }
    use officelite_core::sheet_rules::{SheetReport, SheetRule};
    let describe = |data: &[u8], rules: &[&str]| -> (SheetReport, usize) {
        let opts = officelite_core::Options { sheet_rules: rules.iter().map(|r| SheetRule::parse(r).unwrap()).collect(), compress_level: 0, ..Default::default() };
        let conv = officelite_core::Converter::new(opts);
        let rep = conv.describe_sheets(data, Some("t.xlsx"), None).expect("describes").remove(0);
        let (_, stats) = conv.convert_to_vec(data, Some("t.xlsx")).expect("converts");
        (rep, stats.pages)
    };
    let long = table_xlsx(400, 6, 25);

    // Long table: split by rows only, header repeated, the description matches the output.
    let (r, pages) = describe(&long, &["T:layout=rows"]);
    assert_eq!((r.name.as_str(), r.pattern), ("T", "rows"));
    assert_eq!(r.repeat_rows, Some((1, 1)));
    assert_eq!(r.pages.len(), pages);
    assert!(pages > 3);
    for (i, pg) in r.pages.iter().enumerate() {
        assert_eq!(pg.page, i + 1);
        assert_eq!((pg.range.c1, pg.range.c2), (1, 6), "every page shows all columns");
    }
    for w in r.pages.windows(2) {
        assert_eq!(w[0].range.r2 + 1, w[1].range.r1, "rows follow on without gaps or repeats");
    }

    // A chosen range on one page.
    let (r, pages) = describe(&long, &["T:range=A1:C50,layout=one-page"]);
    assert_eq!((pages, r.pages[0].range.to_a1()), (1, "A1:C50".to_string()));

    // Overlapping tiles: each page starts before the previous one ends.
    let (r, _) = describe(&long, &["*:layout=flow", "T:overlap=20%"]);
    assert_eq!(r.pattern, "flow");
    assert!(r.pages.len() > 2);
    for w in r.pages.windows(2) {
        assert!(w[1].range.r1 <= w[0].range.r2 && w[1].range.r2 > w[0].range.r2, "{:?}", r.pages);
    }

    // Wide table: split by columns only, the key column repeated.
    let wide = table_xlsx(30, 26, 0);
    let (r, pages) = describe(&wide, &["#1:layout=columns,repeat-cols=A:A"]);
    assert_eq!(r.pattern, "columns");
    assert_eq!(r.repeat_cols, Some((1, 1)));
    assert!(pages >= 2 && r.pages.len() == pages);
    assert!(r.pages.iter().all(|pg| pg.range.r1 == 1 && pg.range.r2 == 31), "every page shows all rows");

    // Skipped sheets produce no pages (the document becomes one blank page, as when empty).
    let (r, _) = describe(&long, &["T:skip"]);
    assert_eq!((r.pattern, r.pages.len()), ("skipped", 0));
}

/// A diagram of labelled boxes on a regular grid: `cols` x `rows` boxes, each two columns wide and
/// three rows high, with a free column / three free rows between them.
fn box_grid_xlsx(cols: u32, rows: u32) -> Vec<u8> {
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    let wb = br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Flow" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let wb_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
    let sheet = br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData/><drawing r:id="rId1"/></worksheet>"#;
    let sheet_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/></Relationships>"#;
    let mut d = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">"#);
    let mut id = 2;
    for j in 0..rows {
        for k in 0..cols {
            let (c, r) = (3 * k, 6 * j + 1);
            d.push_str(&format!(r#"<xdr:twoCellAnchor><xdr:from><xdr:col>{c}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{r}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>{c2}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{r2}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:sp><xdr:nvSpPr><xdr:cNvPr id="{id}" name="b{id}"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1219200" cy="571500"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="DDEEFF"/></a:solidFill><a:ln w="9525"><a:solidFill><a:srgbClr val="335577"/></a:solidFill></a:ln></xdr:spPr><xdr:txBody><a:bodyPr anchor="ctr"/><a:p><a:r><a:rPr sz="1000"/><a:t>Step {id}</a:t></a:r></a:p></xdr:txBody></xdr:sp><xdr:clientData/></xdr:twoCellAnchor>"#, c2 = c + 2, r2 = r + 3));
            id += 1;
        }
    }
    d.push_str("</xdr:wsDr>");
    make_zip(&[
        ("[Content_Types].xml", ct, 8),
        ("_rels/.rels", rels, 8),
        ("xl/workbook.xml", wb, 8),
        ("xl/_rels/workbook.xml.rels", wb_rels, 8),
        ("xl/worksheets/sheet1.xml", sheet, 8),
        ("xl/worksheets/_rels/sheet1.xml.rels", sheet_rels, 8),
        ("xl/drawings/drawing1.xml", d.as_bytes(), 8),
    ])
}

#[test]
fn diagram_tiles_have_no_thin_pages_and_cut_no_box() {
    if ctx().is_none() {
        return;
    }
    let opts = officelite_core::Options { sheet_layout: officelite_core::SheetLayout::Flow, ..Default::default() };
    let conv = officelite_core::Converter::new(opts);
    // Widths from just over one page to several pages, so the last page of a band would often
    // hold only a sliver of boxes if pages were simply filled from the left.
    for cols in 8..=30 {
        let data = box_grid_xlsx(cols, 12);
        let rep = conv.describe_sheets(&data, Some("flow.xlsx"), None).expect("describes").remove(0);
        assert_eq!(rep.pattern, "flow");
        assert_eq!(rep.thin_pages, 0, "{} box columns: {:?}", cols, rep.pages.iter().map(|p| (p.range.to_a1(), p.fill)).collect::<Vec<_>>());
        assert!(rep.text_pt.unwrap() >= 6.99, "text stays readable: {:?}", rep.text_pt);
        // Every box (columns 3k+1..3k+2, rows 6j+2..6j+4) is whole on at least one page.
        for j in 0..12u32 {
            for k in 0..cols {
                let (c1, c2, r1, r2) = (3 * k + 1, 3 * k + 2, 6 * j + 2, 6 * j + 4);
                assert!(
                    rep.pages.iter().any(|p| p.range.c1 <= c1 && p.range.c2 >= c2 && p.range.r1 <= r1 && p.range.r2 >= r2),
                    "{} box columns: box at column {} row {} is cut on every page",
                    cols,
                    c1,
                    r1
                );
            }
        }
    }
}
