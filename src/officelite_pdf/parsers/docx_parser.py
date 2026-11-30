"""WordprocessingML (`.docx`) paginated layout parser -> `PageIR` stream."""

from __future__ import annotations

from io import BytesIO
from typing import BinaryIO, Iterator, Optional
import zipfile

from docx import Document
from docx.enum.text import WD_ALIGN_PARAGRAPH
from lxml import etree
from PIL import Image

from ..ir import (
    BLACK,
    DARK_GRAY,
    HEADER_FILL,
    LIGHT_BORDER,
    MID_GRAY,
    WHITE,
    ColorRGBA,
    DrawCommand,
    DrawImage,
    DrawLine,
    DrawRect,
    DrawTextBox,
    FontSpec,
    HAlign,
    PageIR,
    TextParagraph,
    TextSpan,
)
from ..ooxml_utils import (
    DEFAULT_OFFICE_THEME,
    NS,
    MeasureFunc,
    classify_font_role,
    default_heuristic_measure,
    emu_to_pt,
    extract_theme_colors_from_xml,
    measure_paragraph_height,
    twips_to_pt,
)

W_NS = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"
R_NS = "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}"
WP_NS = "{http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing}"
A_NS = "{http://schemas.openxmlformats.org/drawingml/2006/main}"

HEADING_STYLES: dict[str, tuple[float, bool, float, float, ColorRGBA]] = {
    "title": (22.0, True, 6.0, 10.0, ColorRGBA.from_hex("0F172A")),
    "subtitle": (13.5, False, 0.0, 12.0, ColorRGBA.from_hex("475569")),
    "heading 1": (16.5, True, 14.0, 6.0, ColorRGBA.from_hex("0F172A")),
    "heading 2": (13.5, True, 11.0, 4.5, ColorRGBA.from_hex("1E293B")),
    "heading 3": (11.5, True, 8.0, 3.5, ColorRGBA.from_hex("334155")),
    "heading 4": (10.5, True, 6.0, 2.5, ColorRGBA.from_hex("334155")),
    "見出し 1": (16.5, True, 14.0, 6.0, ColorRGBA.from_hex("0F172A")),
    "見出し 2": (13.5, True, 11.0, 4.5, ColorRGBA.from_hex("1E293B")),
    "見出し 3": (11.5, True, 8.0, 3.5, ColorRGBA.from_hex("334155")),
    "表題": (22.0, True, 6.0, 10.0, ColorRGBA.from_hex("0F172A")),
}

HIGHLIGHT_MAP: dict[str, ColorRGBA] = {
    "yellow": ColorRGBA.from_hex("FEF08A"),
    "green": ColorRGBA.from_hex("BBF7D0"),
    "cyan": ColorRGBA.from_hex("A5F3FC"),
    "magenta": ColorRGBA.from_hex("F5D0FE"),
    "lightGray": ColorRGBA.from_hex("E2E8F0"),
}


