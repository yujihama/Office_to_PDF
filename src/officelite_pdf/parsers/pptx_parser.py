"""PresentationML (`.pptx`) parser -> exact slide-geometry `PageIR` stream."""

from __future__ import annotations

from io import BytesIO
from typing import BinaryIO, Iterator, Optional
import zipfile

from lxml import etree
from PIL import Image
from pptx import Presentation
from pptx.enum.dml import MSO_FILL, MSO_THEME_COLOR
from pptx.enum.shapes import MSO_SHAPE, MSO_SHAPE_TYPE
from pptx.enum.text import MSO_ANCHOR, MSO_AUTO_SIZE, PP_ALIGN

from ..ir import (
    BLACK,
    DARK_GRAY,
    HEADER_FILL,
    LIGHT_BORDER,
    WHITE,
    ChartDataLabelIR,
    ChartSeriesIR,
    ColorRGBA,
    DashStyle,
    DrawChart,
    DrawCommand,
    DrawEllipse,
    DrawImage,
    DrawLine,
    DrawPolygon,
    DrawRect,
    DrawTextBox,
    FontSpec,
    HAlign,
    PageIR,
    TextParagraph,
    TextSpan,
    VAlign,
)
from ..ooxml_utils import (
    DEFAULT_OFFICE_THEME,
    NS,
    MeasureFunc,
    classify_font_role,
    default_heuristic_measure,
    emu_to_pt,
    extract_theme_colors_from_xml,
    resolve_drawingml_color,
)

THEME_ENUM_TO_KEY = {
    MSO_THEME_COLOR.DARK_1: "dk1",
    MSO_THEME_COLOR.LIGHT_1: "lt1",
    MSO_THEME_COLOR.DARK_2: "dk2",
    MSO_THEME_COLOR.LIGHT_2: "lt2",
    MSO_THEME_COLOR.ACCENT_1: "accent1",
    MSO_THEME_COLOR.ACCENT_2: "accent2",
    MSO_THEME_COLOR.ACCENT_3: "accent3",
    MSO_THEME_COLOR.ACCENT_4: "accent4",
    MSO_THEME_COLOR.ACCENT_5: "accent5",
    MSO_THEME_COLOR.ACCENT_6: "accent6",
    MSO_THEME_COLOR.HYPERLINK: "hlink",
    MSO_THEME_COLOR.FOLLOWED_HYPERLINK: "folHlink",
    MSO_THEME_COLOR.BACKGROUND_1: "bg1",
    MSO_THEME_COLOR.BACKGROUND_2: "bg2",
    MSO_THEME_COLOR.TEXT_1: "tx1",
    MSO_THEME_COLOR.TEXT_2: "tx2",
}


class _CoordTransform:
    """Maps group-local coordinates into slide-space PDF points."""

    def __init__(
        self,
        scale_x: float = 1.0,
        scale_y: float = 1.0,
        offset_x: float = 0.0,
        offset_y: float = 0.0,
    ) -> None:
        self.scale_x = scale_x
        self.scale_y = scale_y
        self.offset_x = offset_x
        self.offset_y = offset_y

    def map_rect(self, x_pt: float, y_pt: float, w_pt: float, h_pt: float) -> tuple[float, float, float, float]:
        return (
            self.offset_x + x_pt * self.scale_x,
            self.offset_y + y_pt * self.scale_y,
            w_pt * self.scale_x,
            h_pt * self.scale_y,
        )


def parse_pptx_pages(
    source: str | bytes | BinaryIO,
    measure_fn: MeasureFunc = default_heuristic_measure,
) -> Iterator[PageIR]:
    """Stream slides from `.pptx` as `PageIR` objects."""
    if isinstance(source, bytes):
        raw_bytes = source
        stream: str | BinaryIO = BytesIO(source)
    elif isinstance(source, str):
        with open(source, "rb") as fh:
            raw_bytes = fh.read()
        stream = BytesIO(raw_bytes)
    else:
        pos = source.tell()
        raw_bytes = source.read()
        source.seek(pos)
        stream = BytesIO(raw_bytes)

    theme = _read_pptx_theme(raw_bytes)
    prs = Presentation(stream)
    slide_w = emu_to_pt(prs.slide_width) or 960.0
    slide_h = emu_to_pt(prs.slide_height) or 540.0

    for idx, slide in enumerate(prs.slides, start=1):
        bg_color = _resolve_slide_background(slide, theme)
        cmds: list[DrawCommand] = []

        # Render decorative non-placeholder shapes from master & layout
        try:
            if getattr(slide, "follow_master_background", True):
                for m_shape in slide.slide_layout.slide_master.shapes:
                    if not m_shape.is_placeholder:
                        _emit_shape(m_shape, cmds, theme, bg_color, _CoordTransform(), measure_fn)
            for l_shape in slide.slide_layout.shapes:
                if not l_shape.is_placeholder:
                    _emit_shape(l_shape, cmds, theme, bg_color, _CoordTransform(), measure_fn)
        except Exception:
            pass

        xfrm = _CoordTransform()
        for shape in slide.shapes:
            _emit_shape(shape, cmds, theme, bg_color, xfrm, measure_fn)

        yield PageIR(
            width_pt=slide_w,
            height_pt=slide_h,
            background=bg_color,
            commands=cmds,
            label=f"Slide {idx}",
        )


