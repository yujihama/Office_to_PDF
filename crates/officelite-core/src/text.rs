//! Text layout: font fallback, line breaking (Latin words + Japanese kinsoku rules),
//! alignment / justification and text-box fitting.
//!
//! Each paragraph is processed in a single pass over its characters: glyph ids and
//! advances are looked up once and reused for both measuring and drawing.

use std::sync::Arc;

use crate::fonts::{FontCtx, LoadedFace, ResolvedFont};
use crate::ir::{Color, FontSpec, HAlign, LineSpacing, Paragraph, TextBox, VAlign, VertAlign};

/// Characters that must not start a line (closing punctuation, small kana, ...).
const KINSOKU_NO_START: &str = "、。，．・：；？！゛゜´｀¨＾￣＿ヽヾゝゞ〃仝々〆〇ー—‐／＼〜‖｜…‥’”）〕］｝〉》」』】°′″℃％‰!%),.:;?]}¢·'\"†‡›∶〗〞﹚﹜＂＇～ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ";
/// Characters that must not end a line (opening brackets, currency prefixes).
const KINSOKU_NO_END: &str = "（〔［｛〈《「『【‘“$([{£¥'\"‹〘〖〝﹙﹛＄￡￥";

/// Bit set over the Basic Multilingual Plane, built once from the two strings above.
struct CharSet([u64; 1024]);

impl CharSet {
    fn new(chars: &str) -> CharSet {
        let mut bits = [0u64; 1024];
        for ch in chars.chars() {
            let cp = ch as usize;
            if cp < 0x10000 {
                bits[cp >> 6] |= 1 << (cp & 63);
            }
        }
        CharSet(bits)
    }
    #[inline]
    fn contains(&self, ch: char) -> bool {
        let cp = ch as usize;
        cp < 0x10000 && self.0[cp >> 6] & (1 << (cp & 63)) != 0
    }
}

static NO_START: std::sync::OnceLock<CharSet> = std::sync::OnceLock::new();
static NO_END: std::sync::OnceLock<CharSet> = std::sync::OnceLock::new();

#[inline]
fn no_start(ch: char) -> bool {
    NO_START.get_or_init(|| CharSet::new(KINSOKU_NO_START)).contains(ch)
}
#[inline]
fn no_end(ch: char) -> bool {
    NO_END.get_or_init(|| CharSet::new(KINSOKU_NO_END)).contains(ch)
}

/// East Asian wide characters: a line may break before/after any of them.
pub fn is_cjk(ch: char) -> bool {
    let cp = ch as u32;
    (0x2E80..=0x9FFF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE30..=0xFE4F).contains(&cp)
        || (0xFF00..=0xFFEF).contains(&cp)
        || (0x20000..=0x3FFFF).contains(&cp)
}

/// Characters that produce no glyph (zero-width joiners, variation selectors, soft hyphen, controls).
pub fn is_ignorable(ch: char) -> bool {
    let cp = ch as u32;
    (cp < 0x20 && ch != '\t' && ch != '\n') || cp == 0x7F || cp == 0xAD || (0x200B..=0x200F).contains(&cp) || (0x202A..=0x202E).contains(&cp) || (0x2060..=0x2064).contains(&cp) || (0xFE00..=0xFE0F).contains(&cp) || cp == 0xFEFF
}

/// Map characters to the one whose glyph should be drawn (non-breaking space/hyphen variants).
pub fn map_char(ch: char) -> char {
    match ch {
        '\u{00A0}' | '\u{202F}' | '\u{2007}' => ' ',
        '\u{2011}' => '-',
        _ => ch,
    }
}

/// Font size actually used for drawing (super/subscripts are smaller).
pub fn effective_size(spec: &FontSpec) -> f32 {
    match spec.vert_align {
        VertAlign::Baseline => spec.size,
        _ => spec.size * 0.62,
    }
}

/// A sequence of glyphs from one face with uniform formatting, positioned on a line.
#[derive(Clone)]
pub struct GlyphRun {
    pub face: Arc<LoadedFace>,
    pub synth_bold: bool,
    pub synth_italic: bool,
    pub size: f32,
    pub color: Color,
    /// Left edge relative to the layout box.
    pub x: f32,
    pub width: f32,
    pub glyphs: Vec<u16>,
    /// The characters the glyphs came from (one per glyph), for text extraction.
    pub text: String,
    /// Extra advance added after every glyph (justification of CJK text).
    pub char_spacing: f32,
    /// Baseline shift upwards in points (superscript > 0, subscript < 0).
    pub rise: f32,
    pub underline: bool,
    pub strike: bool,
    pub highlight: Option<Color>,
    pub link: Option<Arc<str>>,
}