class _DocxPaginator:
    """Tracks cursor Y across pages and flushes completed `PageIR` objects."""

    def __init__(
        self,
        page_w: float,
        page_h: float,
        margin_top: float,
        margin_right: float,
        margin_bottom: float,
        margin_left: float,
        header_text: str = "",
        footer_text: str = "",
    ) -> None:
        self.page_w = page_w
        self.page_h = page_h
        self.margin_top = margin_top
        self.margin_right = margin_right
        self.margin_bottom = margin_bottom
        self.margin_left = margin_left
        self.header_text = header_text
        self.footer_text = footer_text

        self.content_w = max(72.0, page_w - margin_left - margin_right)
        self.bottom_limit = page_h - margin_bottom
        self.cur_y = margin_top
        self.page_num = 1
        self.cmds: list[DrawCommand] = []
        self.completed_pages: list[PageIR] = []

    def remaining_h(self) -> float:
        return max(0.0, self.bottom_limit - self.cur_y)

    def new_page(self) -> None:
        self._decorate_header_footer()
        self.completed_pages.append(
            PageIR(
                width_pt=self.page_w,
                height_pt=self.page_h,
                background=WHITE,
                commands=self.cmds,
                label=f"Page {self.page_num}",
            )
        )
        self.page_num += 1
        self.cmds = []
        self.cur_y = self.margin_top

    def finalize(self) -> list[PageIR]:
        if self.cmds or not self.completed_pages:
            self._decorate_header_footer()
            self.completed_pages.append(
                PageIR(
                    width_pt=self.page_w,
                    height_pt=self.page_h,
                    background=WHITE,
                    commands=self.cmds,
                    label=f"Page {self.page_num}",
                )
            )
            self.cmds = []
        return self.completed_pages

    def _decorate_header_footer(self) -> None:
        if self.header_text:
            self.cmds.append(
                DrawTextBox(
                    x=self.margin_left,
                    y=max(14.0, self.margin_top * 0.42),
                    width=self.content_w,
                    height=18.0,
                    paragraphs=[
                        TextParagraph(
                            spans=[TextSpan(text=self.header_text, font=FontSpec(size_pt=8.5, color=MID_GRAY))],
                            align="right",
                            space_after_pt=0.0,
                        )
                    ],
                    padding_left=0.0,
                    padding_right=0.0,
                )
            )
        footer_str = f"{self.footer_text}   {self.page_num}" if self.footer_text else str(self.page_num)
        self.cmds.append(
            DrawTextBox(
                x=self.margin_left,
                y=self.page_h - max(26.0, self.margin_bottom * 0.60),
                width=self.content_w,
                height=16.0,
                paragraphs=[
                    TextParagraph(
                        spans=[TextSpan(text=footer_str.strip(), font=FontSpec(size_pt=8.5, color=MID_GRAY))],
                        align="center",
                        space_after_pt=0.0,
                    )
                ],
            )
        )


def parse_docx_pages(
    source: str | bytes | BinaryIO,
    measure_fn: MeasureFunc = default_heuristic_measure,
) -> Iterator[PageIR]:
    """Stream paginated `.docx` pages as `PageIR` objects."""
    if isinstance(source, bytes):
        raw_bytes = source
    elif isinstance(source, str):
        with open(source, "rb") as fh:
            raw_bytes = fh.read()
    else:
        pos = source.tell()
        raw_bytes = source.read()
        source.seek(pos)

    theme = _read_docx_theme(raw_bytes)
    num_formats = _read_docx_numbering_formats(raw_bytes)
    doc = Document(BytesIO(raw_bytes))

    sec = doc.sections[0]
    page_w = sec.page_width.pt if sec.page_width else 595.28
    page_h = sec.page_height.pt if sec.page_height else 841.89
    m_top = sec.top_margin.pt if sec.top_margin else 56.7
    m_bottom = sec.bottom_margin.pt if sec.bottom_margin else 56.7
    m_left = sec.left_margin.pt if sec.left_margin else 56.7
    m_right = sec.right_margin.pt if sec.right_margin else 56.7

    hdr_txt = ""
    ftr_txt = ""
    try:
        if sec.header and not sec.header.is_linked_to_previous:
            hdr_txt = " ".join(p.text.strip() for p in sec.header.paragraphs if p.text.strip())
        elif sec.header:
            hdr_txt = " ".join(p.text.strip() for p in sec.header.paragraphs if p.text.strip())
        if sec.footer:
            ftr_txt = " ".join(p.text.strip() for p in sec.footer.paragraphs if p.text.strip())
    except Exception:
        pass

    paginator = _DocxPaginator(page_w, page_h, m_top, m_right, m_bottom, m_left, hdr_txt, ftr_txt)
    list_counters: dict[tuple[str, int], int] = {}

    body_children = list(doc.element.body)
    p_map = {p._p: p for p in doc.paragraphs}
    t_map = {t._tbl: t for t in doc.tables}

    for idx, child in enumerate(body_children):
        if child.tag == f"{W_NS}p" and child in p_map:
            p_obj = p_map[child]
            _layout_docx_paragraph(
                p_obj,
                doc=doc,
                paginator=paginator,
                theme=theme,
                num_formats=num_formats,
                list_counters=list_counters,
                measure_fn=measure_fn,
            )
            while paginator.completed_pages:
                yield paginator.completed_pages.pop(0)
        elif child.tag == f"{W_NS}tbl" and child in t_map:
            t_obj = t_map[child]
            _layout_docx_table(t_obj, doc=doc, paginator=paginator, theme=theme, measure_fn=measure_fn)
            while paginator.completed_pages:
                yield paginator.completed_pages.pop(0)

    for pg in paginator.finalize():
        yield pg


