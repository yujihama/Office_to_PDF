//! Text layout: font fallback, complex-script shaping, bidirectional text, line breaking
//! (spaces, East Asian rules with Japanese kinsoku), alignment / justification and text-box fitting.
//!
//! Two paths:
//! * **Simple text** (Latin, Greek, Cyrillic, CJK, ...): each character maps to one glyph via
//!   the font's character map. Glyph ids and advances are looked up once and reused for both
//!   measuring and drawing. This is the hot path for nearly all business documents.
//! * **Complex text** (Arabic, Hebrew, Indic scripts, Thai, combining marks, any right-to-left
//!   text): the paragraph is analysed with the Unicode Bidirectional Algorithm and every run of
//!   such text is shaped with an OpenType shaping engine (contextual forms, ligatures, reordering,
//!   mark positioning). Lines are then reordered for display.

use std::sync::Arc;

use unicode_bidi::{BidiInfo, Level};

use crate::fonts::{FaceSlot, FontCtx, LoadedFace};
use crate::ir::{Color, FontSpec, HAlign, LineSpacing, Paragraph, TextBox, TextDir, VAlign, VertAlign};
use crate::script;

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
    (cp < 0x20 && ch != '\t' && ch != '\n') || cp == 0x7F || cp == 0xAD || cp == 0x200B || (0x200E..=0x200F).contains(&cp) || (0x202A..=0x202E).contains(&cp) || (0x2060..=0x2064).contains(&cp) || (0xFE00..=0xFE0F).contains(&cp) || cp == 0xFEFF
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

/// Positions computed by the shaping engine for a run of complex-script text.
#[derive(Clone, Debug, Default)]
pub struct Shaped {
    /// Per glyph: advance, x offset, y offset in points (y offset positive = upwards).
    pub pos: Vec<[f32; 3]>,
    /// Per glyph: byte range of [`GlyphRun::text`] the glyph stands for (empty range = none).
    pub map: Vec<(u32, u32)>,
    /// Right-to-left run: glyphs are in visual order, `text` in logical (reading) order.
    pub rtl: bool,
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
    /// Simple runs: the characters the glyphs came from (one per glyph).
    /// Shaped runs: the run's text in reading order (see [`Shaped::map`]).
    pub text: String,
    /// Extra advance added after every glyph (justification of CJK text).
    pub char_spacing: f32,
    /// Baseline shift upwards in points (superscript > 0, subscript < 0).
    pub rise: f32,
    pub underline: bool,
    pub strike: bool,
    pub highlight: Option<Color>,
    pub link: Option<Arc<str>>,
    /// Set for complex-script runs: explicit glyph positions from the shaping engine.
    pub shaped: Option<Box<Shaped>>,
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
    /// A line may break before or after it (Han, Kana, full-width forms).
    Cjk,
    Newline,
    Tab,
}

/// One unit of line breaking: a character (simple text) or a shaped cluster (complex text).
#[derive(Clone, Copy)]
pub(crate) struct Item {
    /// First / last character of the unit in reading order (used by the line-breaking rules).
    ch: char,
    last: char,
    /// Glyph of a simple unit (unused when `gn > 0`).
    gid: u16,
    kind: Kind,
    /// The glyph comes from a script fallback font (its line metrics are capped).
    fb: bool,
    /// Bidi embedding level (odd = right-to-left).
    level: u8,
    slot: u32,
    span: u32,
    adv: f32,
    /// Shaped cluster: `gn` glyphs starting at `g0` in the shaped-glyph buffer (visual order),
    /// covering bytes `t0..t1` of the span's text.
    g0: u32,
    gn: u16,
    t0: u32,
    t1: u32,
}

impl Item {
    fn simple(ch: char, gid: u16, kind: Kind, level: u8, slot: u32, span: u32, adv: f32) -> Item {
        Item { ch, last: ch, gid, kind, fb: false, level, slot, span, adv, g0: 0, gn: 0, t0: 0, t1: 0 }
    }
}

#[derive(Clone, Copy)]
struct SGlyph {
    gid: u16,
    adv: f32,
    dx: f32,
    dy: f32,
}

const ZWNJ: char = '\u{200C}';
const ZWJ: char = '\u{200D}';

fn is_break_space(ch: char) -> bool {
    matches!(ch, ' ' | '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200A}' | '\u{205F}')
}

