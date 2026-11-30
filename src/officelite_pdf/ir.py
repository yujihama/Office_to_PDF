"""Format-agnostic, streaming Scene-Graph Intermediate Representation (IR).

All coordinates use top-left origin `(0, 0)` in PDF points (1 pt = 1/72 inch).
Pages are yielded one at a time so multi-hundred-page documents stay O(1) in RAM.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Literal, Optional


@dataclass(frozen=True, slots=True)
class ColorRGBA:
    """Normalized RGBA color (0.0 - 1.0 per channel)."""

    r: float
    g: float
    b: float
    a: float = 1.0

    @classmethod
    def from_hex(cls, hex_str: str, alpha: float = 1.0) -> "ColorRGBA":
        s = hex_str.strip().lstrip("#")
        if len(s) == 3:
            s = "".join(ch * 2 for ch in s)
        if len(s) != 6:
            return cls(0.0, 0.0, 0.0, alpha)
        return cls(
            int(s[0:2], 16) / 255.0,
            int(s[2:4], 16) / 255.0,
            int(s[4:6], 16) / 255.0,
            max(0.0, min(1.0, alpha)),
        )

    @classmethod
    def from_rgb_int(cls, r: int, g: int, b: int, alpha: float = 1.0) -> "ColorRGBA":
        return cls(r / 255.0, g / 255.0, b / 255.0, max(0.0, min(1.0, alpha)))

    def with_alpha(self, alpha: float) -> "ColorRGBA":
        return ColorRGBA(self.r, self.g, self.b, max(0.0, min(1.0, alpha)))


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


@dataclass(frozen=True, slots=True)
class TextSpan:
    text: str
    font: FontSpec = field(default_factory=FontSpec)
    highlight: Optional[ColorRGBA] = None
    link_url: Optional[str] = None


@dataclass(slots=True)
class TextParagraph:
    spans: list[TextSpan] = field(default_factory=list)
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
    points: list[tuple[float, float]]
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
    paragraphs: list[TextParagraph]
    valign: VAlign = "top"
    padding_top: float = 2.0
    padding_right: float = 3.0
    padding_bottom: float = 2.0
    padding_left: float = 3.0
    clip: bool = False
    shrink_to_fit: bool = False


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
