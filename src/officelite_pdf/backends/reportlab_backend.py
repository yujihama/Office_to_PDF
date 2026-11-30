"""Zero-system-dependency fallback PDF backend built on `ReportLab`.

Works out-of-the-box via pure `pip` wheels on Linux, macOS, and Windows (~43 MB RSS),
supporting Japanese via built-in PDF CIDFonts (`HeiseiKakuGo-W5`, `HeiseiMin-W3`) or
any custom `.ttf` font registered via `FontRegistry`.
"""

from __future__ import annotations

from io import BytesIO
import os
import threading
from typing import BinaryIO, Iterable, Optional

from PIL import Image
from reportlab.lib.utils import ImageReader
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.cidfonts import UnicodeCIDFont
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.pdfgen import canvas as rl_canvas

from ..ir import (
    ColorRGBA,
    DrawChart,
    DrawCommand,
    DrawEllipse,
    DrawImage,
    DrawLine,
    DrawPolygon,
    DrawRect,
    DrawTextBox,
    FontRole,
    FontSpec,
    PageIR,
)
from ..ooxml_utils import default_heuristic_measure, wrap_paragraph_runs
from .base import PDFRendererBackend, decompose_chart_to_primitives


class _RLFontRegistry:
    _lock = threading.Lock()
    _ready = False
    sans_regular = "HeiseiKakuGo-W5"
    serif_regular = "HeiseiMin-W3"
    custom_ttf: Optional[str] = None

    @classmethod
    def ensure_ready(cls, custom_ttf_path: Optional[str] = None) -> None:
        with cls._lock:
            if not cls._ready:
                pdfmetrics.registerFont(UnicodeCIDFont("HeiseiKakuGo-W5"))
                pdfmetrics.registerFont(UnicodeCIDFont("HeiseiMin-W3"))
                cls._ready = True
            if custom_ttf_path and os.path.isfile(custom_ttf_path) and cls.custom_ttf is None:
                try:
                    pdfmetrics.registerFont(TTFont("OfficeLiteCustomTTF", custom_ttf_path))
                    cls.custom_ttf = "OfficeLiteCustomTTF"
                except Exception:
                    pass

    @classmethod
    def resolve_font_name(cls, font: FontSpec) -> str:
        if cls.custom_ttf:
            return cls.custom_ttf
        if font.role == "serif":
            return cls.serif_regular
        return cls.sans_regular