fn is_hangul(ch: char) -> bool {
    matches!(ch as u32, 0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF)
}

#[inline]
fn kind_of(ch: char) -> Kind {
    if (ch as u32) < 0x80 {
        return if ch == ' ' { Kind::Space } else { Kind::Word };
    }
    if is_break_space(ch) {
        Kind::Space
    } else if is_cjk(ch) && !is_hangul(ch) {
        Kind::Cjk
    } else {
        Kind::Word
    }
}

/// Script grouping used to split complex text into runs for the shaping engine.
/// 0 = neutral (spaces, digits, punctuation, marks): joins the surrounding run.
fn script_group(ch: char) -> u16 {
    use script::Bucket::*;
    if script::is_mark(ch) {
        return 0;
    }
    match script::bucket(ch) {
        None => 0,
        Some(Latin) => {
            if ch.is_alphabetic() {
                1
            } else {
                0
            }
        }
        Some(LatinExt | Vietnamese) => 1,
        Some(Punctuation | Currency | Letterlike | Arrows | Math | Geometric | BoxDrawing | MiscSymbols | Dingbats | Enclosed | Emoji) => 0,
        Some(Han | Kana | CjkSymbols | Fullwidth | Bopomofo) => 2,
        Some(b) => 10 + b as u16,
    }
}