impl std::fmt::Debug for GlyphRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlyphRun").field("text", &self.text).field("x", &self.x).field("width", &self.width).field("size", &self.size).finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct LaidLine {
    pub runs: Vec<GlyphRun>,
    /// Width of the visible text (without trailing spaces).
    pub width: f32,
    pub height: f32,
    /// Baseline offset from the top of the line.
    pub baseline: f32,
}

/// A wrapped paragraph: lines stacked top to bottom. Paragraph spacing is *not* included.
#[derive(Clone, Debug, Default)]
pub struct ParaLayout {
    pub lines: Vec<LaidLine>,
    /// Sum of all line heights.
    pub height: f32,
}

impl ParaLayout {
    /// Split off the lines `range` into a new layout (used when a paragraph continues on the next page).
    pub fn slice(&self, range: std::ops::Range<usize>) -> ParaLayout {
        let lines: Vec<LaidLine> = self.lines[range].to_vec();
        let height = lines.iter().map(|l| l.height).sum();
        ParaLayout { lines, height }
    }

    /// Widest line.
    pub fn max_width(&self) -> f32 {
        self.lines.iter().map(|l| l.width).fold(0.0, f32::max)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Space,
    Cjk,
    Newline,
    Tab,
}

#[derive(Clone, Copy)]
pub(crate) struct Item {
    ch: char,
    gid: u16,
    slot: u8,
    kind: Kind,
    span: u32,
    adv: f32,
}

struct SpanInfo {
    rf: Arc<ResolvedFont>,
    size: f32,
}

/// Wrap a paragraph to `width` points. `scale` multiplies all font sizes (shrink-to-fit);
/// `wrap = false` keeps everything on one line per explicit line break.
pub fn layout_paragraph(ctx: &mut FontCtx, para: &Paragraph, width: f32, scale: f32, wrap: bool) -> ParaLayout {
    // 1. characters -> glyphs
    let mut spans: Vec<SpanInfo> = Vec::with_capacity(para.spans.len());
    // The item buffer is recycled between paragraphs (one allocation per document, not per cell).
    let mut items: Vec<Item> = std::mem::take(&mut ctx.scratch_items);
    items.clear();
    for (si, sp) in para.spans.iter().enumerate() {
        let rf = ctx.resolve(&sp.font);
        let size = effective_size(&sp.font) * scale;
        for ch in sp.text.chars() {
            if ch == '\n' || ch == '\u{2028}' || ch == '\u{000B}' {
                items.push(Item { ch: '\n', gid: 0, slot: 0, kind: Kind::Newline, span: si as u32, adv: 0.0 });
                continue;
            }
            if ch == '\t' {
                items.push(Item { ch, gid: 0, slot: 0, kind: Kind::Tab, span: si as u32, adv: 0.0 });
                continue;
            }
            if is_ignorable(ch) {
                continue;
            }
            let mapped = map_char(ch);
            let (slot, gid, adv) = rf.lookup(mapped);
            let kind = if ch == ' ' {
                Kind::Space
            } else if is_cjk(ch) {
                Kind::Cjk
            } else {
                Kind::Word
            };
            items.push(Item { ch: mapped, gid, slot, kind, span: si as u32, adv: adv as f32 / rf.faces[slot as usize].upem * size });
        }
        spans.push(SpanInfo { rf, size });
    }

    // Fallback metrics for empty lines / paragraphs.
    let default_spec = para.spans.first().map(|s| s.font).unwrap_or_default();
    let default_rf = if spans.is_empty() { Some(ctx.resolve(&default_spec)) } else { None };
    let default_size = effective_size(&default_spec) * scale;

    // 2. bullet
    let left = para.indent_left;
    let first_x = left + para.first_line_indent;
    let mut bullet_run: Option<GlyphRun> = None;
    let mut first_text_x = first_x;
    if let Some(b) = &para.bullet {
        if !b.text.is_empty() {
            let mut bf = b.font.unwrap_or(default_spec);
            if b.font.is_none() {
                bf.underline = false;
                bf.strike = false;
            }
            let bsize = effective_size(&bf) * scale;
            let rf = ctx.resolve(&bf);
            let mut run = new_run(&rf, 0, bsize, &bf, first_x, None, None);
            for ch in b.text.chars().filter(|c| !is_ignorable(*c)) {
                let (slot, gid, adv) = rf.lookup(map_char(ch));
                let w = adv as f32 / rf.faces[slot as usize].upem * bsize;
                if slot != 0 && run.glyphs.is_empty() {
                    run = new_run(&rf, slot, bsize, &bf, first_x, None, None);
                }
                // Keep the bullet in one run: glyphs missing from the run's face are dropped.
                if Arc::ptr_eq(&rf.faces[slot as usize], &run.face) {
                    run.glyphs.push(gid);
                    run.text.push(ch);
                    run.width += w;
                }
            }
            let bw = run.width;
            first_text_x = if para.first_line_indent < 0.0 { (first_x + bw + 0.15 * bsize).max(left) } else { first_x + bw + 0.5 * bsize };
            bullet_run = Some(run);
        }
    }

    let right_limit = (width - para.indent_right).max(first_text_x.max(left) + 8.0);
    let tab_w = if para.tab_width > 1.0 { para.tab_width } else { 36.0 };

    // 3. greedy line breaking
    let mut lines: Vec<LaidLine> = Vec::new();
    let n = items.len();
    let mut line_start = 0usize;
    let mut i = 0usize;
    let mut x = 0.0f32;
    let mut last_break: Option<usize> = None;
    let mut first_line = true;
    let mut after_hard_break = true;

    let can_break_before = |items: &[Item], i: usize, line_start: usize| -> bool {
        if i <= line_start {
            return false;
        }
        let prev = items[i - 1];
        let cur = items[i];
        if cur.kind == Kind::Space {
            return false;
        }
        if prev.kind == Kind::Space || prev.kind == Kind::Tab {
            return true;
        }
        if cur.kind == Kind::Cjk || prev.kind == Kind::Cjk {
            return !no_start(cur.ch) && !no_end(prev.ch);
        }
        if prev.ch == '-' && i >= 2 && i - 2 >= line_start && items[i - 2].kind == Kind::Word && cur.ch.is_alphanumeric() {
            return true;
        }
        false
    };

    let mut flush = |items: &[Item], range: std::ops::Range<usize>, hard_end: bool, first_line: bool, lines: &mut Vec<LaidLine>| {
        let start_x = if first_line { first_text_x } else { left };
        let limit = right_limit - start_x;
        // Trailing spaces do not count and are not drawn.
        let mut end = range.end;
        while end > range.start && items[end - 1].kind == Kind::Space {
            end -= 1;
        }
        let slice = &items[range.start..end];
        let text_w: f32 = slice.iter().map(|it| it.adv).sum();

        // Line metrics from the fonts actually used.
        let (mut asc, mut desc, mut natural) = (0.0f32, 0.0f32, 0.0f32);
        for it in slice.iter().filter(|it| it.kind != Kind::Tab) {
            let sp = &spans[it.span as usize];
            let f = &sp.rf.faces[it.slot as usize];
            asc = asc.max(f.ascent * sp.size);
            desc = desc.max(f.descent * sp.size);
            natural = natural.max(f.line_height * sp.size);
        }
        if natural == 0.0 {
            // Empty line: use the font of the span at this position (or the paragraph default).
            let (rf, size) = match items.get(range.start).or_else(|| items.last()) {
                Some(it) => (&spans[it.span as usize].rf, spans[it.span as usize].size),
                None => match (&default_rf, spans.first()) {
                    (Some(rf), _) => (rf, default_size),
                    (None, Some(sp)) => (&sp.rf, sp.size),
                    (None, None) => unreachable!(),
                },
            };
            if let Some(f) = rf.faces.first() {
                asc = f.ascent * size;
                desc = f.descent * size;
                natural = f.line_height * size;
            } else {
                asc = 0.88 * size;
                desc = 0.12 * size;
                natural = 1.2 * size;
            }
        }
        let mut height = match para.spacing {
            LineSpacing::Auto(m) => natural * m,
            LineSpacing::Exact(p) => p * scale,
            LineSpacing::AtLeast(p) => natural.max(p * scale),
        };
        if para.grid_pitch > 0.0 && !matches!(para.spacing, LineSpacing::Exact(_)) {
            let pitch = para.grid_pitch * scale;
            height = ((height - 0.01) / pitch).ceil().max(1.0) * pitch;
        }
        let baseline = (height - (asc + desc)) * 0.5 + asc;

        // Horizontal placement.
        let slack = limit - text_w;
        let mut pen = start_x
            + match para.align {
                HAlign::Center => {
                    if wrap {
                        (slack * 0.5).max(0.0)
                    } else {
                        slack * 0.5
                    }
                }
                HAlign::Right => {
                    if wrap {
                        slack.max(0.0)
                    } else {
                        slack
                    }
                }
                _ => 0.0,
            };
        let (mut space_extra, mut char_extra) = (0.0f32, 0.0f32);
        if para.align == HAlign::Justify && wrap && !hard_end && slack > 0.0 && slack < limit * 0.4 && slice.len() > 1 {
            let n_spaces = slice.iter().filter(|it| it.kind == Kind::Space).count();
            if n_spaces > 0 {
                space_extra = slack / n_spaces as f32;
            } else {
                char_extra = slack / (slice.len() - 1) as f32;
            }
        }

        let mut runs: Vec<GlyphRun> = Vec::new();
        if first_line {
            if let Some(b) = bullet_run.take() {
                runs.push(b);
            }
        }
        let mut cur: Option<(u32, u8)> = None;
        for (k, it) in slice.iter().enumerate() {
            if it.kind == Kind::Tab {
                pen += it.adv;
                cur = None;
                continue;
            }
            if cur != Some((it.span, it.slot)) {
                let sp = &spans[it.span as usize];
                let src = &para.spans[it.span as usize];
                let mut run = new_run(&sp.rf, it.slot, sp.size, &src.font, pen, src.highlight, src.link.clone());
                run.char_spacing = char_extra;
                runs.push(run);
                cur = Some((it.span, it.slot));
            }
            let run = runs.last_mut().unwrap();
            run.glyphs.push(it.gid);
            run.text.push(it.ch);
            let mut adv = it.adv;
            if char_extra != 0.0 && k + 1 < slice.len() {
                adv += char_extra;
            }
            if it.kind == Kind::Space && space_extra != 0.0 {
                adv += space_extra;
                cur = None; // start a new run after a stretched space
            }
            run.width += adv;
            pen += adv;
        }
        let width = if space_extra != 0.0 || char_extra != 0.0 { limit } else { text_w };
        lines.push(LaidLine { runs, width, height, baseline });
    };

    while i < n {
        let it = items[i];
        if it.kind == Kind::Newline {
            flush(&items, line_start..i, true, first_line, &mut lines);
            first_line = false;
            after_hard_break = true;
            i += 1;
            line_start = i;
            x = 0.0;
            last_break = None;
            continue;
        }
        // Drop spaces at the start of a soft-wrapped line.
        if wrap && i == line_start && it.kind == Kind::Space && !after_hard_break {
            i += 1;
            line_start = i;
            continue;
        }
        let start_x = if first_line { first_text_x } else { left };
        let limit = right_limit - start_x;
        if can_break_before(&items, i, line_start) {
            last_break = Some(i);
        }
        let adv = if it.kind == Kind::Tab {
            let pos = start_x + x;
            let next = ((pos / tab_w).floor() + 1.0) * tab_w;
            let a = (next - pos).max(1.0);
            items[i].adv = a;
            a
        } else {
            it.adv
        };
        if wrap && it.kind != Kind::Space && x + adv > limit + 0.01 && i > line_start {
            let brk = match last_break {
                Some(b) if b > line_start => b,
                _ => i, // no opportunity: break inside the word
            };
            flush(&items, line_start..brk, false, first_line, &mut lines);
            first_line = false;
            after_hard_break = false;
            line_start = brk;
            i = brk;
            x = 0.0;
            last_break = None;
            continue;
        }
        x += adv;
        i += 1;
    }
    if line_start < n || lines.is_empty() || after_hard_break && n > 0 && items[n - 1].kind == Kind::Newline {
        flush(&items, line_start..n, true, first_line, &mut lines);
    }
    let height = lines.iter().map(|l| l.height).sum();
    drop(flush);
    ctx.scratch_items = items;
    ParaLayout { lines, height }
}

fn new_run(rf: &Arc<ResolvedFont>, slot: u8, size: f32, font: &FontSpec, x: f32, highlight: Option<Color>, link: Option<Arc<str>>) -> GlyphRun {
    let rise = match font.vert_align {
        VertAlign::Baseline => 0.0,
        VertAlign::Superscript => font.size * 0.35 * (size / effective_size(font)),
        VertAlign::Subscript => -font.size * 0.12 * (size / effective_size(font)),
    };
    GlyphRun {
        face: rf.faces[slot as usize].clone(),
        synth_bold: rf.synth_bold[slot as usize],
        synth_italic: rf.synth_italic[slot as usize],
        size,
        color: font.color,
        x,
        width: 0.0,
        glyphs: Vec::new(),
        text: String::new(),
        char_spacing: 0.0,
        rise,
        underline: font.underline,
        strike: font.strike,
        highlight,
        link,
    }
}

/// Result of fitting a [`TextBox`]: paragraphs with their vertical offsets inside the box.
pub struct BoxLayout {
    /// `(y offset of the paragraph's first line relative to the box top, layout)`
    pub paras: Vec<(f32, ParaLayout)>,
    /// Height of all text including paragraph spacing.
    pub text_height: f32,
    pub scale: f32,
}

fn layout_all(ctx: &mut FontCtx, tb: &TextBox, inner_w: f32, scale: f32) -> (Vec<(f32, ParaLayout)>, f32) {
    let mut out = Vec::with_capacity(tb.paragraphs.len());
    let mut y = 0.0f32;
    let last = tb.paragraphs.len().saturating_sub(1);
    for (i, p) in tb.paragraphs.iter().enumerate() {
        if i > 0 {
            y += p.space_before * scale;
        }
        let lay = layout_paragraph(ctx, p, inner_w, scale, tb.wrap);
        let h = lay.height;
        out.push((y, lay));
        y += h;
        if i < last {
            y += p.space_after * scale;
        }
    }
    (out, y)
}

/// Lay out the paragraphs of a text box (wrapping, shrink-to-fit, vertical alignment).
/// Offsets in the result are relative to the box origin `(tb.x, tb.y)`.
pub fn layout_textbox(ctx: &mut FontCtx, tb: &TextBox) -> Option<BoxLayout> {
    if tb.paragraphs.is_empty() {
        return None;
    }
    let inner_w = tb.w - tb.pad[0] - tb.pad[2];
    let inner_h = tb.h - tb.pad[1] - tb.pad[3];
    if inner_w < 1.0 {
        return None;
    }
    let base = if tb.font_scale > 0.0 { tb.font_scale } else { 1.0 };
    let mut scale = base;
    let (mut paras, mut total) = layout_all(ctx, tb, inner_w, scale);
    if tb.shrink_to_fit && total > inner_h + 0.5 && inner_h > 4.0 {
        for cand in [0.9f32, 0.8, 0.7, 0.6, 0.5] {
            scale = base * cand;
            (paras, total) = layout_all(ctx, tb, inner_w, scale);
            if total <= inner_h + 0.5 {
                break;
            }
        }
    }
    let free = inner_h - total;
    let dy = tb.pad[1]
        + match tb.valign {
            VAlign::Top => 0.0,
            VAlign::Middle => {
                if tb.clip {
                    (free * 0.5).max(0.0)
                } else {
                    free * 0.5
                }
            }
            VAlign::Bottom => {
                if tb.clip {
                    free.max(0.0)
                } else {
                    free
                }
            }
        };
    for (y, lay) in paras.iter_mut() {
        *y += dy;
        for line in lay.lines.iter_mut() {
            for run in line.runs.iter_mut() {
                run.x += tb.pad[0];
            }
        }
    }
    Some(BoxLayout { paras, text_height: total, scale })
}

/// Height of a paragraph wrapped to `width`, *including* its space before/after.
pub fn measure_paragraph_height(ctx: &mut FontCtx, para: &Paragraph, width: f32) -> f32 {
    layout_paragraph(ctx, para, width, 1.0, true).height + para.space_before + para.space_after
}