def _read_docx_theme(raw_bytes: bytes) -> dict[str, str]:
    try:
        with zipfile.ZipFile(BytesIO(raw_bytes), "r") as zf:
            if "word/theme/theme1.xml" in zf.namelist():
                return extract_theme_colors_from_xml(zf.read("word/theme/theme1.xml"))
    except Exception:
        pass
    return dict(DEFAULT_OFFICE_THEME)


def _read_docx_numbering_formats(raw_bytes: bytes) -> dict[tuple[str, int], str]:
    """Map `(numId, ilvl)` -> `'decimal' | 'bullet'` from `word/numbering.xml`."""
    mapping: dict[tuple[str, int], str] = {}
    try:
        with zipfile.ZipFile(BytesIO(raw_bytes), "r") as zf:
            if "word/numbering.xml" not in zf.namelist():
                return mapping
            root = etree.fromstring(zf.read("word/numbering.xml"))
            abs_fmt: dict[tuple[str, int], str] = {}
            for abs_num in root.findall(f"{W_NS}abstractNum"):
                aid = abs_num.get(f"{W_NS}abstractNumId", "")
                for lvl in abs_num.findall(f"{W_NS}lvl"):
                    ilvl = int(lvl.get(f"{W_NS}ilvl", "0"))
                    nf = lvl.find(f"{W_NS}numFmt")
                    abs_fmt[(aid, ilvl)] = nf.get(f"{W_NS}val", "bullet") if nf is not None else "bullet"
            for num in root.findall(f"{W_NS}num"):
                nid = num.get(f"{W_NS}numId", "")
                abs_ref = num.find(f"{W_NS}abstractNumId")
                if abs_ref is not None:
                    aid = abs_ref.get(f"{W_NS}val", "")
                    for lvl_i in range(9):
                        if (aid, lvl_i) in abs_fmt:
                            mapping[(nid, lvl_i)] = abs_fmt[(aid, lvl_i)]
    except Exception:
        pass
    return mapping