/// Wrap a paragraph to `width` points. `scale` multiplies all font sizes (shrink-to-fit);
/// `wrap = false` keeps everything on one line per explicit line break.
pub fn layout_paragraph(ctx: &mut FontCtx, para: &Paragraph, width: f32, scale: f32, wrap: bool) -> ParaLayout {
    // The item buffer is recycled between paragraphs (one allocation per document, not per cell).
    let mut items: Vec<Item> = std::mem::take(&mut ctx.scratch_items);
    items.clear();
    let mut sizes: Vec<f32> = std::mem::take(&mut ctx.scratch_lines.sizes);
    sizes.clear();
    let mut caps: Vec<f32> = std::mem::take(&mut ctx.scratch_lines.caps);
    caps.clear();
    let mut first_chain: Option<u32> = None;
    let mut sglyphs: Vec<SGlyph> = Vec::new();

    // ---- 1. analysis: bidi levels only when right-to-left text is involved
    // One cheap pass: ASCII-only spans (the vast majority) are skipped with a SIMD check.
    let (mut has_rtl, mut has_complex) = (false, false);
    for sp in &para.spans {
        if sp.text.is_ascii() {
            continue;
        }
        for ch in sp.text.chars() {
            if (ch as u32) < 0x0300 {
                continue;
            }
            has_rtl |= script::is_rtl(ch);
            has_complex |= script::needs_shaping(ch);
        }
    }
    let need_bidi = has_rtl || para.dir == TextDir::Rtl;
    let complex = need_bidi || has_complex;
    let mut levels: Vec<u8> = Vec::new();
    let mut span_starts: Vec<usize> = Vec::new();
    if need_bidi {
        let mut full = String::with_capacity(para.spans.iter().map(|s| s.text.len()).sum());
        for sp in &para.spans {
            span_starts.push(full.len());
            full.push_str(&sp.text);
        }
        let base = match para.dir {
            TextDir::Rtl => Some(Level::rtl()),
            TextDir::Ltr => Some(Level::ltr()),
            TextDir::Auto => None,
        };
        let info = BidiInfo::new(&full, base);
        levels = info.levels.iter().map(|l| l.number()).collect();
    }

    // ---- 2. characters -> glyphs / shaped clusters
    for (si, sp) in para.spans.iter().enumerate() {
        let chain = ctx.resolve_idx(&sp.font);
        let size = effective_size(&sp.font) * scale;
        first_chain.get_or_insert(chain);
        sizes.push(size);
        caps.push(ctx.fallback_line_cap(chain));
        if !complex {
            // Hot path: try the chain's first face directly; anything else goes through `push_simple`.
            let (s0, f0) = match ctx.chain_first_slot(chain) {
                Some(s) => (s, ctx.slot(s).face.clone()),
                None => {
                    for ch in sp.text.chars() {
                        push_simple(ctx, &mut items, chain, si as u32, size, ch, 0);
                    }
                    continue;
                }
            };
            let k0 = size / f0.upem;
            for ch in sp.text.chars() {
                if (ch as u32) >= 0x20 && ch != '\u{7F}' && ch != '\u{AD}' && !(('\u{2000}'..='\u{206F}').contains(&ch) || ('\u{FE00}'..='\u{FEFF}').contains(&ch) || ch == '\u{00A0}' || ch == '\u{202F}') {
                    let (g, a) = f0.glyph(ch);
                    if g != 0 {
                        items.push(Item::simple(ch, g, kind_of(ch), 0, s0, si as u32, a as f32 * k0));
                        continue;
                    }
                }
                push_simple(ctx, &mut items, chain, si as u32, size, ch, 0);
            }
        } else {
            let base = if need_bidi { span_starts[si] } else { 0 };
            let level_at = |b: usize| if need_bidi { levels.get(base + b).copied().unwrap_or(0) } else { 0 };
            shape_span(ctx, &mut items, &mut sglyphs, chain, si as u32, size, &sp.text, &level_at);
        }
    }

    // Fallback metrics for empty lines / paragraphs.
    let default_spec = para.spans.first().map(|s| s.font).unwrap_or_default();
    let default_chain = match first_chain {
        Some(c) => c,
        None => ctx.resolve_idx(&default_spec),
    };
    let default_size = effective_size(&default_spec) * scale;

    // ---- 3. bullet
    let explicit_rtl = para.dir == TextDir::Rtl;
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
            let chain = ctx.resolve_idx(&bf);
            let mut run: Option<GlyphRun> = None;
            for ch in b.text.chars().filter(|c| !is_ignorable(*c) && !script::is_mark(*c)) {
                let (slot, gid, adv) = ctx.glyph(chain, map_char(ch));
                let fs = ctx.slot(slot);
                let w = adv as f32 / fs.face.upem * bsize;
                let r = run.get_or_insert_with(|| new_run(fs, bsize, &bf, first_x, None, None));
                // Keep the bullet in one run: glyphs missing from the run's face are dropped.
                if Arc::ptr_eq(&fs.face, &r.face) {
                    r.glyphs.push(gid);
                    r.text.push(ch);
                    r.width += w;
                }
            }
            if let Some(run) = run {
                let bw = run.width;
                first_text_x = if para.first_line_indent < 0.0 { (first_x + bw + 0.15 * bsize).max(left) } else { first_x + bw + 0.5 * bsize };
                bullet_run = Some(run);
            }
        }
    }

    let right_limit = (width - para.indent_right).max(first_text_x.max(left) + 8.0);
    let tab_w = if para.tab_width > 1.0 { para.tab_width } else { 36.0 };

    let scratch = std::mem::take(&mut ctx.scratch_lines);
    let mut builder = LineBuilder {
        scratch,
        ctx,
        para,
        sglyphs: &sglyphs,
        sizes: &sizes,
        caps: &caps,
        width,
        left,
        first_x,
        first_text_x,
        right_limit,
        scale,
        wrap,
        explicit_rtl,
        bullet: bullet_run,
        default_chain,
        default_size,
    };

    // ---- 4. greedy line breaking (in reading order)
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
            return !no_start(cur.ch) && !no_end(prev.last);
        }
        if prev.last == '-' && i >= 2 && i - 2 >= line_start && items[i - 2].kind == Kind::Word && cur.ch.is_alphanumeric() {
            return true;
        }
        false
    };

    while i < n {
        let it = items[i];
        if it.kind == Kind::Newline {
            lines.push(builder.line(&items, line_start..i, true, first_line));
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
            lines.push(builder.line(&items, line_start..brk, false, first_line));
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
        lines.push(builder.line(&items, line_start..n, true, first_line));
    }
    let scratch = std::mem::take(&mut builder.scratch);
    drop(builder);
    ctx.scratch_lines = scratch;
    ctx.scratch_lines.sizes = sizes;
    ctx.scratch_lines.caps = caps;
    let height = lines.iter().map(|l| l.height).sum();
    ctx.scratch_items = items;
    ParaLayout { lines, height }
}

