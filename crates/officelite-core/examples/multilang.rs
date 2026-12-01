//! Renders the same kinds of text in many languages / scripts, one paragraph each.
//! `cargo run --release -p officelite-core --example multilang -- out.pdf`

use officelite_core::fonts::{FontCtx, FontSystem};
use officelite_core::ir::*;
use officelite_core::pdf::{PdfOptions, PdfWriter};
use officelite_core::script::CjkLang;

pub const SAMPLES: &[(&str, &str, TextDir)] = &[
    ("English", "The quick brown fox jumps over the lazy dog. Office documents to PDF.", TextDir::Ltr),
    ("Français / Deutsch", "Œuvre déjà vue — Größe, Straße, Übermäßig; ½ € «guillemets».", TextDir::Ltr),
    ("Tiếng Việt", "Tiếng Việt có dấu: Hà Nội, Đà Nẵng, Thành phố Hồ Chí Minh.", TextDir::Ltr),
    ("Ελληνικά / Русский", "Καλημέρα κόσμε — Съешь же ещё этих мягких французских булок.", TextDir::Ltr),
    ("日本語", "日本語の禁則処理（句読点や括弧「テスト」）と、ひらがな・カタカナ・漢字の混在文です。", TextDir::Ltr),
    ("简体中文", "这是一份简体中文报告，用于检查字体回退与换行。骨、直、角、海等字形应为中国大陆样式。", TextDir::Ltr),
    ("繁體中文", "這是一份繁體中文報告，用於檢查字型回退與換行。", TextDir::Ltr),
    ("한국어", "한국어 문서 변환 테스트입니다. 띄어쓰기 단위로 줄이 바뀌어야 합니다.", TextDir::Ltr),
    ("العربية", "مرحبا بالعالم. هذا نص عربي لاختبار التشكيل والاتجاه من اليمين إلى اليسار مع رقم 2026 وكلمة PDF.", TextDir::Rtl),
    ("فارسی", "این یک متن فارسی است که نیم‌فاصله را آزمایش می‌کند.", TextDir::Rtl),
    ("עברית", "שלום עולם! זהו מסמך בעברית עם מספר 123 ומילה English באמצע.", TextDir::Rtl),
    ("हिन्दी", "नमस्ते दुनिया। यह हिन्दी पाठ संयुक्ताक्षर क्षत्रिय और मात्राओं की जाँच करता है।", TextDir::Ltr),
    ("বাংলা / தமிழ்", "বাংলা লেখা পরীক্ষা — தமிழ் எழுத்துக்கள் சோதனை", TextDir::Ltr),
    ("ไทย", "ภาษาไทยเป็นภาษาที่ไม่มีการเว้นวรรคระหว่างคำ สวัสดีครับ ยินดีต้อนรับ", TextDir::Ltr),
    ("ქართული / Հայերեն", "გამარჯობა მსოფლიო — Բարեւ աշխարհ", TextDir::Ltr),
    ("አማርኛ / ខ្មែរ", "ሰላም ልዑል — សួស្តី​ពិភពលោក", TextDir::Ltr),
    ("Symbols", "→ ✓ ★ ① ∑ ∞ ≠ ™ € ¥ £ ₹ ₩", TextDir::Ltr),
];

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "multilang.pdf".into());
    let lang = std::env::args().nth(2).and_then(|t| CjkLang::from_tag(&t)).unwrap_or_default();
    let mut ctx = FontCtx::new(FontSystem::global());
    ctx.set_cjk_lang(lang);
    let file = std::fs::File::create(&out).unwrap();
    let mut pdf = PdfWriter::new(file, PdfOptions::default());
    let mut p = Page::new(A4_W, A4_H);
    let mut y = 36.0;
    for (name, text, dir) in SAMPLES {
        let label = Paragraph::simple(*name, FontSpec { color: Color::rgb8(100, 100, 100), ..FontSpec::sized(8.0) }, HAlign::Left);
        p.cmds.push(Cmd::TextBox(Box::new(TextBox::new(36.0, y, 110.0, 40.0, vec![label]))));
        let para = Paragraph { dir: *dir, ..Paragraph::simple(*text, FontSpec::sized(11.0), HAlign::Left) };
        let mut tb = TextBox::new(150.0, y, 400.0, 44.0, vec![para]);
        tb.pad = [3.0; 4];
        p.cmds.push(Cmd::Rect { x: 150.0, y, w: 400.0, h: 44.0, fill: None, stroke: Some(Stroke::solid(Color::rgb8(220, 220, 220), 0.5)), radius: 0.0 });
        p.cmds.push(Cmd::TextBox(Box::new(tb)));
        y += 46.0;
    }
    pdf.add_page(&p, &mut ctx);
    pdf.finish().unwrap();
    println!("wrote {}", out);
}