class ReportLabBackend(PDFRendererBackend):
    """Portable pure-wheel `ReportLab` streaming PDF renderer."""

    name = "reportlab"

    def __init__(self, custom_ttf_path: Optional[str] = None) -> None:
        _RLFontRegistry.ensure_ready(custom_ttf_path)

    def measure_text(self, text: str, font: FontSpec) -> float:
        if not text:
            return 0.0
        fname = _RLFontRegistry.resolve_font_name(font)
        try:
            w = float(pdfmetrics.stringWidth(text, fname, max(1.0, font.size_pt)))
            return w * (1.03 if font.bold else 1.0)
        except Exception:
            return default_heuristic_measure(text, font)

    def render_pages(self, pages: Iterable[PageIR], output: BinaryIO, max_image_px: int = 1600) -> int:
        c = rl_canvas.Canvas(output, pageCompression=1)
        count = 0

        for page in pages:
            w_pt = max(36.0, float(page.width_pt))
            h_pt = max(36.0, float(page.height_pt))
            c.setPageSize((w_pt, h_pt))

            # Page background
            bg = page.background
            c.saveState()
            self._set_fill(c, bg)
            c.rect(0.0, 0.0, w_pt, h_pt, stroke=0, fill=1)
            c.restoreState()

            for cmd in page.commands:
                self._render_command(c, cmd, page_h=h_pt, max_image_px=max_image_px)

            c.showPage()
            count += 1

        if count == 0:
            c.setPageSize((595.28, 841.89))
            c.showPage()
            count = 1

        c.save()
        return count

    def _set_fill(self, c: rl_canvas.Canvas, col: ColorRGBA) -> None:
        c.setFillColorRGB(col.r, col.g, col.b, alpha=col.a)

    def _set_stroke(self, c: rl_canvas.Canvas, col: ColorRGBA) -> None:
        c.setStrokeColorRGB(col.r, col.g, col.b, alpha=col.a)

    def _set_dash(self, c: rl_canvas.Canvas, dash: str, width: float) -> None:
        if dash == "dashed":
            c.setDash([max(3.0, width * 3.5), max(2.0, width * 2.2)])
        elif dash == "dotted":
            c.setDash([max(1.0, width * 1.1), max(1.5, width * 1.8)])
        else:
            c.setDash([])

    def _render_command(self, c: rl_canvas.Canvas, cmd: DrawCommand, page_h: float, max_image_px: int) -> None:
        if isinstance(cmd, DrawRect):
            if cmd.width <= 0 or cmd.height <= 0:
                return
            c.saveState()
            has_fill = 1 if cmd.fill is not None else 0
            has_stroke = 1 if (cmd.stroke is not None and cmd.stroke_width > 0) else 0
            if cmd.fill is not None:
                self._set_fill(c, cmd.fill)
            if has_stroke and cmd.stroke is not None:
                self._set_stroke(c, cmd.stroke)
                c.setLineWidth(cmd.stroke_width)
                self._set_dash(c, cmd.dash, cmd.stroke_width)
            by = page_h - (cmd.y + cmd.height)
            if cmd.corner_radius > 0.1:
                c.roundRect(cmd.x, by, cmd.width, cmd.height, min(cmd.corner_radius, cmd.width * 0.5, cmd.height * 0.5), stroke=has_stroke, fill=has_fill)
            else:
                c.rect(cmd.x, by, cmd.width, cmd.height, stroke=has_stroke, fill=has_fill)
            c.restoreState()

        elif isinstance(cmd, DrawLine):
            c.saveState()
            self._set_stroke(c, cmd.color)
            c.setLineWidth(cmd.width)
            self._set_dash(c, cmd.dash, cmd.width)
            c.line(cmd.x1, page_h - cmd.y1, cmd.x2, page_h - cmd.y2)
            c.restoreState()

        elif isinstance(cmd, DrawEllipse):
            if cmd.rx <= 0 or cmd.ry <= 0:
                return
            c.saveState()
            has_fill = 1 if cmd.fill is not None else 0
            has_stroke = 1 if (cmd.stroke is not None and cmd.stroke_width > 0) else 0
            if cmd.fill is not None:
                self._set_fill(c, cmd.fill)
            if has_stroke and cmd.stroke is not None:
                self._set_stroke(c, cmd.stroke)
                c.setLineWidth(cmd.stroke_width)
            c.ellipse(cmd.cx - cmd.rx, page_h - (cmd.cy + cmd.ry), cmd.cx + cmd.rx, page_h - (cmd.cy - cmd.ry), stroke=has_stroke, fill=has_fill)
            c.restoreState()

        elif isinstance(cmd, DrawPolygon):
            if len(cmd.points) < 2:
                return
            c.saveState()
            p = c.beginPath()
            p.moveTo(cmd.points[0][0], page_h - cmd.points[0][1])
            for px, py in cmd.points[1:]:
                p.lineTo(px, page_h - py)
            if cmd.closed:
                p.close()
            has_fill = 1 if cmd.fill is not None else 0
            has_stroke = 1 if (cmd.stroke is not None and cmd.stroke_width > 0) else 0
            if cmd.fill is not None:
                self._set_fill(c, cmd.fill)
            if has_stroke and cmd.stroke is not None:
                self._set_stroke(c, cmd.stroke)
                c.setLineWidth(cmd.stroke_width)
            c.drawPath(p, stroke=has_stroke, fill=has_fill)
            c.restoreState()

        elif isinstance(cmd, DrawTextBox):
            self._draw_textbox(c, cmd, page_h=page_h)

        elif isinstance(cmd, DrawImage):
            self._draw_image(c, cmd, page_h=page_h, max_image_px=max_image_px)

        elif isinstance(cmd, DrawChart):
            for sub in decompose_chart_to_primitives(cmd):
                self._render_command(c, sub, page_h=page_h, max_image_px=max_image_px)

    def _draw_textbox(self, c: rl_canvas.Canvas, box: DrawTextBox, page_h: float) -> None:
        inner_w = box.width - box.padding_left - box.padding_right
        inner_h = box.height - box.padding_top - box.padding_bottom
        if inner_w <= 2.0 or inner_h <= 2.0 or not box.paragraphs:
            return

        scale = 1.0
        blocks = self._compute_blocks(box.paragraphs, inner_w, scale=1.0)
        total_h = sum(b[0] for b in blocks)
        if box.shrink_to_fit and total_h > inner_h and inner_h > 8.0:
            for cand in (0.90, 0.82, 0.74, 0.66, 0.58):
                scale = cand
                blocks = self._compute_blocks(box.paragraphs, inner_w, scale=scale)
                total_h = sum(b[0] for b in blocks)
                if total_h <= inner_h:
                    break

        start_y = box.y + box.padding_top
        if box.valign == "middle" and total_h < inner_h:
            start_y += (inner_h - total_h) * 0.5
        elif box.valign == "bottom" and total_h < inner_h:
            start_y += inner_h - total_h

        c.saveState()
        if box.clip:
            clip_p = c.beginPath()
            clip_p.rect(box.x, page_h - (box.y + box.height), box.width, box.height)
            c.clipPath(clip_p, stroke=0, fill=0)

        cur_y = start_y
        base_x = box.x + box.padding_left

        for _, para, wrapped_lines in blocks:
            cur_y += para.space_before_pt * scale
            bullet_w = 0.0
            if para.bullet_prefix:
                b_font = wrapped_lines[0][0].font if wrapped_lines and wrapped_lines[0] else FontSpec(size_pt=10.5 * scale)
                bullet_w = self.measure_text(para.bullet_prefix + " ", b_font)

            for l_idx, line_spans in enumerate(wrapped_lines):
                max_sz = max((sp.font.size_pt for sp in line_spans), default=10.5 * scale)
                lh = max_sz * para.line_height_mult
                baseline_top = cur_y + max_sz * 0.84
                rl_y = page_h - baseline_top

                line_indent = para.indent_left_pt + (para.first_line_indent_pt if l_idx == 0 else 0.0)
                line_w = sum(self.measure_text(sp.text, sp.font) for sp in line_spans)
                avail_line_w = max(4.0, inner_w - line_indent - para.indent_right_pt - bullet_w)

                if para.align == "center":
                    pen_x = base_x + line_indent + bullet_w + max(0.0, (avail_line_w - line_w) * 0.5)
                elif para.align == "right":
                    pen_x = base_x + line_indent + bullet_w + max(0.0, avail_line_w - line_w)
                else:
                    pen_x = base_x + line_indent + bullet_w

                if l_idx == 0 and para.bullet_prefix:
                    bf = line_spans[0].font
                    c.setFont(_RLFontRegistry.resolve_font_name(bf), max(1.0, bf.size_pt))
                    self._set_fill(c, bf.color)
                    c.drawString(pen_x - bullet_w, rl_y, para.bullet_prefix)

                for sp in line_spans:
                    if not sp.text:
                        continue
                    adv = self.measure_text(sp.text, sp.font)
                    if sp.highlight is not None:
                        self._set_fill(c, sp.highlight)
                        c.rect(pen_x, rl_y - sp.font.size_pt * 0.2, adv, sp.font.size_pt * 1.05, stroke=0, fill=1)

                    fname = _RLFontRegistry.resolve_font_name(sp.font)
                    c.setFont(fname, max(1.0, sp.font.size_pt))
                    self._set_fill(c, sp.font.color)
                    if sp.font.bold and fname.startswith("Heisei"):
                        # Subtle faux-bold stroke for non-weighted CIDFont
                        c.saveState()
                        self._set_stroke(c, sp.font.color)
                        c.setLineWidth(sp.font.size_pt * 0.03)
                        t_obj = c.beginText(pen_x, rl_y)
                        t_obj.setFont(fname, max(1.0, sp.font.size_pt))
                        t_obj.setTextRenderMode(2)
                        t_obj.textOut(sp.text)
                        c.drawText(t_obj)
                        c.restoreState()
                    else:
                        c.drawString(pen_x, rl_y, sp.text)

                    if sp.font.underline:
                        self._set_stroke(c, sp.font.color)
                        c.setLineWidth(max(0.5, sp.font.size_pt * 0.06))
                        c.line(pen_x, rl_y - sp.font.size_pt * 0.12, pen_x + adv, rl_y - sp.font.size_pt * 0.12)

                    pen_x += adv
                cur_y += lh
            cur_y += para.space_after_pt * scale

        c.restoreState()

    def _compute_blocks(self, paragraphs, inner_w: float, scale: float):
        blocks = []
        for para in paragraphs:
            lines = wrap_paragraph_runs(para, inner_w, measure_fn=self.measure_text, font_scale=scale)
            h = para.space_before_pt * scale + para.space_after_pt * scale
            for ln in lines:
                max_sz = max((sp.font.size_pt for sp in ln), default=10.5 * scale)
                h += max_sz * para.line_height_mult
            blocks.append((h, para, lines))
        return blocks

    def _draw_image(self, c: rl_canvas.Canvas, cmd: DrawImage, page_h: float, max_image_px: int) -> None:
        if cmd.width <= 1.0 or cmd.height <= 1.0 or not cmd.image_bytes:
            return
        try:
            with Image.open(BytesIO(cmd.image_bytes)) as im:
                iw, ih = im.size
                if max(iw, ih) > max_image_px:
                    ratio = max_image_px / float(max(iw, ih))
                    im = im.resize((max(1, int(iw * ratio)), max(1, int(ih * ratio))), Image.Resampling.BILINEAR)
                    iw, ih = im.size
                draw_x, draw_y, draw_w, draw_h = cmd.x, cmd.y, cmd.width, cmd.height
                if cmd.preserve_aspect:
                    scale = min(cmd.width / iw, cmd.height / ih)
                    draw_w = iw * scale
                    draw_h = ih * scale
                    draw_x = cmd.x + (cmd.width - draw_w) * 0.5
                    draw_y = cmd.y + (cmd.height - draw_h) * 0.5
                buf = BytesIO()
                im.convert("RGBA").save(buf, format="PNG")
                buf.seek(0)
                c.drawImage(ImageReader(buf), draw_x, page_h - (draw_y + draw_h), width=draw_w, height=draw_h, mask="auto")
        except Exception:
            pass