/// Map one character of simple text to an item.
#[inline]
fn push_simple(ctx: &mut FontCtx, items: &mut Vec<Item>, chain: u32, span: u32, size: f32, ch: char, level: u8) {
    if ch == '\n' || ch == '\u{2028}' || ch == '\u{000B}' {
        items.push(Item::simple('\n', 0, Kind::Newline, level, 0, span, 0.0));
        return;
    }
    if ch == '\t' {
        items.push(Item::simple(ch, 0, Kind::Tab, level, 0, span, 0.0));
        return;
    }
    if is_ignorable(ch) || ch == ZWJ || ch == ZWNJ {
        return;
    }
    let mapped = map_char(ch);
    let (slot, gid, adv, fb) = ctx.glyph_ex(chain, mapped);
    let upem = ctx.slot(slot).face.upem;
    let mut it = Item::simple(mapped, gid, kind_of(ch), level, slot, span, adv as f32 / upem * size);
    it.fb = fb;
    items.push(it);
}

/// Turn the text of one span into items, shaping complex-script runs.
#[allow(clippy::too_many_arguments)]
fn shape_span(ctx: &mut FontCtx, items: &mut Vec<Item>, sglyphs: &mut Vec<SGlyph>, chain: u32, span: u32, size: f32, text: &str, level_at: &dyn Fn(usize) -> u8) {
    // A run of characters that will be shaped (or mapped) together.
    struct Seg {
        start: usize,
        end: usize,
        slot: u32,
        level: u8,
        group: u16,
        complex: bool,
        fb: bool,
    }
    let mut seg: Option<Seg> = None;

    let flush = |ctx: &mut FontCtx, items: &mut Vec<Item>, sglyphs: &mut Vec<SGlyph>, seg: Seg| {
        let seg_text = &text[seg.start..seg.end];
        if seg.complex {
            let first = items.len();
            if shape_segment(ctx, items, sglyphs, span, size, seg_text, seg.start, seg.slot, seg.level) {
                for it in &mut items[first..] {
                    it.fb = seg.fb;
                }
                return;
            }
        }
        for (b, ch) in seg_text.char_indices() {
            if is_ignorable(ch) || ch == ZWJ || ch == ZWNJ {
                continue;
            }
            let mapped = map_char(ch);
            let (gid, adv) = ctx.slot(seg.slot).face.glyph(mapped);
            let (slot, gid, adv, fb) = if gid != 0 || script::is_mark(ch) { (seg.slot, gid, adv, seg.fb) } else { ctx.glyph_ex(chain, mapped) };
            let upem = ctx.slot(slot).face.upem;
            let _ = b;
            let mut it = Item::simple(mapped, gid, kind_of(ch), seg.level, slot, span, adv as f32 / upem * size);
            it.fb = fb;
            items.push(it);
        }
    };

    for (b, ch) in text.char_indices() {
        let level = level_at(b);
        if ch == '\n' || ch == '\u{2028}' || ch == '\u{000B}' || ch == '\t' {
            if let Some(s) = seg.take() {
                flush(ctx, items, sglyphs, s);
            }
            push_simple(ctx, items, chain, span, size, ch, level);
            continue;
        }
        if is_ignorable(ch) {
            // Invisible: keep it inside the current segment so byte ranges stay contiguous.
            if let Some(s) = seg.as_mut() {
                s.end = b + ch.len_utf8();
            }
            continue;
        }
        let group = script_group(ch);
        let needs = script::needs_shaping(ch) || level % 2 == 1;
        // Choose the font: marks and joiners stay with their base; neutrals stay in the current run when possible.
        let (slot, fb) = match &seg {
            Some(s) if group == 0 && (script::is_mark(ch) || ch == ZWJ || ch == ZWNJ || ctx.slot(s.slot).face.glyph(map_char(ch)).0 != 0) => (s.slot, s.fb),
            _ => {
                let (s, _, _, fb) = ctx.glyph_ex(chain, map_char(ch));
                (s, fb)
            }
        };
        let joins = match &seg {
            Some(s) => s.slot == slot && s.level == level && (group == 0 || s.group == 0 || s.group == group),
            None => false,
        };
        if joins {
            let s = seg.as_mut().unwrap();
            s.end = b + ch.len_utf8();
            s.complex |= needs;
            if s.group == 0 {
                s.group = group;
            }
        } else {
            if let Some(s) = seg.take() {
                flush(ctx, items, sglyphs, s);
            }
            seg = Some(Seg { start: b, end: b + ch.len_utf8(), slot, level, group, complex: needs, fb });
        }
    }
    if let Some(s) = seg.take() {
        flush(ctx, items, sglyphs, s);
    }
}