def _read_pptx_theme(raw_bytes: bytes) -> dict[str, str]:
    try:
        with zipfile.ZipFile(BytesIO(raw_bytes), "r") as zf:
            for name in sorted(zf.namelist()):
                if name.startswith("ppt/theme/theme") and name.endswith(".xml"):
                    return extract_theme_colors_from_xml(zf.read(name))
    except Exception:
        pass
    return dict(DEFAULT_OFFICE_THEME)


def _resolve_slide_background(slide, theme: dict[str, str]) -> ColorRGBA:
    for obj in (slide, getattr(slide, "slide_layout", None), getattr(getattr(slide, "slide_layout", None), "slide_master", None)):
        if obj is None:
            continue
        el = obj._element
        bg_pr = el.find(".//p:bg/p:bgPr", namespaces=NS)
        if bg_pr is not None:
            solid = bg_pr.find("a:solidFill", namespaces=NS)
            col = resolve_drawingml_color(solid, theme)
            if col is not None:
                return col
            grad_stop = bg_pr.find(".//a:gradFill/a:gsLst/a:gs[1]", namespaces=NS)
            col = resolve_drawingml_color(grad_stop, theme)
            if col is not None:
                return col
        bg_ref = el.find(".//p:bg/p:bgRef", namespaces=NS)
        col = resolve_drawingml_color(bg_ref, theme)
        if col is not None:
            return col
    return WHITE


def _default_text_color_for_bg(bg: ColorRGBA, theme: dict[str, str]) -> ColorRGBA:
    lum = 0.2126 * bg.r + 0.7152 * bg.g + 0.0722 * bg.b
    if lum < 0.42:
        return WHITE
    dk1 = ColorRGBA.from_hex(theme.get("dk1", "0F172A"))
    dk_lum = 0.2126 * dk1.r + 0.7152 * dk1.g + 0.0722 * dk1.b
    return dk1 if dk_lum < 0.6 else BLACK