def _layout_docx_paragraph(
    p,
    doc,
    paginator: _DocxPaginator,
    theme: dict[str, str],
    num_formats: dict[tuple[str, int], str],
    list_counters: dict[tuple[str, int], int],
    measure_fn: MeasureFunc,
) -> None:
    p_el = p._p
    p_pr = p_el.find(f"{W_NS}pPr")

    # Explicit page break before paragraph
    if p.paragraph_format.page_break_before and paginator.cur_y > paginator.margin_top + 4.0:
        paginator.new_page()

    style_name = (p.style.name if p.style and p.style.name else "Normal").strip()
    style_low = style_name.lower()

    base_size = 10.5
    base_bold = False
    sp_before = 0.0
    sp_after = 4.5
    base_color = BLACK
    is_heading = False

    if style_low in HEADING_STYLES:
        base_size, base_bold, sp_before, sp_after, base_color = HEADING_STYLES[style_low]
        is_heading = True
    else:
        try:
            if p.style and p.style.font and p.style.font.size:
                base_size = p.style.font.size.pt
            if p.style and p.style.font and p.style.font.bold:
                base_bold = True
            if p.style and p.style.font and p.style.font.color and p.style.font.color.rgb:
                base_color = ColorRGBA.from_hex(str(p.style.font.color.rgb))
        except Exception:
            pass

    if p.paragraph_format.space_before is not None:
        sp_before = p.paragraph_format.space_before.pt
    if p.paragraph_format.space_after is not None:
        sp_after = p.paragraph_format.space_after.pt

    align: HAlign = "left"
    if p.alignment == WD_ALIGN_PARAGRAPH.CENTER:
        align = "center"
    elif p.alignment == WD_ALIGN_PARAGRAPH.RIGHT:
        align = "right"
    elif p.alignment in (WD_ALIGN_PARAGRAPH.JUSTIFY, WD_ALIGN_PARAGRAPH.DISTRIBUTE):
        align = "justify"

    indent_l = p.paragraph_format.left_indent.pt if p.paragraph_format.left_indent else 0.0
    indent_r = p.paragraph_format.right_indent.pt if p.paragraph_format.right_indent else 0.0
    first_ind = p.paragraph_format.first_line_indent.pt if p.paragraph_format.first_line_indent else 0.0

    # List numbering / bullet detection
    bullet_prefix: Optional[str] = None
    num_pr = p_pr.find(f"{W_NS}numPr") if p_pr is not None else None
    if num_pr is not None:
        ilvl_el = num_pr.find(f"{W_NS}ilvl")
        nid_el = num_pr.find(f"{W_NS}numId")
        ilvl = int(ilvl_el.get(f"{W_NS}val", "0")) if ilvl_el is not None else 0
        nid = nid_el.get(f"{W_NS}val", "0") if nid_el is not None else "0"
        if nid != "0":
            indent_l = max(indent_l, 14.0 + ilvl * 14.0)
            first_ind = 0.0
            fmt = num_formats.get((nid, ilvl), "decimal" if "number" in style_low else "bullet")
            if fmt in ("decimal", "upperRoman", "lowerLetter"):
                list_counters[(nid, ilvl)] = list_counters.get((nid, ilvl), 0) + 1
                bullet_prefix = f"{list_counters[(nid, ilvl)]}."
            else:
                bullet_prefix = "•" if ilvl == 0 else "◦"
    elif "list bullet" in style_low or "箇条書き" in style_low:
        indent_l = max(indent_l, 14.0)
        bullet_prefix = "•"
    elif "list number" in style_low or "段落番号" in style_low:
        indent_l = max(indent_l, 14.0)
        list_counters[("style", 0)] = list_counters.get(("style", 0), 0) + 1
        bullet_prefix = f"{list_counters[('style', 0)]}."

    # Paragraph shading & borders (callout / quote blocks)
    para_bg = _extract_w_shd(p_pr, theme)
    left_bar_col: Optional[ColorRGBA] = None
    bottom_rule_col: Optional[ColorRGBA] = None
    if p_pr is not None:
        p_bdr = p_pr.find(f"{W_NS}pBdr")
        if p_bdr is not None:
            l_bdr = p_bdr.find(f"{W_NS}left")
            if l_bdr is not None and l_bdr.get(f"{W_NS}val") not in (None, "none", "nil"):
                left_bar_col = _parse_w_color_attr(l_bdr.get(f"{W_NS}color"), theme) or ColorRGBA.from_hex("2563EB")
                indent_l = max(indent_l, 10.0)
            b_bdr = p_bdr.find(f"{W_NS}bottom")
            if b_bdr is not None and b_bdr.get(f"{W_NS}val") not in (None, "none", "nil"):
                bottom_rule_col = _parse_w_color_attr(b_bdr.get(f"{W_NS}color"), theme) or LIGHT_BORDER
    if "quote" in style_low and left_bar_col is None:
        left_bar_col = ColorRGBA.from_hex("64748B")
        indent_l = max(indent_l, 12.0)

    # Extract spans and inline images
    spans: list[TextSpan] = []
    inline_images: list[tuple[bytes, float, float]] = []
    explicit_page_break = False

    for child in p_el:
        if child.tag == f"{W_NS}r":
            pb = _collect_docx_run(child, doc, base_size, base_bold, base_color, theme, spans, inline_images)
            if pb:
                explicit_page_break = True
        elif child.tag == f"{W_NS}hyperlink":
            link_col = ColorRGBA.from_hex(theme.get("hlink", "0563C1"))
            for r_el in child.findall(f"{W_NS}r"):
                _collect_docx_run(r_el, doc, base_size, base_bold, link_col, theme, spans, inline_images, force_underline=True)

    # Render any images attached to this paragraph
    for img_bytes, iw_pt, ih_pt in inline_images:
        max_w = paginator.content_w
        if iw_pt > max_w and iw_pt > 0:
            ratio = max_w / iw_pt
            iw_pt *= ratio
            ih_pt *= ratio
        max_h = (paginator.bottom_limit - paginator.margin_top) * 0.85
        if ih_pt > max_h and ih_pt > 0:
            ratio = max_h / ih_pt
            iw_pt *= ratio
            ih_pt *= ratio
        if paginator.remaining_h() < ih_pt + 8.0 and paginator.cur_y > paginator.margin_top + 4.0:
            paginator.new_page()
        ix = paginator.margin_left + (paginator.content_w - iw_pt) * 0.5 if align == "center" else paginator.margin_left
        paginator.cmds.append(DrawImage(x=ix, y=paginator.cur_y + 3.0, width=iw_pt, height=ih_pt, image_bytes=img_bytes))
        paginator.cur_y += ih_pt + 8.0

    # Empty spacing paragraph
    if not spans and not inline_images:
        if explicit_page_break:
            paginator.new_page()
        else:
            paginator.cur_y += max(6.0, base_size * 0.7)
        return

    if spans:
        pad_box = 6.0 if para_bg is not None else 0.0
        para_ir = TextParagraph(
            spans=spans,
            align=align,
            line_height_mult=1.34,
            space_before_pt=0.0,
            space_after_pt=0.0,
            indent_left_pt=indent_l,
            indent_right_pt=indent_r,
            first_line_indent_pt=first_ind,
            bullet_prefix=bullet_prefix,
        )
        text_h, wrapped_lines = measure_paragraph_height(para_ir, paginator.content_w - pad_box * 2.0, measure_fn=measure_fn)
        block_h = text_h + pad_box * 2.0
        needed_with_keep = block_h + (36.0 if is_heading else 0.0)

        if paginator.cur_y > paginator.margin_top + 4.0 and paginator.remaining_h() < sp_before + needed_with_keep:
            if block_h <= (paginator.bottom_limit - paginator.margin_top) or is_heading:
                paginator.new_page()
                sp_before = 0.0

        paginator.cur_y += sp_before

        # If a single paragraph is multi-line and taller than remaining height, split lines across pages cleanly
        if block_h > paginator.remaining_h() and len(wrapped_lines) > 1 and para_bg is None:
            for l_idx, ln_spans in enumerate(wrapped_lines):
                max_sz = max((s.font.size_pt for s in ln_spans), default=base_size)
                lh = max_sz * 1.34
                if paginator.remaining_h() < lh and paginator.cur_y > paginator.margin_top + 4.0:
                    paginator.new_page()
                sub_para = TextParagraph(
                    spans=ln_spans,
                    align=align,
                    line_height_mult=1.34,
                    space_before_pt=0.0,
                    space_after_pt=0.0,
                    indent_left_pt=indent_l,
                    indent_right_pt=indent_r,
                    first_line_indent_pt=first_ind if l_idx == 0 else 0.0,
                    bullet_prefix=bullet_prefix if l_idx == 0 else None,
                )
                paginator.cmds.append(
                    DrawTextBox(
                        x=paginator.margin_left,
                        y=paginator.cur_y,
                        width=paginator.content_w,
                        height=lh + 2.0,
                        paragraphs=[sub_para],
                        padding_top=0.0,
                        padding_bottom=0.0,
                        padding_left=0.0,
                        padding_right=0.0,
                    )
                )
                paginator.cur_y += lh
            paginator.cur_y += sp_after
        else:
            if para_bg is not None:
                paginator.cmds.append(
                    DrawRect(
                        x=paginator.margin_left,
                        y=paginator.cur_y,
                        width=paginator.content_w,
                        height=block_h,
                        fill=para_bg,
                        corner_radius=3.0,
                    )
                )
            if left_bar_col is not None:
                paginator.cmds.append(
                    DrawRect(
                        x=paginator.margin_left,
                        y=paginator.cur_y,
                        width=3.0,
                        height=block_h,
                        fill=left_bar_col,
                    )
                )
            paginator.cmds.append(
                DrawTextBox(
                    x=paginator.margin_left,
                    y=paginator.cur_y,
                    width=paginator.content_w,
                    height=block_h + 2.0,
                    paragraphs=[para_ir],
                    padding_top=pad_box,
                    padding_bottom=pad_box,
                    padding_left=pad_box,
                    padding_right=pad_box,
                )
            )
            paginator.cur_y += block_h
            if bottom_rule_col is not None or style_low in ("heading 1", "見出し 1"):
                rule_col = bottom_rule_col or ColorRGBA.from_hex("CBD5E1")
                paginator.cmds.append(
                    DrawLine(
                        x1=paginator.margin_left,
                        y1=paginator.cur_y + 2.0,
                        x2=paginator.margin_left + paginator.content_w,
                        y2=paginator.cur_y + 2.0,
                        color=rule_col,
                        width=0.9,
                    )
                )
                paginator.cur_y += 4.0
            paginator.cur_y += sp_after

    if explicit_page_break:
        paginator.new_page()