/// Shape one run with the OpenType engine and append its clusters (in reading order).
/// Returns false when the face cannot be used for shaping (the caller maps characters instead).
#[allow(clippy::too_many_arguments)]
fn shape_segment(ctx: &mut FontCtx, items: &mut Vec<Item>, sglyphs: &mut Vec<SGlyph>, span: u32, size: f32, seg_text: &str, seg_start: usize, slot: u32, level: u8) -> bool {
    let face = ctx.slot(slot).face.clone();
    let Some(shaper) = face.shaper() else { return false };
    let rtl = level % 2 == 1;
    let mut buf = rustybuzz::UnicodeBuffer::new();
    buf.push_str(seg_text);
    buf.set_direction(if rtl { rustybuzz::Direction::RightToLeft } else { rustybuzz::Direction::LeftToRight });
    buf.guess_segment_properties();
    let out = rustybuzz::shape(shaper, &[], buf);
    let infos = out.glyph_infos();
    let pos = out.glyph_positions();
    if infos.is_empty() {
        return true;
    }
    let k = size / face.upem;
    // Clusters are runs of glyphs sharing a cluster value (= byte offset of the cluster's text).
    let mut groups: Vec<(u32, usize, usize)> = Vec::new();
    for (gi, info) in infos.iter().enumerate() {
        match groups.last_mut() {
            Some(g) if g.0 == info.cluster => g.2 = gi + 1,
            _ => groups.push((info.cluster, gi, gi + 1)),
        }
    }
    let mut starts: Vec<u32> = groups.iter().map(|g| g.0).collect();
    starts.sort_unstable();
    starts.dedup();
    let end_of = |c: u32| -> u32 {
        match starts.binary_search(&c) {
            Ok(i) if i + 1 < starts.len() => starts[i + 1],
            _ => seg_text.len() as u32,
        }
    };
    if rtl {
        groups.reverse(); // visual -> reading order
    }
    for (cluster, g_a, g_b) in groups {
        let t0 = cluster;
        let t1 = end_of(cluster).max(t0);
        let ctext = &seg_text[t0 as usize..t1 as usize];
        let first = ctext.chars().next().unwrap_or(' ');
        let last = ctext.chars().last().unwrap_or(first);
        let g0 = sglyphs.len() as u32;
        let mut adv = 0.0f32;
        for gi in g_a..g_b {
            let p = &pos[gi];
            let a = p.x_advance as f32 * k;
            adv += a;
            sglyphs.push(SGlyph { gid: infos[gi].glyph_id as u16, adv: a, dx: p.x_offset as f32 * k, dy: p.y_offset as f32 * k });
        }
        let mut item = Item::simple(first, 0, kind_of(first), level, slot, span, adv);
        item.last = last;
        item.g0 = g0;
        item.gn = (g_b - g_a) as u16;
        item.t0 = seg_start as u32 + t0;
        item.t1 = seg_start as u32 + t1;
        items.push(item);
    }
    true
}

/// Builds positioned lines from items (reading order -> visual order).
struct LineBuilder<'a> {
    scratch: LineScratch,
    ctx: &'a FontCtx,
    para: &'a Paragraph,
    sglyphs: &'a [SGlyph],
    sizes: &'a [f32],
    /// Per span: largest line height (em) a fallback font may contribute.
    caps: &'a [f32],
    width: f32,
    left: f32,
    first_x: f32,
    first_text_x: f32,
    right_limit: f32,
    scale: f32,
    wrap: bool,
    explicit_rtl: bool,
    bullet: Option<GlyphRun>,
    default_chain: u32,
    default_size: f32,
}

/// Buffers reused for every line (kept in the `FontCtx` between paragraphs).
#[derive(Default)]
pub(crate) struct LineScratch {
    groups: Vec<Group>,
    order: Vec<usize>,
    sizes: Vec<f32>,
    caps: Vec<f32>,
}

/// A group of items drawn as one glyph run.
struct Group {
    a: usize,
    b: usize,
    level: u8,
    width: f32,
    x: f32,
    tab: bool,
}