def _emit_shape(
    shape,
    cmds: list[DrawCommand],
    theme: dict[str, str],
    slide_bg: ColorRGBA,
    xfrm: _CoordTransform,
    measure_fn: MeasureFunc,
) -> None:
    stype = shape.shape_type

    # GroupShape recursive coordinate mapping
    if stype == MSO_SHAPE_TYPE.GROUP:
        gx, gy, gw, gh = xfrm.map_rect(
            emu_to_pt(shape.left),
            emu_to_pt(shape.top),
            emu_to_pt(shape.width),
            emu_to_pt(shape.height),
        )
        grp_sp_pr = shape._element.find("p:grpSpPr/a:xfrm", namespaces=NS)
        ch_off = grp_sp_pr.find("a:chOff", namespaces=NS) if grp_sp_pr is not None else None
        ch_ext = grp_sp_pr.find("a:chExt", namespaces=NS) if grp_sp_pr is not None else None
        if ch_off is not None and ch_ext is not None:
            ch_x = emu_to_pt(int(ch_off.get("x", "0")))
            ch_y = emu_to_pt(int(ch_off.get("y", "0")))
            ch_w = emu_to_pt(int(ch_ext.get("cx", "1"))) or gw or 1.0
            ch_h = emu_to_pt(int(ch_ext.get("cy", "1"))) or gh or 1.0
            sx = gw / ch_w if ch_w > 0 else 1.0
            sy = gh / ch_h if ch_h > 0 else 1.0
            sub_xfrm = _CoordTransform(
                scale_x=sx,
                scale_y=sy,
                offset_x=gx - ch_x * sx,
                offset_y=gy - ch_y * sy,
            )
        else:
            sub_xfrm = xfrm
        for child in shape.shapes:
            _emit_shape(child, cmds, theme, slide_bg, sub_xfrm, measure_fn)
        return

    x, y, w, h = xfrm.map_rect(
        emu_to_pt(getattr(shape, "left", 0)),
        emu_to_pt(getattr(shape, "top", 0)),
        emu_to_pt(getattr(shape, "width", 0)),
        emu_to_pt(getattr(shape, "height", 0)),
    )

    # Picture
    if stype == MSO_SHAPE_TYPE.PICTURE or hasattr(shape, "image"):
        try:
            blob = shape.image.blob
            blob = _apply_pptx_crop_if_needed(shape, blob)
            cmds.append(DrawImage(x=x, y=y, width=w, height=h, image_bytes=blob, preserve_aspect=False))
            return
        except Exception:
            pass

    # GraphicFrame: Table or Chart
    if getattr(shape, "has_table", False):
        _emit_pptx_table(shape.table, x, y, w, h, cmds, theme, slide_bg)
        return

    if getattr(shape, "has_chart", False):
        chart_cmd = _extract_pptx_chart(shape.chart, x, y, w, h, theme)
        if chart_cmd is not None:
            cmds.append(chart_cmd)
            return

    # Connector / Line
    if stype == MSO_SHAPE_TYPE.LINE or shape._element.tag.endswith("cxnSp"):
        stroke_col, stroke_w, dash = _extract_shape_stroke(shape._element, theme)
        if stroke_col is None:
            stroke_col = ColorRGBA.from_hex(theme.get("accent1", "64748B"))
        flip_h = shape._element.find(".//a:xfrm", namespaces=NS)
        fh = flip_h.get("flipH") == "1" if flip_h is not None else False
        fv = flip_h.get("flipV") == "1" if flip_h is not None else False
        x1, x2 = (x + w, x) if fh else (x, x + w)
        y1, y2 = (y + h, y) if fv else (y, y + h)
        cmds.append(DrawLine(x1=x1, y1=y1, x2=x2, y2=y2, color=stroke_col, width=max(0.75, stroke_w), dash=dash))
        return

    # AutoShape / Placeholder / TextBox geometry
    fill_col = _extract_shape_fill(shape._element, theme)
    stroke_col, stroke_w, dash = _extract_shape_stroke(shape._element, theme)

    prst_el = shape._element.find(".//a:prstGeom", namespaces=NS)
    prst = prst_el.get("prst", "rect") if prst_el is not None else "rect"

    if fill_col is not None or (stroke_col is not None and stroke_w > 0):
        if prst in ("ellipse", "oval"):
            cmds.append(
                DrawEllipse(
                    cx=x + w * 0.5,
                    cy=y + h * 0.5,
                    rx=w * 0.5,
                    ry=h * 0.5,
                    fill=fill_col,
                    stroke=stroke_col,
                    stroke_width=stroke_w,
                )
            )
        elif prst in ("chevron", "homePlate", "pentagon"):
            notch = min(w * 0.22, h * 0.45)
            if prst == "chevron":
                pts = [
                    (x, y),
                    (x + w - notch, y),
                    (x + w, y + h * 0.5),
                    (x + w - notch, y + h),
                    (x, y + h),
                    (x + notch, y + h * 0.5),
                ]
            else:
                pts = [
                    (x, y),
                    (x + w - notch, y),
                    (x + w, y + h * 0.5),
                    (x + w - notch, y + h),
                    (x, y + h),
                ]
            cmds.append(DrawPolygon(points=pts, fill=fill_col, stroke=stroke_col, stroke_width=stroke_w))
        elif prst in ("triangle", "isoscelesTriangle"):
            pts = [(x + w * 0.5, y), (x + w, y + h), (x, y + h)]
            cmds.append(DrawPolygon(points=pts, fill=fill_col, stroke=stroke_col, stroke_width=stroke_w))
        elif prst == "rightArrow":
            head_w = min(w * 0.35, h * 0.8)
            shaft_y1 = y + h * 0.25
            shaft_y2 = y + h * 0.75
            pts = [
                (x, shaft_y1),
                (x + w - head_w, shaft_y1),
                (x + w - head_w, y),
                (x + w, y + h * 0.5),
                (x + w - head_w, y + h),
                (x + w - head_w, shaft_y2),
                (x, shaft_y2),
            ]
            cmds.append(DrawPolygon(points=pts, fill=fill_col, stroke=stroke_col, stroke_width=stroke_w))
        else:
            radius = 0.0
            if prst in ("roundRect", "snipRoundRect", "round2SameRect"):
                adj_gd = prst_el.find("a:avLst/a:gd", namespaces=NS) if prst_el is not None else None
                if adj_gd is not None and adj_gd.get("fmla", "").startswith("val "):
                    try:
                        adj_val = int(adj_gd.get("fmla", "val 16667").split()[1]) / 100000.0
                        radius = min(w, h) * adj_val
                    except Exception:
                        radius = min(w, h) * 0.14
                else:
                    radius = min(10.0, min(w, h) * 0.16)
            cmds.append(
                DrawRect(
                    x=x,
                    y=y,
                    width=w,
                    height=h,
                    fill=fill_col,
                    stroke=stroke_col,
                    stroke_width=stroke_w,
                    corner_radius=radius,
                    dash=dash,
                )
            )

    # TextFrame
    if getattr(shape, "has_text_frame", False):
        effective_bg = fill_col if (fill_col is not None and fill_col.a > 0.35) else slide_bg
        default_fg = _default_text_color_for_bg(effective_bg, theme)
        default_sz = _infer_placeholder_default_size(shape)
        tb = _build_textbox_from_text_frame(
            shape.text_frame,
            x=x,
            y=y,
            w=w,
            h=h,
            theme=theme,
            default_fg=default_fg,
            default_size_pt=default_sz,
        )
        if tb is not None:
            cmds.append(tb)


