"""Format-agnostic, streaming Scene-Graph Intermediate Representation (IR).

All coordinates use top-left origin `(0, 0)` in PDF points (1 pt = 1/72 inch).
Pages are yielded one at a time so multi-hundred-page documents stay O(1) in RAM.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from functools import lru_cache
from typing import Any, Literal, Optional


@lru_cache(maxsize=4096)
def _parse_hex_cached(hex_str: str, alpha: float) -> "ColorRGBA":
    s = hex_str.strip()
    if s.startswith("#"):
        s = s[1:]
    a_clamped = 0.0 if alpha <= 0.0 else (1.0 if alpha >= 1.0 else float(alpha))
    n = len(s)
    try:
        if n == 6:
            v = int(s, 16)
            return ColorRGBA(
                ((v >> 16) & 0xFF) / 255.0,
                ((v >> 8) & 0xFF) / 255.0,
                (v & 0xFF) / 255.0,
                a_clamped,
            )
        if n == 8:
            # Support OOXML / SpreadsheetML 8-digit ARGB (`AARRGGBB`);
            # note: Excel often uses `FFRRGGBB` (opaque) or `00RRGGBB` when alpha=1.0
            v = int(s, 16)
            a_byte = (v >> 24) & 0xFF
            a_hex = (a_byte / 255.0) if a_byte > 0 else a_clamped
            final_a = a_hex * a_clamped if alpha != 1.0 else a_hex
            return ColorRGBA(
                ((v >> 16) & 0xFF) / 255.0,
                ((v >> 8) & 0xFF) / 255.0,
                (v & 0xFF) / 255.0,
                final_a,
            )
        if n == 3:
            v = int(s, 16)
            return ColorRGBA(
                (((v >> 8) & 0xF) * 17) / 255.0,
                (((v >> 4) & 0xF) * 17) / 255.0,
                ((v & 0xF) * 17) / 255.0,
                a_clamped,
            )
        if n == 4:
            v = int(s, 16)
            a_hex = (((v >> 12) & 0xF) * 17) / 255.0
            final_a = a_hex * a_clamped if alpha != 1.0 else a_hex
            return ColorRGBA(
                (((v >> 8) & 0xF) * 17) / 255.0,
                (((v >> 4) & 0xF) * 17) / 255.0,
                ((v & 0xF) * 17) / 255.0,
                final_a,
            )
    except ValueError:
        pass
    return ColorRGBA(0.0, 0.0, 0.0, a_clamped)


@dataclass(frozen=True, slots=True)
class ColorRGBA:
    """Normalized RGBA color (0.0 - 1.0 per channel)."""

    r: float
    g: float
    b: float
    a: float = 1.0

    @classmethod
    def from_hex(cls, hex_str: str, alpha: float = 1.0) -> "ColorRGBA":
        if not hex_str or not isinstance(hex_str, str):
            a_c = 0.0 if alpha <= 0.0 else (1.0 if alpha >= 1.0 else float(alpha))
            return cls(0.0, 0.0, 0.0, a_c)
        return _parse_hex_cached(hex_str, float(alpha))

    @classmethod
    def from_rgb_int(cls, r: int, g: int, b: int, alpha: float = 1.0) -> "ColorRGBA":
        rc = 0.0 if r <= 0 else (1.0 if r >= 255 else r / 255.0)
        gc = 0.0 if g <= 0 else (1.0 if g >= 255 else g / 255.0)
        bc = 0.0 if b <= 0 else (1.0 if b >= 255 else b / 255.0)
        ac = 0.0 if alpha <= 0.0 else (1.0 if alpha >= 1.0 else float(alpha))
        return cls(rc, gc, bc, ac)

    def with_alpha(self, alpha: float) -> "ColorRGBA":
        ac = 0.0 if alpha <= 0.0 else (1.0 if alpha >= 1.0 else float(alpha))
        if ac == self.a:
            return self
        return ColorRGBA(self.r, self.g, self.b, ac)


BLACK = ColorRGBA(0.09, 0.11, 0.14, 1.0)
WHITE = ColorRGBA(1.0, 1.0, 1.0, 1.0)
DARK_GRAY = ColorRGBA(0.28, 0.32, 0.38, 1.0)
MID_GRAY = ColorRGBA(0.55, 0.59, 0.65, 1.0)
LIGHT_BORDER = ColorRGBA(0.80, 0.83, 0.87, 1.0)
HEADER_FILL = ColorRGBA(0.93, 0.95, 0.98, 1.0)


FontRole = Literal["sans", "serif", "mono"]
HAlign = Literal["left", "center", "right", "justify"]
VAlign = Literal["top", "middle", "bottom"]
DashStyle = Literal["solid", "dashed", "dotted"]


@dataclass(frozen=True, slots=True)
class FontSpec:
    role: FontRole = "sans"
    size_pt: float = 10.5
    bold: bool = False
    italic: bool = False
    underline: bool = False
    strike: bool = False
    color: ColorRGBA = BLACK
    family_hint: Optional[str] = None
    _metric_key: tuple[FontRole, float, bool, bool, Optional[str]] = field(
        init=False, repr=False, compare=False
    )

    def __post_init__(self) -> None:
        object.__setattr__(
            self,
            "_metric_key",
            (self.role, round(float(self.size_pt), 4), self.bold, self.italic, self.family_hint),
        )

    @property
    def metric_key(self) -> tuple[FontRole, float, bool, bool, Optional[str]]:
        return self._metric_key

    def scaled(self, scale: float) -> "FontSpec":
        if abs(scale - 1.0) < 1e-4:
            return self
        return _scale_font_cached(self, round(float(scale), 4))


@lru_cache(maxsize=4096)
def _scale_font_cached(font: FontSpec, scale: float) -> FontSpec:
    return FontSpec(
        role=font.role,
        size_pt=font.size_pt * scale,
        bold=font.bold,
        italic=font.italic,
        underline=font.underline,
        strike=font.strike,
        color=font.color,
        family_hint=font.family_hint,
    )


@lru_cache(maxsize=4096)
def intern_font_spec(
    role: FontRole = "sans",
    size_pt: float = 10.5,
    bold: bool = False,
    italic: bool = False,
    underline: bool = False,
    strike: bool = False,
    color: ColorRGBA = BLACK,
    family_hint: Optional[str] = None,
) -> FontSpec:
    """Return an interned `FontSpec` singleton so repeated runs share identity."""
    return FontSpec(
        role=role,
        size_pt=round(float(size_pt), 4),
        bold=bold,
        italic=italic,
        underline=underline,
        strike=strike,
        color=color,
        family_hint=family_hint,
    )


DEFAULT_FONT_SPEC = intern_font_spec()


@dataclass(frozen=True, slots=True)
class TextSpan:
    text: str
    font: FontSpec = DEFAULT_FONT_SPEC
    highlight: Optional[ColorRGBA] = None
    link_url: Optional[str] = None


@dataclass(slots=True)
class TextParagraph:
    spans: tuple[TextSpan, ...] | list[TextSpan] = ()
    align: HAlign = "left"
    line_height_mult: float = 1.32
    space_before_pt: float = 0.0
    space_after_pt: float = 3.0
    indent_left_pt: float = 0.0
    indent_right_pt: float = 0.0
    first_line_indent_pt: float = 0.0
    bullet_prefix: Optional[str] = None


@dataclass(slots=True)
class DrawRect:
    x: float
    y: float
    width: float
    height: float
    fill: Optional[ColorRGBA] = None
    stroke: Optional[ColorRGBA] = None
    stroke_width: float = 0.75
    corner_radius: float = 0.0
    dash: DashStyle = "solid"


@dataclass(slots=True)
class DrawEllipse:
    cx: float
    cy: float
    rx: float
    ry: float
    fill: Optional[ColorRGBA] = None
    stroke: Optional[ColorRGBA] = None
    stroke_width: float = 0.75


@dataclass(slots=True)
class DrawLine:
    x1: float
    y1: float
    x2: float
    y2: float
    color: ColorRGBA = BLACK
    width: float = 0.75
    dash: DashStyle = "solid"


@dataclass(slots=True)
class DrawPolygon:
    points: list[tuple[float, float]] | tuple[tuple[float, float], ...]
    fill: Optional[ColorRGBA] = None
    stroke: Optional[ColorRGBA] = None
    stroke_width: float = 0.75
    closed: bool = True


@dataclass(slots=True)
class DrawTextBox:
    x: float
    y: float
    width: float
    height: float
    paragraphs: list[TextParagraph] | tuple[TextParagraph, ...]
    valign: VAlign = "top"
    padding_top: float = 2.0
    padding_right: float = 3.0
    padding_bottom: float = 2.0
    padding_left: float = 3.0
    clip: bool = False
    shrink_to_fit: bool = False
    # Optional cross-layer cache `(measure_fn_id, scale, total_h, blocks)` populated by parsers
    # so PDF backends skip re-wrapping and re-measuring already laid-out paragraphs!
    _cached_layout: Optional[Any] = field(default=None, repr=False, compare=False)


@dataclass(slots=True)
class DrawImage:
    x: float
    y: float
    width: float
    height: float
    image_bytes: bytes
    preserve_aspect: bool = True


@dataclass(slots=True)
class ChartDataLabelIR:
    text: str
    position: str = "outEnd"  # outEnd | inEnd | ctr
    color: Optional[ColorRGBA] = None
    bold: bool = False


@dataclass(slots=True)
class ChartSeriesIR:
    name: str
    values: list[float]
    color: Optional[ColorRGBA] = None
    no_fill: bool = False
    point_colors: dict[int, ColorRGBA] = field(default_factory=dict)
    data_labels: dict[int, ChartDataLabelIR] = field(default_factory=dict)


@dataclass(slots=True)
class DrawChart:
    x: float
    y: float
    width: float
    height: float
    chart_type: Literal["bar", "column", "line", "pie"]
    title: Optional[str]
    categories: list[str]
    series: list[ChartSeriesIR]
    grouping: str = "clustered"  # clustered | stacked | percentStacked
    cat_reverse: bool = False
    has_legend: bool = True
    show_val_axis: bool = True
    val_max: Optional[float] = None
    show_frame: bool = False


DrawCommand = (
    DrawRect
    | DrawEllipse
    | DrawLine
    | DrawPolygon
    | DrawTextBox
    | DrawImage
    | DrawChart
)


@dataclass(slots=True)
class PageIR:
    width_pt: float
    height_pt: float
    background: ColorRGBA = WHITE
    commands: list[DrawCommand] = field(default_factory=list)
    label: Optional[str] = None
