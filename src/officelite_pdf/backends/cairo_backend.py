"""Ultra-fast, low-memory vector PDF backend built on `pycairo` (`cairo.PDFSurface`).

Advantages over LibreOffice:
- Shared font catalog across threads vs 215-380 MB per LibreOffice process
- Native Fontconfig CJK font resolution (`.ttc`, `.otf`, `.ttf`) with automatic glyph subsetting
- Sub-100ms typical document rendering with full RGBA transparency, rounded shapes, and clipping
"""

from __future__ import annotations

from io import BytesIO
import math
import subprocess
import threading
from typing import BinaryIO, Iterable, Optional

import cairo
from PIL import Image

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
from ..ooxml_utils import wrap_paragraph_runs
from .base import PDFRendererBackend, decompose_chart_to_primitives

# Serialize final CFF/TTC font subsetting flush in libcairo so 8-16 concurrent
# worker threads never allocate multiple 25MB CFF subset tables simultaneously.
_SURFACE_FINISH_LOCK = threading.Lock()


class _CairoFontCatalog:
    """Thread-safe CJK-aware font family selector discovered once per process."""

    _lock = threading.Lock()
    _initialized = False
    sans_family: str = "Sans"
    serif_family: str = "Serif"
    mono_family: str = "Monospace"

    @classmethod
    def ensure_initialized(cls) -> None:
        if cls._initialized:
            return
        with cls._lock:
            if cls._initialized:
                return
            families: set[str] = set()
            try:
                out = subprocess.check_output(["fc-list", ":", "family"], timeout=3).decode("utf-8", errors="ignore")
                for line in out.splitlines():
                    for part in line.split(","):
                        name = part.strip()
                        if name:
                            families.add(name)
            except Exception:
                pass

            for cand in (
                "Noto Sans CJK JP",
                "Noto Sans JP",
                "Hiragino Sans",
                "Yu Gothic",
                "Meiryo",
                "IPAGothic",
                "IPAexGothic",
                "VL Gothic",
                "Droid Sans Fallback",
                "DejaVu Sans",
            ):
                if cand in families:
                    cls.sans_family = cand
                    break

            for cand in (
                "Noto Serif CJK JP",
                "Noto Serif JP",
                "Hiragino Mincho ProN",
                "Yu Mincho",
                "IPAMincho",
                "IPAexMincho",
                cls.sans_family,
            ):
                if cand in families:
                    cls.serif_family = cand
                    break

            for cand in (
                "Noto Sans Mono CJK JP",
                "Source Han Code JP",
                "IPAGothic",
                cls.sans_family,
            ):
                if cand in families:
                    cls.mono_family = cand
                    break

            cls._initialized = True

    @classmethod
    def pick_family(cls, role: FontRole) -> str:
        cls.ensure_initialized()
        if role == "serif":
            return cls.serif_family
        if role == "mono":
            return cls.mono_family
        return cls.sans_family