def _infer_placeholder_default_size(shape) -> float:
    if getattr(shape, "is_placeholder", False):
        try:
            ph_type = str(shape.placeholder_format.type)
            if "TITLE" in ph_type and "SUBTITLE" not in ph_type:
                return 26.0
            if "SUBTITLE" in ph_type:
                return 16.0
            if "FOOTER" in ph_type or "SLIDE_NUMBER" in ph_type or "DATE" in ph_type:
                return 9.0
        except Exception:
            pass
    return 14.0


def _extract_shape_fill(sp_el: etree._Element, theme: dict[str, str]) -> Optional[ColorRGBA]:
    sp_pr = sp_el.find("p:spPr", namespaces=NS)
    if sp_pr is not None:
        if sp_pr.find("a:noFill", namespaces=NS) is not None:
            return None
        solid = sp_pr.find("a:solidFill", namespaces=NS)
        col = resolve_drawingml_color(solid, theme)
        if col is not None:
            return col
        grad_gs = sp_pr.find(".//a:gradFill/a:gsLst/a:gs[1]", namespaces=NS)
        col = resolve_drawingml_color(grad_gs, theme)
        if col is not None:
            return col

    style_fill = sp_el.find("p:style/a:fillRef", namespaces=NS)
    if style_fill is not None and style_fill.get("idx", "0") != "0":
        return resolve_drawingml_color(style_fill, theme)
    return None


def _extract_shape_stroke(sp_el: etree._Element, theme: dict[str, str]) -> tuple[Optional[ColorRGBA], float, DashStyle]:
    ln = sp_el.find("p:spPr/a:ln", namespaces=NS)
    if ln is not None:
        if ln.find("a:noFill", namespaces=NS) is not None:
            return None, 0.0, "solid"
        w_emu = ln.get("w")
        w_pt = emu_to_pt(int(w_emu)) if w_emu else 0.75
        dash_el = ln.find("a:prstDash", namespaces=NS)
        dash_val = dash_el.get("val", "solid") if dash_el is not None else "solid"
        dash: DashStyle = "dotted" if "dot" in dash_val.lower() else ("dashed" if "dash" in dash_val.lower() else "solid")
        solid = ln.find("a:solidFill", namespaces=NS)
        col = resolve_drawingml_color(solid, theme)
        if col is not None:
            return col, max(0.4, w_pt), dash

    ln_ref = sp_el.find("p:style/a:lnRef", namespaces=NS)
    if ln_ref is not None and ln_ref.get("idx", "0") != "0":
        col = resolve_drawingml_color(ln_ref, theme)
        if col is not None:
            return col, 0.75, "solid"
    return None, 0.0, "solid"