impl<'a> LineBuilder<'a> {
    fn line(&mut self, items: &[Item], range: std::ops::Range<usize>, hard_end: bool, first_line: bool) -> LaidLine {
        let para = self.para;
        let start_x = if first_line { self.first_text_x } else { self.left };
        let limit = self.right_limit - start_x;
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
            let size = self.sizes[it.span as usize];
            let f = &self.ctx.slot(it.slot).face;
            let (mut a, mut d, mut lh) = (f.ascent, f.descent, f.line_height);
            if it.fb {
                let cap = self.caps[it.span as usize];
                if lh > cap {
                    let k = cap / lh;
                    a *= k;
                    d *= k;
                    lh = cap;
                }
            }
            asc = asc.max(a * size);
            desc = desc.max(d * size);
            natural = natural.max(lh * size);
        }
        if natural == 0.0 {
            // Empty line: use the font of the span at this position (or the paragraph default).
            let (slot, size) = match items.get(range.start).or_else(|| items.last()) {
                Some(it) if it.kind != Kind::Newline && it.kind != Kind::Tab => (Some(it.slot), self.sizes[it.span as usize]),
                Some(it) => (None, self.sizes.get(it.span as usize).copied().unwrap_or(self.default_size)),
                None => (None, self.default_size),
            };
            let face = match slot {
                Some(s) => Some(self.ctx.slot(s).face.clone()),
                None => self.ctx.chain_first(self.default_chain),
            };
            match face {
                Some(f) => {
                    asc = f.ascent * size;
                    desc = f.descent * size;
                    natural = f.line_height * size;
                }
                None => {
                    asc = 0.88 * size;
                    desc = 0.12 * size;
                    natural = 1.2 * size;
                }
            }
        }
        let scale = self.scale;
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

        // Justification.
        let slack = limit - text_w;
        let has_shaped = slice.iter().any(|it| it.gn > 0);
        let (mut space_extra, mut char_extra) = (0.0f32, 0.0f32);
        if para.align == HAlign::Justify && self.wrap && !hard_end && slack > 0.0 && slack < limit * 0.4 && slice.len() > 1 {
            let n_spaces = slice.iter().filter(|it| it.kind == Kind::Space).count();
            if n_spaces > 0 {
                space_extra = slack / n_spaces as f32;
            } else if !has_shaped {
                char_extra = slack / (slice.len() - 1) as f32;
            }
        }

        // Group items into runs (reading order).
        let mut groups = std::mem::take(&mut self.scratch.groups);
        groups.clear();
        let mut k = 0usize;
        while k < slice.len() {
            let it = slice[k];
            if it.kind == Kind::Tab {
                groups.push(Group { a: k, b: k + 1, level: it.level, width: it.adv, x: 0.0, tab: true });
                k += 1;
                continue;
            }
            let mut j = k;
            let mut w = 0.0f32;
            while j < slice.len() {
                let jt = slice[j];
                if jt.kind == Kind::Tab || jt.span != it.span || jt.slot != it.slot || jt.level != it.level || (jt.gn > 0) != (it.gn > 0) {
                    break;
                }
                w += jt.adv;
                if char_extra != 0.0 && range.start + j + 1 < end {
                    w += char_extra;
                }
                j += 1;
                if jt.kind == Kind::Space && space_extra != 0.0 {
                    w += space_extra;
                    break; // start a new run after a stretched space
                }
            }
            groups.push(Group { a: k, b: j, level: it.level, width: w, x: 0.0, tab: false });
            k = j;
        }

        // Visual order (Unicode Bidirectional Algorithm, rule L2, applied to whole runs).
        let mut order = std::mem::take(&mut self.scratch.order);
        order.clear();
        order.extend(0..groups.len());
        let max_level = groups.iter().map(|g| g.level).max().unwrap_or(0);
        if max_level > 0 {
            let min_odd = groups.iter().map(|g| g.level).filter(|l| l % 2 == 1).min().unwrap_or(max_level).max(1);
            let mut lvl = max_level;
            while lvl >= min_odd {
                let mut s = 0;
                while s < order.len() {
                    if groups[order[s]].level >= lvl {
                        let mut e = s;
                        while e < order.len() && groups[order[e]].level >= lvl {
                            e += 1;
                        }
                        order[s..e].reverse();
                        s = e;
                    } else {
                        s += 1;
                    }
                }
                lvl -= 1;
            }
        }