class CairoBackend(PDFRendererBackend):
    """Streaming `cairo.PDFSurface` renderer with thread-local measurement context."""

    name = "cairo"

    def __init__(self) -> None:
        _CairoFontCatalog.ensure_initialized()
        self._tls = threading.local()

    def _get_measure_ctx(self) -> cairo.Context:
        ctx = getattr(self._tls, "ctx", None)
        if ctx is None:
            surf = cairo.RecordingSurface(cairo.CONTENT_COLOR_ALPHA, None)
            ctx = cairo.Context(surf)
            self._tls.surf = surf
            self._tls.ctx = ctx
        return ctx

    def _apply_font(self, ctx: cairo.Context, font: FontSpec) -> None:
        fam = _CairoFontCatalog.pick_family(font.role)
        slant = cairo.FONT_SLANT_ITALIC if font.italic else cairo.FONT_SLANT_NORMAL
        weight = cairo.FONT_WEIGHT_BOLD if font.bold else cairo.FONT_WEIGHT_NORMAL
        ctx.select_font_face(fam, slant, weight)
        ctx.set_font_size(max(1.0, font.size_pt))

    def measure_text(self, text: str, font: FontSpec) -> float:
        if not text:
            return 0.0
        ctx = self._get_measure_ctx()
        self._apply_font(ctx, font)
        ext = ctx.text_extents(text)
        return float(ext.x_advance)

    def render_pages(self, pages: Iterable[PageIR], output: BinaryIO, max_image_px: int = 1600) -> int:
        surface: Optional[cairo.PDFSurface] = None
        ctx: Optional[cairo.Context] = None
        count = 0

        for page in pages:
            w_pt = max(36.0, float(page.width_pt))
            h_pt = max(36.0, float(page.height_pt))
            if surface is None:
                surface = cairo.PDFSurface(output, w_pt, h_pt)
                ctx = cairo.Context(surface)
            else:
                surface.set_size(w_pt, h_pt)

            assert ctx is not None
            bg = page.background
            ctx.save()
            ctx.set_source_rgba(bg.r, bg.g, bg.b, bg.a)
            ctx.rectangle(0.0, 0.0, w_pt, h_pt)
            ctx.fill()
            ctx.restore()

            for cmd in page.commands:
                self._render_command(ctx, cmd, max_image_px=max_image_px)

            surface.show_page()
            count += 1

        if surface is None:
            surface = cairo.PDFSurface(output, 595.28, 841.89)
            surface.show_page()
            count = 1

        with _SURFACE_FINISH_LOCK:
            surface.finish()
        return count

    def _set_color(self, ctx: cairo.Context, c: ColorRGBA) -> None:
        ctx.set_source_rgba(c.r, c.g, c.b, c.a)

    def _set_dash(self, ctx: cairo.Context, dash: str, width: float) -> None:
        if dash == "dashed":
            ctx.set_dash([max(3.0, width * 3.5), max(2.0, width * 2.2)])
        elif dash == "dotted":
            ctx.set_dash([max(1.0, width * 1.1), max(1.5, width * 1.8)])
        else:
            ctx.set_dash([])

    def _render_command(self, ctx: cairo.Context, cmd: DrawCommand, max_image_px: int) -> None:
        if isinstance(cmd, DrawRect):
            self._draw_rect(ctx, cmd)
        elif isinstance(cmd, DrawLine):
            ctx.save()
            self._set_color(ctx, cmd.color)
            ctx.set_line_width(cmd.width)
            self._set_dash(ctx, cmd.dash, cmd.width)
            ctx.move_to(cmd.x1, cmd.y1)
            ctx.line_to(cmd.x2, cmd.y2)
            ctx.stroke()
            ctx.restore()
        elif isinstance(cmd, DrawEllipse):
            if cmd.rx <= 0 or cmd.ry <= 0:
                return
            ctx.save()
            ctx.translate(cmd.cx, cmd.cy)
            ctx.scale(cmd.rx, cmd.ry)
            ctx.arc(0.0, 0.0, 1.0, 0.0, 2.0 * math.pi)
            ctx.restore()
            ctx.save()
            if cmd.fill is not None:
                self._set_color(ctx, cmd.fill)
                if cmd.stroke is not None:
                    ctx.fill_preserve()
                else:
                    ctx.fill()
            if cmd.stroke is not None and cmd.stroke_width > 0:
                self._set_color(ctx, cmd.stroke)
                ctx.set_line_width(cmd.stroke_width)
                ctx.stroke()
            ctx.restore()
        elif isinstance(cmd, DrawPolygon):
            if len(cmd.points) < 2:
                return
            ctx.save()
            ctx.move_to(cmd.points[0][0], cmd.points[0][1])
            for px, py in cmd.points[1:]:
                ctx.line_to(px, py)
            if cmd.closed:
                ctx.close_path()
            if cmd.fill is not None:
                self._set_color(ctx, cmd.fill)
                if cmd.stroke is not None:
                    ctx.fill_preserve()
                else:
                    ctx.fill()
            if cmd.stroke is not None and cmd.stroke_width > 0:
                self._set_color(ctx, cmd.stroke)
                ctx.set_line_width(cmd.stroke_width)
                ctx.stroke()
            ctx.restore()
        elif isinstance(cmd, DrawTextBox):
            self._draw_textbox(ctx, cmd)
        elif isinstance(cmd, DrawImage):
            self._draw_image(ctx, cmd, max_image_px=max_image_px)
        elif isinstance(cmd, DrawChart):
            for sub in decompose_chart_to_primitives(cmd):
                self._render_command(ctx, sub, max_image_px=max_image_px)

    def _rounded_rect_path(self, ctx: cairo.Context, x: float, y: float, w: float, h: float, r: float) -> None:
        r = max(0.0, min(r, w * 0.5, h * 0.5))
        if r <= 0.1:
            ctx.rectangle(x, y, w, h)
            return
        ctx.new_sub_path()
        ctx.arc(x + w - r, y + r, r, -math.pi / 2.0, 0.0)
        ctx.arc(x + w - r, y + h - r, r, 0.0, math.pi / 2.0)
        ctx.arc(x + r, y + h - r, r, math.pi / 2.0, math.pi)
        ctx.arc(x + r, y + r, r, math.pi, 1.5 * math.pi)
        ctx.close_path()

    def _draw_rect(self, ctx: cairo.Context, cmd: DrawRect) -> None:
        if cmd.width <= 0 or cmd.height <= 0:
            return
        ctx.save()
        self._rounded_rect_path(ctx, cmd.x, cmd.y, cmd.width, cmd.height, cmd.corner_radius)
        if cmd.fill is not None:
            self._set_color(ctx, cmd.fill)
            if cmd.stroke is not None and cmd.stroke_width > 0:
                ctx.fill_preserve()
            else:
                ctx.fill()
        if cmd.stroke is not None and cmd.stroke_width > 0:
            self._set_color(ctx, cmd.stroke)
            ctx.set_line_width(cmd.stroke_width)
            self._set_dash(ctx, cmd.dash, cmd.stroke_width)
            ctx.stroke()
        ctx.restore()

    def _draw_textbox(self, ctx: cairo.Context, box: DrawTextBox) -> None:
        inner_w = box.width - box.padding_left - box.padding_right
        inner_h = box.height - box.padding_top - box.padding_bottom
        if inner_w <= 2.0 or inner_h <= 2.0 or not box.paragraphs:
            return

        scale = 1.0
        layout_blocks = self._compute_box_lines(box.paragraphs, inner_w, scale=1.0)
        total_h = sum(b[0] for b in layout_blocks)

        if box.shrink_to_fit and total_h > inner_h and inner_h > 8.0:
            for candidate in (0.90, 0.82, 0.74, 0.66, 0.58):
                scale = candidate
                layout_blocks = self._compute_box_lines(box.paragraphs, inner_w, scale=scale)
                total_h = sum(b[0] for b in layout_blocks)
                if total_h <= inner_h:
                    break

        start_y = box.y + box.padding_top
        if box.valign == "middle" and total_h < inner_h:
            start_y += (inner_h - total_h) * 0.5
        elif box.valign == "bottom" and total_h < inner_h:
            start_y += inner_h - total_h

        ctx.save()
        if box.clip:
            ctx.rectangle(box.x, box.y, box.width, box.height)
            ctx.clip()

        cur_y = start_y
        base_x = box.x + box.padding_left

        for _, para, wrapped_lines in layout_blocks:
            cur_y += para.space_before_pt * scale
            bullet_w = 0.0
            if para.bullet_prefix:
                b_span = wrapped_lines[0][0] if wrapped_lines and wrapped_lines[0] else None
                b_font = b_span.font if b_span else FontSpec(size_pt=10.5 * scale)
                bullet_w = self.measure_text(para.bullet_prefix + " ", b_font)

            for l_idx, line_spans in enumerate(wrapped_lines):
                max_sz = max((sp.font.size_pt for sp in line_spans), default=10.5 * scale)
                lh = max_sz * para.line_height_mult
                baseline_y = cur_y + max_sz * 0.84

                if box.clip and cur_y > box.y + box.height + 2.0:
                    break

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
                    b_font = line_spans[0].font
                    b_scale = 0.58 if para.bullet_prefix == '▶' else 1.0
                    b_render_font = FontSpec(role=b_font.role, size_pt=b_font.size_pt * b_scale, bold=b_font.bold, color=b_font.color)
                    self._apply_font(ctx, b_render_font)
                    self._set_color(ctx, b_font.color)
                    y_adj = -b_font.size_pt * 0.12 if para.bullet_prefix == '▶' else 0.0
                    ctx.move_to(pen_x - bullet_w, baseline_y + y_adj)
                    ctx.show_text(para.bullet_prefix)

                for sp in line_spans:
                    if not sp.text:
                        continue
                    adv = self.measure_text(sp.text, sp.font)
                    if sp.highlight is not None:
                        self._set_color(ctx, sp.highlight)
                        ctx.rectangle(pen_x, baseline_y - sp.font.size_pt * 0.85, adv, sp.font.size_pt * 1.08)
                        ctx.fill()

                    self._apply_font(ctx, sp.font)
                    self._set_color(ctx, sp.font.color)
                    ctx.move_to(pen_x, baseline_y)
                    ctx.show_text(sp.text)

                    if sp.font.underline:
                        ctx.set_line_width(max(0.5, sp.font.size_pt * 0.06))
                        ctx.move_to(pen_x, baseline_y + sp.font.size_pt * 0.12)
                        ctx.line_to(pen_x + adv, baseline_y + sp.font.size_pt * 0.12)
                        ctx.stroke()
                    if sp.font.strike:
                        ctx.set_line_width(max(0.5, sp.font.size_pt * 0.06))
                        ctx.move_to(pen_x, baseline_y - sp.font.size_pt * 0.30)
                        ctx.line_to(pen_x + adv, baseline_y - sp.font.size_pt * 0.30)
                        ctx.stroke()

                    pen_x += adv

                cur_y += lh
            cur_y += para.space_after_pt * scale

        ctx.restore()

    def _compute_box_lines(self, paragraphs, inner_w: float, scale: float):
        blocks = []
        for para in paragraphs:
            lines = wrap_paragraph_runs(para, inner_w, measure_fn=self.measure_text, font_scale=scale)
            h = para.space_before_pt * scale + para.space_after_pt * scale
            for ln in lines:
                max_sz = max((sp.font.size_pt for sp in ln), default=10.5 * scale)
                h += max_sz * para.line_height_mult
            blocks.append((h, para, lines))
        return blocks

    def _draw_image(self, ctx: cairo.Context, cmd: DrawImage, max_image_px: int) -> None:
        if cmd.width <= 1.0 or cmd.height <= 1.0 or not cmd.image_bytes:
            return
        try:
            with Image.open(BytesIO(cmd.image_bytes)) as im:
                im = im.convert("RGBA")
                iw, ih = im.size
                if iw <= 0 or ih <= 0:
                    return
                if max(iw, ih) > max_image_px:
                    ratio = max_image_px / float(max(iw, ih))
                    im = im.resize((max(1, int(iw * ratio)), max(1, int(ih * ratio))), Image.Resampling.BILINEAR)
                    iw, ih = im.size

                r, g, b, a = im.split()
                bgra = Image.merge("RGBA", (b, g, r, a))
                buf = bytearray(bgra.tobytes("raw", "RGBA"))
                if a.getextrema()[0] < 255:
                    for idx in range(0, len(buf), 4):
                        alpha = buf[idx + 3]
                        if alpha < 255:
                            buf[idx] = (buf[idx] * alpha) // 255
                            buf[idx + 1] = (buf[idx + 1] * alpha) // 255
                            buf[idx + 2] = (buf[idx + 2] * alpha) // 255

                stride = cairo.ImageSurface.format_stride_for_width(cairo.FORMAT_ARGB32, iw)
                if stride == iw * 4:
                    img_surf = cairo.ImageSurface.create_for_data(buf, cairo.FORMAT_ARGB32, iw, ih, stride)
                else:
                    padded = bytearray(stride * ih)
                    row_bytes = iw * 4
                    for row in range(ih):
                        padded[row * stride : row * stride + row_bytes] = buf[row * row_bytes : (row + 1) * row_bytes]
                    img_surf = cairo.ImageSurface.create_for_data(padded, cairo.FORMAT_ARGB32, iw, ih, stride)

                draw_x, draw_y, draw_w, draw_h = cmd.x, cmd.y, cmd.width, cmd.height
                if cmd.preserve_aspect:
                    scale = min(cmd.width / iw, cmd.height / ih)
                    draw_w = iw * scale
                    draw_h = ih * scale
                    draw_x = cmd.x + (cmd.width - draw_w) * 0.5
                    draw_y = cmd.y + (cmd.height - draw_h) * 0.5

                ctx.save()
                ctx.translate(draw_x, draw_y)
                ctx.scale(draw_w / iw, draw_h / ih)
                ctx.set_source_surface(img_surf, 0.0, 0.0)
                ctx.paint()
                ctx.restore()
                img_surf.finish()
        except Exception:
            self._draw_rect(
                ctx,
                DrawRect(
                    x=cmd.x,
                    y=cmd.y,
                    width=cmd.width,
                    height=cmd.height,
                    fill=ColorRGBA(0.95, 0.96, 0.98, 1.0),
                    stroke=ColorRGBA(0.78, 0.81, 0.86, 1.0),
                    stroke_width=0.6,
                ),
            )