def _build_textbox_from_text_frame(
    tf,
    x: float,
    y: float,
    w: float,
    h: float,
    theme: dict[str, str],
    default_fg: ColorRGBA,
    default_size_pt: float = 14.0,
) -> Optional[DrawTextBox]:
    pad_l = emu_to_pt(tf.margin_left) if tf.margin_left is not None else 5.0
    pad_r = emu_to_pt(tf.margin_right) if tf.margin_right is not None else 5.0
    pad_t = emu_to_pt(tf.margin_top) if tf.margin_top is not None else 3.5
    pad_b = emu_to_pt(tf.margin_bottom) if tf.margin_bottom is not None else 3.5

    valign: VAlign = "top"
    if tf.vertical_anchor == MSO_ANCHOR.MIDDLE:
        valign = "middle"
    elif tf.vertical_anchor == MSO_ANCHOR.BOTTOM:
        valign = "bottom"

    shrink = tf.auto_size == MSO_AUTO_SIZE.TEXT_TO_FIT_SHAPE or True
    paragraphs: list[TextParagraph] = []
    has_any_text = False
    auto_num_counter: dict[int, int] = {}

    for p in tf.paragraphs:
        align: HAlign = "left"
        if p.alignment == PP_ALIGN.CENTER:
            align = "center"
        elif p.alignment == PP_ALIGN.RIGHT:
            align = "right"
        elif p.alignment == PP_ALIGN.JUSTIFY:
            align = "justify"

        level = p.level or 0
        p_pr = p._p.find("a:pPr", namespaces=NS)
        def_rpr = p_pr.find("a:defRPr", namespaces=NS) if p_pr is not None else None

        p_def_size = default_size_pt
        if p.font and p.font.size is not None:
            p_def_size = p.font.size.pt
        elif def_rpr is not None and def_rpr.get("sz"):
            p_def_size = int(def_rpr.get("sz", "1400")) / 100.0

        p_def_bold = bool(p.font.bold) if (p.font and p.font.bold is not None) else False
        p_def_color = _resolve_pptx_font_color(p.font, def_rpr, theme, default_fg)

        # Bullet / auto-numbering
        bullet_prefix: Optional[str] = None
        if p_pr is not None and p_pr.find("a:buNone", namespaces=NS) is None:
            bu_char = p_pr.find("a:buChar", namespaces=NS)
            bu_auto = p_pr.find("a:buAutoNum", namespaces=NS)
            if bu_char is not None and bu_char.get("char"):
                ch = bu_char.get("char", "•")
                cp = ord(ch[0])
                if cp >= 0xE000:
                    bullet_prefix = "•"
                elif ch[0] in ("➢", "➤", "▸", "►", "‣", "➔", "➜"):
                    bullet_prefix = "▶"
                else:
                    bullet_prefix = ch
            elif bu_auto is not None:
                auto_num_counter[level] = auto_num_counter.get(level, 0) + 1
                bullet_prefix = f"{auto_num_counter[level]}."

        spans: list[TextSpan] = []
        # Iterate child elements of <a:p> to preserve <a:br/> line breaks and <a:r>/<a:fld> runs
        for child in p._p:
            local = etree.QName(child).localname
            if local == "br":
                spans.append(TextSpan(text="\n", font=FontSpec(size_pt=p_def_size, bold=p_def_bold, color=p_def_color)))
            elif local in ("r", "fld"):
                t_el = child.find("a:t", namespaces=NS)
                txt = t_el.text if (t_el is not None and t_el.text) else ""
                if not txt:
                    continue
                has_any_text = True
                rpr = child.find("a:rPr", namespaces=NS)
                sz = int(rpr.get("sz")) / 100.0 if (rpr is not None and rpr.get("sz")) else p_def_size
                bold = (rpr.get("b") in ("1", "true")) if (rpr is not None and rpr.get("b") is not None) else p_def_bold
                italic = (rpr.get("i") in ("1", "true")) if (rpr is not None and rpr.get("i") is not None) else False
                underline = (rpr.get("u") not in (None, "none")) if rpr is not None else False
                strike = (rpr.get("strike") not in (None, "noStrike")) if rpr is not None else False

                latin_el = rpr.find("a:latin", namespaces=NS) if rpr is not None else None
                ea_el = rpr.find("a:ea", namespaces=NS) if rpr is not None else None
                fam = (ea_el.get("typeface") if ea_el is not None else None) or (
                    latin_el.get("typeface") if latin_el is not None else None
                )
                col = resolve_drawingml_color(rpr.find("a:solidFill", namespaces=NS) if rpr is not None else None, theme) or p_def_color
                spans.append(
                    TextSpan(
                        text=txt,
                        font=FontSpec(
                            role=classify_font_role(fam),
                            size_pt=sz,
                            bold=bold,
                            italic=italic,
                            underline=underline,
                            strike=strike,
                            color=col,
                            family_hint=fam,
                        ),
                    )
                )

        if not spans and p.text:
            has_any_text = True
            spans.append(TextSpan(text=p.text, font=FontSpec(size_pt=p_def_size, bold=p_def_bold, color=p_def_color)))

        sp_before = p.space_before.pt if p.space_before is not None else 0.0
        sp_after = p.space_after.pt if p.space_after is not None else 2.5
        lh_mult = 1.24
        if p.line_spacing is not None:
            if isinstance(p.line_spacing, float) and p.line_spacing < 5.0:
                lh_mult = max(1.0, p.line_spacing * 1.15)
            elif hasattr(p.line_spacing, "pt") and p_def_size > 0:
                lh_mult = max(1.0, p.line_spacing.pt / p_def_size)

        indent_l = level * 14.0
        if p_pr is not None and p_pr.get("marL"):
            try:
                indent_l = max(0.0, emu_to_pt(int(p_pr.get("marL", "0"))))
            except Exception:
                pass

        paragraphs.append(
            TextParagraph(
                spans=spans,
                align=align,
                line_height_mult=lh_mult,
                space_before_pt=sp_before,
                space_after_pt=sp_after,
                indent_left_pt=indent_l,
                bullet_prefix=bullet_prefix if spans else None,
            )
        )

    if not has_any_text:
        return None

    return DrawTextBox(
        x=x,
        y=y,
        width=w,
        height=h,
        paragraphs=paragraphs,
        valign=valign,
        padding_top=pad_t,
        padding_right=pad_r,
        padding_bottom=pad_b,
        padding_left=pad_l,
        clip=False,
        shrink_to_fit=shrink,
    )