def _collect_docx_run(
    r_el: etree._Element,
    doc,
    base_size: float,
    base_bold: bool,
    base_color: ColorRGBA,
    theme: dict[str, str],
    spans: list[TextSpan],
    inline_images: list[tuple[bytes, float, float]],
    force_underline: bool = False,
) -> bool:
    has_page_break = False
    r_pr = r_el.find(f"{W_NS}rPr")

    sz = base_size
    bold = base_bold
    italic = False
    underline = force_underline
    strike = False
    color = base_color
    fam: Optional[str] = None
    highlight: Optional[ColorRGBA] = None

    if r_pr is not None:
        sz_el = r_pr.find(f"{W_NS}sz")
        if sz_el is not None and sz_el.get(f"{W_NS}val"):
            try:
                sz = float(sz_el.get(f"{W_NS}val", "21")) / 2.0
            except Exception:
                pass
        b_el = r_pr.find(f"{W_NS}b")
        if b_el is not None:
            bold = b_el.get(f"{W_NS}val", "true") not in ("false", "0")
        i_el = r_pr.find(f"{W_NS}i")
        if i_el is not None:
            italic = i_el.get(f"{W_NS}val", "true") not in ("false", "0")
        u_el = r_pr.find(f"{W_NS}u")
        if u_el is not None and u_el.get(f"{W_NS}val") not in ("none", "false", "0"):
            underline = True
        st_el = r_pr.find(f"{W_NS}strike")
        if st_el is not None and st_el.get(f"{W_NS}val", "true") not in ("false", "0"):
            strike = True
        col_el = r_pr.find(f"{W_NS}color")
        if col_el is not None:
            c_parsed = _parse_w_color_attr(col_el.get(f"{W_NS}val"), theme, col_el.get(f"{W_NS}themeColor"))
            if c_parsed is not None:
                color = c_parsed
        rf_el = r_pr.find(f"{W_NS}rFonts")
        if rf_el is not None:
            fam = rf_el.get(f"{W_NS}eastAsia") or rf_el.get(f"{W_NS}ascii")
        hl_el = r_pr.find(f"{W_NS}highlight")
        if hl_el is not None and hl_el.get(f"{W_NS}val"):
            highlight = HIGHLIGHT_MAP.get(hl_el.get(f"{W_NS}val", ""))

    font_spec = FontSpec(
        role=classify_font_role(fam),
        size_pt=sz,
        bold=bold,
        italic=italic,
        underline=underline,
        strike=strike,
        color=color,
        family_hint=fam,
    )

    text_chunks: list[str] = []
    for sub in r_el:
        if sub.tag == f"{W_NS}t" and sub.text:
            text_chunks.append(sub.text)
        elif sub.tag == f"{W_NS}tab":
            text_chunks.append("    ")
        elif sub.tag == f"{W_NS}br":
            if sub.get(f"{W_NS}type") == "page":
                has_page_break = True
            else:
                text_chunks.append("\n")
        elif sub.tag == f"{W_NS}drawing":
            blip = sub.find(f".//{A_NS}blip")
            ext = sub.find(f".//{WP_NS}extent")
            if blip is not None:
                rid = blip.get(f"{R_NS}embed")
                if rid and rid in doc.part.related_parts:
                    img_part = doc.part.related_parts[rid]
                    blob = img_part.blob
                    if ext is not None and ext.get("cx") and ext.get("cy"):
                        iw = emu_to_pt(int(ext.get("cx", "0")))
                        ih = emu_to_pt(int(ext.get("cy", "0")))
                    else:
                        try:
                            with Image.open(BytesIO(blob)) as im:
                                iw, ih = im.size[0] * 0.75, im.size[1] * 0.75
                        except Exception:
                            iw, ih = 200.0, 140.0
                    inline_images.append((blob, iw, ih))

    if text_chunks:
        spans.append(TextSpan(text="".join(text_chunks), font=font_spec, highlight=highlight))

    return has_page_break


