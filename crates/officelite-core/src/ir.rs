//! Format-agnostic page description shared by all parsers and the PDF writer.
//!
//! All coordinates use a top-left origin in PDF points (1 pt = 1/72 inch).
//! Parsers emit one [`Page`] at a time so large documents never need to be held
//! in memory as a whole.

use std::sync::Arc;

use crate::image::ImageSource;
use crate::text::ParaLayout;

/// RGBA colour, every channel in `0.0..=1.0`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const BLACK: Color = Color::rgb(0.0, 0.0, 0.0);
    pub const WHITE: Color = Color::rgb(1.0, 1.0, 1.0);

    pub const fn rgb(r: f32, g: f32, b: f32) -> Color {
        Color { r, g, b, a: 1.0 }
    }

    pub const fn rgb8(r: u8, g: u8, b: u8) -> Color {
        Color { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: 1.0 }
    }

    /// Parse `RRGGBB`, `#RRGGBB`, `RGB` or `AARRGGBB` (alpha ignored). Returns `None` if malformed.
    pub fn from_hex(s: &str) -> Option<Color> {
        let s = s.trim().trim_start_matches('#');
        let b = s.as_bytes();
        let h = |c: u8| -> Option<u8> {
            match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            }
        };
        match b.len() {
            3 => {
                let (r, g, bl) = (h(b[0])?, h(b[1])?, h(b[2])?);
                Some(Color::rgb8(r * 17, g * 17, bl * 17))
            }
            6 | 8 => {
                let o = b.len() - 6;
                let p = |i: usize| -> Option<u8> { Some(h(b[o + i])? * 16 + h(b[o + i + 1])?) };
                Some(Color::rgb8(p(0)?, p(2)?, p(4)?))
            }
            _ => None,
        }
    }

    pub fn with_alpha(self, a: f32) -> Color {
        Color { a: a.clamp(0.0, 1.0), ..self }
    }

    /// Relative luminance (Rec. 709), used to pick readable default text colours.
    pub fn luminance(self) -> f32 {
        0.2126 * self.r + 0.7152 * self.g + 0.0722 * self.b
    }
}

/// Coarse font classification used when a requested family is not installed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum FontRole {
    #[default]
    Sans,
    Serif,
    Mono,
}

/// Interned font family name (see [`crate::fonts::FontCtx::family`]). `FamilyId(0)` means "not specified".
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct FamilyId(pub u16);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VertAlign {
    #[default]
    Baseline,
    Superscript,
    Subscript,
}

/// Character formatting. `Copy`, so it can be passed around freely.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct FontSpec {
    /// Family used for Latin / non East Asian characters.
    pub latin: FamilyId,
    /// Family used for East Asian characters (falls back to `latin`, then to system CJK fonts).
    pub ea: FamilyId,
    /// Family used for complex scripts (Arabic, Hebrew, Thai, Indic, ...): Word `w:cs`, DrawingML `a:cs`.
    pub cs: FamilyId,
    pub role: FontRole,
    pub size: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub color: Color,
    pub vert_align: VertAlign,
}

impl Default for FontSpec {
    fn default() -> Self {
        FontSpec {
            latin: FamilyId(0),
            ea: FamilyId(0),
            cs: FamilyId(0),
            role: FontRole::Sans,
            size: 10.5,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color: Color::BLACK,
            vert_align: VertAlign::Baseline,
        }
    }
}

impl FontSpec {
    pub fn sized(size: f32) -> FontSpec {
        FontSpec { size, ..Default::default() }
    }
    pub fn with_color(mut self, c: Color) -> FontSpec {
        self.color = c;
        self
    }
    pub fn with_bold(mut self, b: bool) -> FontSpec {
        self.bold = b;
        self
    }
}

#[derive(Clone, Debug)]
pub struct TextSpan {
    pub text: String,
    pub font: FontSpec,
    pub highlight: Option<Color>,
    pub link: Option<Arc<str>>,
}