def _resolve_pptx_font_color(font_obj, rpr_el: Optional[etree._Element], theme: dict[str, str], fallback: ColorRGBA) -> ColorRGBA:
    if rpr_el is not None:
        solid = rpr_el.find("a:solidFill", namespaces=NS)
        col = resolve_drawingml_color(solid, theme)
        if col is not None:
            return col
    try:
        if font_obj is not None and font_obj.color is not None and font_obj.color.type is not None:
            if hasattr(font_obj.color, "rgb") and font_obj.color.rgb is not None:
                return ColorRGBA.from_hex(str(font_obj.color.rgb))
            if hasattr(font_obj.color, "theme_color") and font_obj.color.theme_color in THEME_ENUM_TO_KEY:
                key = THEME_ENUM_TO_KEY[font_obj.color.theme_color]
                return ColorRGBA.from_hex(theme.get(key, "000000"))
    except Exception:
        pass
    return fallback


def _emit_pptx_table(table, x: float, y: float, w: float, h: float, cmds: list[DrawCommand], theme: dict[str, str], slide_bg: ColorRGBA) -> None:
    col_widths = [emu_to_pt(col.width) for col in table.columns]
    total_cw = sum(col_widths) or 1.0
    if abs(total_cw - w) > 1.0 and w > 10.0:
        scale_x = w / total_cw
        col_widths = [cw * scale_x for cw in col_widths]

    row_heights = [max(16.0, emu_to_pt(row.height)) for row in table.rows]
    total_rh = sum(row_heights) or 1.0
    if total_rh < h * 0.85 and h > 10.0:
        # Respect explicit row heights unless table frame is tighter
        pass
    elif total_rh > h * 1.15 and h > 20.0:
        scale_y = h / total_rh
        row_heights = [rh * scale_y for rh in row_heights]

    tbl_pr = table._tbl.find("a:tblPr", namespaces=NS)
    first_row_hdr = tbl_pr is not None and tbl_pr.get("firstRow") in ("1", "true")
    band_row = tbl_pr is not None and tbl_pr.get("bandRow") in ("1", "true")
    accent_hdr = ColorRGBA.from_hex(theme.get("accent1", "1E3A8A"))
    zebra_bg = ColorRGBA(0.95, 0.97, 0.99, 1.0)

    col_offsets = [x]
    for cw in col_widths:
        col_offsets.append(col_offsets[-1] + cw)
    row_offsets = [y]
    for rh in row_heights:
        row_offsets.append(row_offsets[-1] + rh)

    n_rows = len(table.rows)
    n_cols = len(table.columns)

    for r_idx in range(n_rows):
        for c_idx in range(n_cols):
            cell = table.cell(r_idx, c_idx)
            if getattr(cell, "is_spanned", False):
                continue
            span_r = max(1, getattr(cell, "span_height", 1))
            span_c = max(1, getattr(cell, "span_width", 1))
            cx = col_offsets[c_idx]
            cy = row_offsets[r_idx]
            cw = col_offsets[min(n_cols, c_idx + span_c)] - cx
            ch = row_offsets[min(n_rows, r_idx + span_r)] - cy

            tc_pr = cell._tc.find("a:tcPr", namespaces=NS)
            cell_fill: Optional[ColorRGBA] = None
            explicit_no_fill = False
            if tc_pr is not None:
                if tc_pr.find("a:noFill", namespaces=NS) is not None:
                    explicit_no_fill = True
                else:
                    cell_fill = resolve_drawingml_color(tc_pr.find("a:solidFill", namespaces=NS), theme)

            if cell_fill is None and not explicit_no_fill:
                if r_idx == 0 and first_row_hdr:
                    cell_fill = accent_hdr
                elif band_row and r_idx % 2 == 1:
                    cell_fill = zebra_bg
                else:
                    cell_fill = WHITE

            has_explicit_bdr = tc_pr is not None and any(
                tc_pr.find(f"a:{btag}", namespaces=NS) is not None for btag in ("lnL", "lnR", "lnT", "lnB")
            )
            if has_explicit_bdr:
                if cell_fill is not None:
                    cmds.append(DrawRect(x=cx, y=cy, width=cw, height=ch, fill=cell_fill, stroke=None, stroke_width=0.0))
                for btag, x1, y1, x2, y2 in (
                    ("lnT", cx, cy, cx + cw, cy),
                    ("lnB", cx, cy + ch, cx + cw, cy + ch),
                    ("lnL", cx, cy, cx, cy + ch),
                    ("lnR", cx + cw, cy, cx + cw, cy + ch),
                ):
                    ln_el = tc_pr.find(f"a:{btag}", namespaces=NS) if tc_pr is not None else None
                    if ln_el is None or ln_el.find("a:noFill", namespaces=NS) is not None:
                        continue
                    b_col = resolve_drawingml_color(ln_el.find("a:solidFill", namespaces=NS), theme) or LIGHT_BORDER
                    b_w = emu_to_pt(int(ln_el.get("w", "9525")))
                    cmds.append(DrawLine(x1=x1, y1=y1, x2=x2, y2=y2, color=b_col, width=max(0.4, b_w)))
            else:
                cmds.append(
                    DrawRect(
                        x=cx,
                        y=cy,
                        width=cw,
                        height=ch,
                        fill=cell_fill,
                        stroke=LIGHT_BORDER,
                        stroke_width=0.6,
                    )
                )

            eff_bg = cell_fill if cell_fill is not None else slide_bg
            fg = _default_text_color_for_bg(eff_bg, theme)
            tb = _build_textbox_from_text_frame(
                cell.text_frame,
                x=cx,
                y=cy,
                w=cw,
                h=ch,
                theme=theme,
                default_fg=fg,
                default_size_pt=10.5,
            )
            if tb is not None and tc_pr is not None:
                anc = tc_pr.get("anchor")
                if anc == "ctr":
                    tb.valign = "middle"
                elif anc == "b":
                    tb.valign = "bottom"
                elif anc == "t":
                    tb.valign = "top"
                for attr_n, field_n in (("marL", "padding_left"), ("marR", "padding_right"), ("marT", "padding_top"), ("marB", "padding_bottom")):
                    if tc_pr.get(attr_n) is not None:
                        setattr(tb, field_n, emu_to_pt(int(tc_pr.get(attr_n, "45720"))))
            if tb is not None:
                if r_idx == 0 and first_row_hdr:
                    for p in tb.paragraphs:
                        p.spans = [
                            TextSpan(
                                text=s.text,
                                font=FontSpec(
                                    role=s.font.role,
                                    size_pt=s.font.size_pt,
                                    bold=True,
                                    italic=s.font.italic,
                                    color=s.font.color,
                                ),
                            )
                            for s in p.spans
                        ]
                cmds.append(tb)