def _layout_docx_table(table, doc, paginator: _DocxPaginator, theme: dict[str, str], measure_fn: MeasureFunc) -> None:
    tbl_el = table._tbl
    grid_cols = tbl_el.findall(f"{W_NS}tblGrid/{W_NS}gridCol")
    if grid_cols:
        raw_widths = [max(24.0, twips_to_pt(int(gc.get(f"{W_NS}w", "1440")))) for gc in grid_cols]
    else:
        n_cols = max((len(r.cells) for r in table.rows), default=1)
        raw_widths = [paginator.content_w / max(1, n_cols)] * max(1, n_cols)

    total_w = sum(raw_widths) or 1.0
    scale = paginator.content_w / total_w
    col_widths = [w * scale for w in raw_widths]
    n_cols = len(col_widths)

    # Parse XML rows directly to handle gridSpan & vMerge accurately without python-docx cell duplication quirks
    tr_elements = tbl_el.findall(f"{W_NS}tr")
    if not tr_elements:
        return

    parsed_rows = []
    for r_idx, tr in enumerate(tr_elements):
        tr_pr = tr.find(f"{W_NS}trPr")
        is_header = tr_pr is not None and tr_pr.find(f"{W_NS}tblHeader") is not None
        min_rh = 18.0
        if tr_pr is not None:
            tr_h = tr_pr.find(f"{W_NS}trHeight")
            if tr_h is not None and tr_h.get(f"{W_NS}val"):
                min_rh = max(min_rh, twips_to_pt(int(tr_h.get(f"{W_NS}val", "360"))))

        cells_data = []
        col_cursor = 0
        for tc in tr.findall(f"{W_NS}tc"):
            if col_cursor >= n_cols:
                break
            tc_pr = tc.find(f"{W_NS}tcPr")
            gspan = 1
            vmerge: Optional[str] = None
            cell_bg: Optional[ColorRGBA] = None
            if tc_pr is not None:
                gs_el = tc_pr.find(f"{W_NS}gridSpan")
                if gs_el is not None and gs_el.get(f"{W_NS}val"):
                    gspan = max(1, int(gs_el.get(f"{W_NS}val", "1")))
                vm_el = tc_pr.find(f"{W_NS}vMerge")
                if vm_el is not None:
                    vmerge = vm_el.get(f"{W_NS}val", "continue")
                cell_bg = _extract_w_shd(tc_pr, theme)

            gspan = min(gspan, n_cols - col_cursor)
            cw = sum(col_widths[col_cursor : col_cursor + gspan])

            if cell_bg is None and (is_header or r_idx == 0):
                cell_bg = HEADER_FILL

            fg_default = WHITE if (cell_bg is not None and (0.2126 * cell_bg.r + 0.7152 * cell_bg.g + 0.0722 * cell_bg.b) < 0.42) else BLACK

            cell_paras: list[TextParagraph] = []
            for p_el in tc.findall(f"{W_NS}p"):
                p_spans: list[TextSpan] = []
                p_imgs: list[tuple[bytes, float, float]] = []
                for r_el in p_el.findall(f"{W_NS}r"):
                    _collect_docx_run(
                        r_el,
                        doc,
                        base_size=9.5,
                        base_bold=(is_header or r_idx == 0),
                        base_color=fg_default,
                        theme=theme,
                        spans=p_spans,
                        inline_images=p_imgs,
                    )
                p_align: HAlign = "left"
                p_pr = p_el.find(f"{W_NS}pPr")
                if p_pr is not None:
                    jc = p_pr.find(f"{W_NS}jc")
                    if jc is not None:
                        jv = jc.get(f"{W_NS}val", "")
                        if jv == "center":
                            p_align = "center"
                        elif jv in ("right", "end"):
                            p_align = "right"
                if p_spans:
                    cell_paras.append(
                        TextParagraph(
                            spans=p_spans,
                            align=p_align,
                            line_height_mult=1.25,
                            space_before_pt=0.0,
                            space_after_pt=2.0,
                        )
                    )

            req_h = 10.0
            for cp in cell_paras:
                ph, _ = measure_paragraph_height(cp, max(12.0, cw - 10.0), measure_fn=measure_fn)
                req_h += ph
            min_rh = max(min_rh, req_h)

            cells_data.append(
                {
                    "col_idx": col_cursor,
                    "span": gspan,
                    "width": cw,
                    "vmerge": vmerge,
                    "bg": cell_bg,
                    "paras": cell_paras,
                }
            )
            col_cursor += gspan

        parsed_rows.append({"is_header": is_header or r_idx == 0, "height": min_rh, "cells": cells_data})

    paginator.cur_y += 4.0
    header_row = parsed_rows[0] if parsed_rows and parsed_rows[0]["is_header"] else None

    for r_idx, row in enumerate(parsed_rows):
        rh = row["height"]
        if paginator.remaining_h() < rh + 4.0 and paginator.cur_y > paginator.margin_top + 4.0:
            paginator.new_page()
            if header_row is not None and r_idx > 0:
                _draw_docx_table_row(header_row, col_widths, paginator)

        _draw_docx_table_row(row, col_widths, paginator)

    paginator.cur_y += 8.0