impl TextSpan {
    pub fn new(text: impl Into<String>, font: FontSpec) -> TextSpan {
        TextSpan { text: text.into(), font, highlight: None, link: None }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum HAlign {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VAlign {
    #[default]
    Top,
    Middle,
    Bottom,
}

/// How the height of each line is derived.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum LineSpacing {
    /// Multiple of the font's natural line height (1.0 = "single").
    Auto(f32),
    /// Fixed height in points.
    Exact(f32),
    /// Natural height, but never less than this many points.
    AtLeast(f32),
}

impl Default for LineSpacing {
    fn default() -> Self {
        LineSpacing::Auto(1.0)
    }
}

/// Base direction of a paragraph.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TextDir {
    /// Taken from the first strong character; alignment and indents are physical.
    #[default]
    Auto,
    Ltr,
    /// Right-to-left paragraph: `HAlign::Left`/`Right` and `indent_left`/`indent_right` are interpreted as start/end (start = right side).
    Rtl,
}

/// List marker drawn in front of the first line of a paragraph.
#[derive(Clone, Debug)]
pub struct Bullet {
    pub text: String,
    /// `None` = use the font of the first span.
    pub font: Option<FontSpec>,
}

/// A paragraph of rich text.
///
/// Indentation follows the Word / PowerPoint model: every line starts at `indent_left`,
/// the first line additionally at `indent_left + first_line_indent` (negative = hanging).
/// A bullet is placed at the first-line position; the text then starts at `indent_left`
/// when hanging, or right after the bullet otherwise.
#[derive(Clone, Debug)]
pub struct Paragraph {
    pub spans: Vec<TextSpan>,
    pub align: HAlign,
    pub spacing: LineSpacing,
    /// Word "document grid" line pitch in points (0 = no grid). Lines snap up to a multiple of it.
    pub grid_pitch: f32,
    pub space_before: f32,
    pub space_after: f32,
    pub indent_left: f32,
    pub indent_right: f32,
    pub first_line_indent: f32,
    pub bullet: Option<Bullet>,
    /// Default tab stop interval in points.
    pub tab_width: f32,
    /// Base direction (right-to-left languages).
    pub dir: TextDir,
}

impl Default for Paragraph {
    fn default() -> Self {
        Paragraph {
            spans: Vec::new(),
            align: HAlign::Left,
            spacing: LineSpacing::Auto(1.0),
            grid_pitch: 0.0,
            space_before: 0.0,
            space_after: 0.0,
            indent_left: 0.0,
            indent_right: 0.0,
            first_line_indent: 0.0,
            bullet: None,
            tab_width: 36.0,
            dir: TextDir::Auto,
        }
    }
}

impl Paragraph {
    /// Single-span convenience constructor.
    pub fn simple(text: impl Into<String>, font: FontSpec, align: HAlign) -> Paragraph {
        Paragraph { spans: vec![TextSpan::new(text, font)], align, ..Default::default() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Dash {
    #[default]
    Solid,
    Dashed,
    Dotted,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stroke {
    pub color: Color,
    pub width: f32,
    pub dash: Dash,
}

impl Stroke {
    pub fn solid(color: Color, width: f32) -> Stroke {
        Stroke { color, width, dash: Dash::Solid }
    }
}

/// Text laid out at render time inside a rectangle.
#[derive(Clone, Debug)]
pub struct TextBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub paragraphs: Vec<Paragraph>,
    pub valign: VAlign,
    /// Padding: left, top, right, bottom.
    pub pad: [f32; 4],
    /// Clip text to the box rectangle.
    pub clip: bool,
    /// Reduce the font size step by step until the text fits vertically.
    pub shrink_to_fit: bool,
    /// Fixed font scale applied before layout (e.g. PowerPoint `normAutofit/@fontScale`).
    pub font_scale: f32,
    /// When false, text is kept on a single line (no wrapping).
    pub wrap: bool,
}

impl TextBox {
    pub fn new(x: f32, y: f32, w: f32, h: f32, paragraphs: Vec<Paragraph>) -> TextBox {
        TextBox {
            x,
            y,
            w,
            h,
            paragraphs,
            valign: VAlign::Top,
            pad: [0.0; 4],
            clip: false,
            shrink_to_fit: false,
            font_scale: 1.0,
            wrap: true,
        }
    }
}

/// One segment of a free-form path (already in page coordinates).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PathSeg {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    /// Cubic Bézier: control 1, control 2, end point.
    CurveTo(f32, f32, f32, f32, f32, f32),
    Close,
}

#[derive(Clone, Debug)]
pub struct ChartDataLabel {
    pub text: String,
    /// `outEnd` | `inEnd` | `ctr`
    pub position: LabelPos,
    pub color: Option<Color>,
    pub bold: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LabelPos {
    #[default]
    OutEnd,
    InEnd,
    Center,
}

#[derive(Clone, Debug, Default)]
pub struct ChartSeries {
    pub name: String,
    pub values: Vec<f64>,
    pub color: Option<Color>,
    pub no_fill: bool,
    /// Sorted by point index.
    pub point_colors: Vec<(usize, Color)>,
    pub data_labels: Vec<(usize, ChartDataLabel)>,
}

impl ChartSeries {
    pub fn point_color(&self, idx: usize) -> Option<Color> {
        self.point_colors.iter().find(|(i, _)| *i == idx).map(|(_, c)| *c)
    }
    pub fn data_label(&self, idx: usize) -> Option<&ChartDataLabel> {
        self.data_labels.iter().find(|(i, _)| *i == idx).map(|(_, l)| l)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChartKind {
    /// Horizontal bars.
    Bar,
    /// Vertical bars.
    Column,
    Line,
    Pie,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ChartGrouping {
    #[default]
    Clustered,
    Stacked,
    PercentStacked,
}

#[derive(Clone, Debug)]
pub struct Chart {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub kind: ChartKind,
    pub title: Option<String>,
    pub categories: Vec<String>,
    pub series: Vec<ChartSeries>,
    pub grouping: ChartGrouping,
    pub cat_reverse: bool,
    pub has_legend: bool,
    pub show_val_axis: bool,
    pub val_max: Option<f64>,
    pub show_frame: bool,
    /// Base font for labels (family / role); sizes are chosen by the chart renderer.
    pub font: FontSpec,
    /// Series colours used when a series has no explicit colour (theme accents). Empty = built-in palette.
    pub palette: Vec<Color>,
}

/// A drawing command. Commands are painted in order.
#[derive(Clone, Debug)]
pub enum Cmd {
    Rect { x: f32, y: f32, w: f32, h: f32, fill: Option<Color>, stroke: Option<Stroke>, radius: f32 },
    Ellipse { cx: f32, cy: f32, rx: f32, ry: f32, fill: Option<Color>, stroke: Option<Stroke> },
    Line { x1: f32, y1: f32, x2: f32, y2: f32, stroke: Stroke },
    Polygon { points: Vec<(f32, f32)>, fill: Option<Color>, stroke: Option<Stroke>, closed: bool },
    Path { segs: Vec<PathSeg>, fill: Option<Color>, stroke: Option<Stroke> },
    /// Rich text wrapped at render time.
    TextBox(Box<TextBox>),
    /// A paragraph that was already wrapped by the parser (avoids laying it out twice).
    /// `x`/`y` is the top-left corner of the paragraph's layout box.
    LaidText { x: f32, y: f32, layout: Box<ParaLayout> },
    /// `crop` = fractions cut off the source image: left, top, right, bottom.
    Image { x: f32, y: f32, w: f32, h: f32, image: Arc<ImageSource>, crop: Option<[f32; 4]> },
    Chart(Box<Chart>),
    /// Push an affine transform `[a b c d e f]` (PDF order); must be balanced by `Pop`.
    PushTransform([f32; 6]),
    /// Push a clip rectangle; must be balanced by `Pop`.
    PushClip { x: f32, y: f32, w: f32, h: f32 },
    Pop,
}

impl Cmd {
    /// Transform rotating by `deg` degrees (clockwise on the page) around `(cx, cy)`,
    /// optionally mirroring horizontally / vertically around the same centre.
    pub fn rotate_flip(deg: f32, flip_h: bool, flip_v: bool, cx: f32, cy: f32) -> Cmd {
        let (s, c) = deg.to_radians().sin_cos();
        let sx = if flip_h { -1.0 } else { 1.0 };
        let sy = if flip_v { -1.0 } else { 1.0 };
        // M = T(c) * R * S * T(-c)
        let a = c * sx;
        let b = s * sx;
        let cc = -s * sy;
        let d = c * sy;
        let e = cx - (a * cx + cc * cy);
        let f = cy - (b * cx + d * cy);
        Cmd::PushTransform([a, b, cc, d, e, f])
    }
}

/// One output page.
#[derive(Clone, Debug)]
pub struct Page {
    pub width: f32,
    pub height: f32,
    pub background: Option<Color>,
    pub cmds: Vec<Cmd>,
}

impl Page {
    pub fn new(width: f32, height: f32) -> Page {
        Page { width, height, background: None, cmds: Vec::new() }
    }
}

pub const A4_W: f32 = 595.28;
pub const A4_H: f32 = 841.89;