def _extract_pptx_chart(chart, x: float, y: float, w: float, h: float, theme: dict[str, str]) -> Optional[DrawChart]:
    try:
        c_space = chart._chartSpace
        title_txt: Optional[str] = None
        if chart.has_title:
            try:
                title_txt = chart.chart_title.text_frame.text.strip() or None
            except Exception:
                pass

        plot_area = c_space.find(".//c:plotArea", namespaces=NS)
        if plot_area is None:
            return None

        ctype = "column"
        grouping = "clustered"
        chart_node = plot_area.find("c:barChart", namespaces=NS)
        if chart_node is not None:
            bar_dir = chart_node.find("c:barDir", namespaces=NS)
            ctype = "bar" if (bar_dir is not None and bar_dir.get("val") == "bar") else "column"
            grp_el = chart_node.find("c:grouping", namespaces=NS)
            if grp_el is not None and grp_el.get("val"):
                grouping = grp_el.get("val", "clustered")
        else:
            for tag_name, mapped in (("c:lineChart", "line"), ("c:pieChart", "pie"), ("c:doughnutChart", "pie"), ("c:areaChart", "line")):
                chart_node = plot_area.find(tag_name, namespaces=NS)
                if chart_node is not None:
                    ctype = mapped
                    break
        if chart_node is None:
            return None

        cat_orient = plot_area.find("c:catAx/c:scaling/c:orientation", namespaces=NS)
        cat_reverse = cat_orient is not None and cat_orient.get("val") == "maxMin"

        val_tick_pos = plot_area.find("c:valAx/c:tickLblPos", namespaces=NS)
        show_val_axis = not (val_tick_pos is not None and val_tick_pos.get("val") == "none")

        val_max_el = plot_area.find("c:valAx/c:scaling/c:max", namespaces=NS)
        val_max = float(val_max_el.get("val")) if (val_max_el is not None and val_max_el.get("val")) else None

        has_legend = c_space.find(".//c:legend", namespaces=NS) is not None
        c_sp_pr = c_space.find("c:spPr/a:ln", namespaces=NS)
        show_frame = c_sp_pr is not None and c_sp_pr.find("a:noFill", namespaces=NS) is None

        categories: list[str] = []
        series_list: list[ChartSeriesIR] = []
        for idx, ser_el in enumerate(chart_node.findall("c:ser", namespaces=NS)):
            name_pts = ser_el.findall(".//c:tx//c:pt/c:v", namespaces=NS)
            ser_name = name_pts[0].text if (name_pts and name_pts[0].text) else f"Series {idx + 1}"

            if not categories:
                cat_pts = ser_el.findall(".//c:cat//c:pt/c:v", namespaces=NS)
                categories = [pt.text or "" for pt in cat_pts]

            val_pts = ser_el.findall(".//c:val//c:pt/c:v", namespaces=NS)
            vals: list[float] = []
            for vp in val_pts:
                try:
                    vals.append(float(vp.text or "0"))
                except Exception:
                    vals.append(0.0)

            ser_sp_pr = ser_el.find("c:spPr", namespaces=NS)
            no_fill = ser_sp_pr is not None and ser_sp_pr.find("a:noFill", namespaces=NS) is not None
            ser_col = resolve_drawingml_color(ser_sp_pr.find("a:solidFill", namespaces=NS) if ser_sp_pr is not None else None, theme)

            pt_colors: dict[int, ColorRGBA] = {}
            for dp_el in ser_el.findall("c:dPt", namespaces=NS):
                idx_el = dp_el.find("c:idx", namespaces=NS)
                dp_solid = dp_el.find("c:spPr/a:solidFill", namespaces=NS)
                if idx_el is not None and idx_el.get("val") is not None:
                    c_resolved = resolve_drawingml_color(dp_solid, theme)
                    if c_resolved is not None:
                        pt_colors[int(idx_el.get("val", "0"))] = c_resolved

            d_labels: dict[int, ChartDataLabelIR] = {}
            _ser_dl = ser_el.find("c:dLbls", namespaces=NS)
            dlbls_el = _ser_dl if _ser_dl is not None else chart_node.find("c:dLbls", namespaces=NS)
            if dlbls_el is not None:
                def_show_val = dlbls_el.find("c:showVal", namespaces=NS)
                show_all_vals = def_show_val is not None and def_show_val.get("val") in ("1", "true")
                if show_all_vals:
                    for v_i, v_num in enumerate(vals):
                        d_labels[v_i] = ChartDataLabelIR(text=f"{v_num:g}")
                for dl_el in dlbls_el.findall("c:dLbl", namespaces=NS):
                    dl_idx_el = dl_el.find("c:idx", namespaces=NS)
                    if dl_idx_el is None or dl_idx_el.get("val") is None:
                        continue
                    dl_i = int(dl_idx_el.get("val", "0"))
                    t_nodes = dl_el.findall(".//a:t", namespaces=NS)
                    dl_txt = "".join(tn.text or "" for tn in t_nodes).strip()
                    if not dl_txt:
                        sv = dl_el.find("c:showVal", namespaces=NS)
                        if sv is not None and sv.get("val") in ("1", "true") and dl_i < len(vals):
                            dl_txt = f"{vals[dl_i]:g}"
                    if dl_txt:
                        pos_el = dl_el.find("c:dLblPos", namespaces=NS)
                        pos_val = pos_el.get("val", "outEnd") if pos_el is not None else "outEnd"
                        rpr = dl_el.find(".//a:rPr", namespaces=NS)
                        dl_bold = rpr is not None and rpr.get("b") in ("1", "true")
                        dl_col = resolve_drawingml_color(rpr.find("a:solidFill", namespaces=NS) if rpr is not None else None, theme)
                        d_labels[dl_i] = ChartDataLabelIR(text=dl_txt, position=pos_val, color=dl_col, bold=dl_bold)

            series_list.append(
                ChartSeriesIR(
                    name=ser_name,
                    values=vals,
                    color=ser_col,
                    no_fill=no_fill,
                    point_colors=pt_colors,
                    data_labels=d_labels,
                )
            )

        if not series_list:
            return None

        return DrawChart(
            x=x,
            y=y,
            width=w,
            height=h,
            chart_type=ctype,  # type: ignore[arg-type]
            title=title_txt,
            categories=categories,
            series=series_list,
            grouping=grouping,
            cat_reverse=cat_reverse,
            has_legend=has_legend,
            show_val_axis=show_val_axis,
            val_max=val_max,
            show_frame=show_frame,
        )
    except Exception:
        return None


def _apply_pptx_crop_if_needed(shape, blob: bytes) -> bytes:
    cl = getattr(shape, "crop_left", 0.0) or 0.0
    cr = getattr(shape, "crop_right", 0.0) or 0.0
    ct = getattr(shape, "crop_top", 0.0) or 0.0
    cb = getattr(shape, "crop_bottom", 0.0) or 0.0
    if cl <= 0.002 and cr <= 0.002 and ct <= 0.002 and cb <= 0.002:
        return blob
    try:
        with Image.open(BytesIO(blob)) as im:
            iw, ih = im.size
            box = (
                int(max(0.0, cl) * iw),
                int(max(0.0, ct) * ih),
                int(min(1.0, 1.0 - cr) * iw),
                int(min(1.0, 1.0 - cb) * ih),
            )
            if box[2] > box[0] + 2 and box[3] > box[1] + 2:
                cropped = im.crop(box)
                out = BytesIO()
                cropped.save(out, format="PNG")
                return out.getvalue()
    except Exception:
        pass
    return blob