        // Horizontal placement. For an explicitly right-to-left paragraph the line is laid out in
        // "start" coordinates (runs in reverse visual order) and then mirrored.
        let total: f32 = groups.iter().map(|g| g.width).sum();
        let slack = limit - total;
        let offset = match para.align {
            HAlign::Center => {
                if self.wrap {
                    (slack * 0.5).max(0.0)
                } else {
                    slack * 0.5
                }
            }
            HAlign::Right => {
                if self.wrap {
                    slack.max(0.0)
                } else {
                    slack
                }
            }
            _ => 0.0,
        };
        let mut pen = start_x + offset;
        for n in 0..order.len() {
            let gi = if self.explicit_rtl { order[order.len() - 1 - n] } else { order[n] };
            groups[gi].x = pen;
            pen += groups[gi].width;
        }
        if self.explicit_rtl {
            for g in groups.iter_mut() {
                g.x = self.width - g.x - g.width;
            }
        }

        let mut runs: Vec<GlyphRun> = Vec::with_capacity(groups.len() + 1);
        if first_line {
            if let Some(mut b) = self.bullet.take() {
                if self.explicit_rtl {
                    b.x = self.width - self.first_x - b.width;
                }
                runs.push(b);
            }
        }
        for &gi in &order {
            let g = &groups[gi];
            if g.tab {
                continue;
            }
            let it0 = slice[g.a];
            let src = &para.spans[it0.span as usize];
            let size = self.sizes[it0.span as usize];
            let mut run = new_run(self.ctx.slot(it0.slot), size, &src.font, g.x, src.highlight, src.link.clone());
            run.width = g.width;
            if it0.gn == 0 {
                run.char_spacing = char_extra;
                for it in &slice[g.a..g.b] {
                    run.glyphs.push(it.gid);
                    run.text.push(it.ch);
                }
            } else {
                let rtl = g.level % 2 == 1;
                let span_text = &src.text;
                // Reading-order text and the offset of every item's text inside it.
                let mut offs: Vec<u32> = Vec::with_capacity(g.b - g.a);
                for it in &slice[g.a..g.b] {
                    offs.push(run.text.len() as u32);
                    run.text.push_str(span_text.get(it.t0 as usize..it.t1 as usize).unwrap_or(""));
                }
                let mut sh = Shaped { pos: Vec::new(), map: Vec::new(), rtl };
                let idxs: Vec<usize> = if rtl { (g.a..g.b).rev().collect() } else { (g.a..g.b).collect() };
                for ii in idxs {
                    let it = slice[ii];
                    let off = offs[ii - g.a];
                    let len = it.t1.saturating_sub(it.t0);
                    let ctext = span_text.get(it.t0 as usize..it.t1 as usize).unwrap_or("");
                    let n_chars = ctext.chars().count();
                    let glyphs = &self.sglyphs[it.g0 as usize..it.g0 as usize + it.gn as usize];
                    let mut char_bounds = ctext.char_indices().map(|(b, c)| (b as u32, (b + c.len_utf8()) as u32));
                    for (n, sg) in glyphs.iter().enumerate() {
                        run.glyphs.push(sg.gid);
                        let mut adv = sg.adv;
                        if n + 1 == glyphs.len() && it.kind == Kind::Space && space_extra != 0.0 {
                            adv += space_extra;
                        }
                        sh.pos.push([adv, sg.dx, sg.dy]);
                        let m = if glyphs.len() == 1 {
                            (off, off + len)
                        } else if glyphs.len() == n_chars {
                            match char_bounds.next() {
                                Some((a, b)) => (off + a, off + b),
                                None => (0, 0),
                            }
                        } else if n == 0 {
                            (off, off + len)
                        } else {
                            (0, 0)
                        };
                        sh.map.push(m);
                    }
                }
                run.shaped = Some(Box::new(sh));
            }
            runs.push(run);
        }
        let width = if space_extra != 0.0 || char_extra != 0.0 { limit } else { text_w };
        self.scratch.groups = groups;
        self.scratch.order = order;
        LaidLine { runs, width, height, baseline }
    }
}

fn new_run(fs: &FaceSlot, size: f32, font: &FontSpec, x: f32, highlight: Option<Color>, link: Option<Arc<str>>) -> GlyphRun {
    let rise = match font.vert_align {
        VertAlign::Baseline => 0.0,
        VertAlign::Superscript => font.size * 0.35 * (size / effective_size(font)),
        VertAlign::Subscript => -font.size * 0.12 * (size / effective_size(font)),
    };
    GlyphRun {
        face: fs.face.clone(),
        synth_bold: fs.synth_bold,
        synth_italic: fs.synth_italic,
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
        shaped: None,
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