def _draw_docx_table_row(row: dict, col_widths: list[float], paginator: _DocxPaginator) -> None:
    rh = row["height"]
    y = paginator.cur_y
    col_x = [paginator.margin_left]
    for cw in col_widths:
        col_x.append(col_x[-1] + cw)

    for cell in row["cells"]:
        if cell["vmerge"] == "continue":
            # Draw left/right vertical borders for continued merged cell
            cx = col_x[cell["col_idx"]]
            cw = cell["width"]
            paginator.cmds.append(DrawLine(x1=cx, y1=y, x2=cx, y2=y + rh, color=LIGHT_BORDER, width=0.6))
            paginator.cmds.append(DrawLine(x1=cx + cw, y1=y, x2=cx + cw, y2=y + rh, color=LIGHT_BORDER, width=0.6))
            paginator.cmds.append(DrawLine(x1=cx, y1=y + rh, x2=cx + cw, y2=y + rh, color=LIGHT_BORDER, width=0.6))
            continue

        cx = col_x[cell["col_idx"]]
        cw = cell["width"]
        paginator.cmds.append(
            DrawRect(
                x=cx,
                y=y,
                width=cw,
                height=rh,
                fill=cell["bg"] or WHITE,
                stroke=LIGHT_BORDER,
                stroke_width=0.6,
            )
        )
        if cell["paras"]:
            paginator.cmds.append(
                DrawTextBox(
                    x=cx,
                    y=y,
                    width=cw,
                    height=rh,
                    paragraphs=cell["paras"],
                    valign="middle",
                    padding_top=3.5,
                    padding_bottom=3.5,
                    padding_left=4.5,
                    padding_right=4.5,
                )
            )
    paginator.cur_y += rh


def _extract_w_shd(parent_el: Optional[etree._Element], theme: dict[str, str]) -> Optional[ColorRGBA]:
    if parent_el is None:
        return None
    shd = parent_el.find(f"{W_NS}shd")
    if shd is None:
        return None
    fill_val = shd.get(f"{W_NS}fill")
    theme_fill = shd.get(f"{W_NS}themeFill")
    return _parse_w_color_attr(fill_val, theme, theme_fill)


def _parse_w_color_attr(val: Optional[str], theme: dict[str, str], theme_key: Optional[str] = None) -> Optional[ColorRGBA]:
    if val and val.lower() not in ("auto", "none", "ffffff00") and len(val) == 6:
        return ColorRGBA.from_hex(val)
    if theme_key:
        tk_map = {
            "dark1": "dk1",
            "light1": "lt1",
            "dark2": "dk2",
            "light2": "lt2",
            "accent1": "accent1",
            "accent2": "accent2",
            "accent3": "accent3",
            "accent4": "accent4",
            "accent5": "accent5",
            "accent6": "accent6",
        }
        mapped = tk_map.get(theme_key, theme_key)
        if mapped in theme:
            return ColorRGBA.from_hex(theme[mapped])
    return None
