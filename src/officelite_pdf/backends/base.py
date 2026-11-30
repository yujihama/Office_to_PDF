"""Abstract base backend & shared vector chart decomposition for PDF renderers."""

from __future__ import annotations

from abc import ABC, abstractmethod
import math
from typing import BinaryIO, Iterable

from ..ir import (
    BLACK,
    DARK_GRAY,
    LIGHT_BORDER,
    MID_GRAY,
    WHITE,
    ColorRGBA,
    DrawChart,
    DrawCommand,
    DrawEllipse,
    DrawLine,
    DrawPolygon,
    DrawRect,
    DrawTextBox,
    FontSpec,
    PageIR,
    TextParagraph,
    TextSpan,
)

CHART_PALETTE = [
    ColorRGBA.from_hex("2563EB"),
    ColorRGBA.from_hex("0D9488"),
    ColorRGBA.from_hex("EA580C"),
    ColorRGBA.from_hex("7C3AED"),
    ColorRGBA.from_hex("DB2777"),
    ColorRGBA.from_hex("CA8A04"),
]


class PDFRendererBackend(ABC):
    """Base interface for ultra-low-memory streaming PDF backends."""

    name: str = "base"

    @abstractmethod
    def measure_text(self, text: str, font: FontSpec) -> float:
        """Return rendered advance width in PDF points."""

    @abstractmethod
    def render_pages(self, pages: Iterable[PageIR], output: BinaryIO, max_image_px: int = 1600) -> int:
        """Stream `pages` directly into `output` and return rendered page count."""


def decompose_chart_to_primitives(chart: DrawChart) -> list[DrawCommand]:
    """Lower a `DrawChart` IR node into pure vector `DrawCommand` primitives supporting:
    - Horizontal bars (`bar`, `cat_reverse` maxMin orientation)
    - Vertical clustered & stacked/waterfall columns (`column`, `grouping='stacked'`, `no_fill` base series)
    - Per-point custom colors (`point_colors`) and rich data labels (`data_labels`)
    - Line and Pie charts
    """
    cmds: list[DrawCommand] = []
    x, y, w, h = chart.x, chart.y, chart.width, chart.height
    if w < 30 or h < 30 or not chart.series:
        return cmds

    if chart.show_frame:
        cmds.append(DrawRect(x=x, y=y, width=w, height=h, fill=WHITE, stroke=LIGHT_BORDER, stroke_width=0.75, corner_radius=4.0))

    cur_y = y + 4.0
    if chart.title:
        cmds.append(
            DrawTextBox(
                x=x + 8.0,
                y=cur_y,
                width=w - 16.0,
                height=18.0,
                paragraphs=[
                    TextParagraph(
                        spans=[TextSpan(text=chart.title, font=FontSpec(size_pt=10.0, bold=True, color=BLACK))],
                        align="center",
                        space_after_pt=0.0,
                    )
                ],
            )
        )
        cur_y += 18.0

    # Legend only if chart.has_legend is True
    legend_items: list[tuple[str, ColorRGBA]] = []
    if chart.has_legend:
        if chart.chart_type == "pie":
            s0 = chart.series[0]
            for idx, cat in enumerate(chart.categories or [f"#{i+1}" for i in range(len(s0.values))]):
                col = s0.point_colors.get(idx) or CHART_PALETTE[idx % len(CHART_PALETTE)]
                legend_items.append((cat, col))
        elif len(chart.series) > 1:
            for idx, ser in enumerate(chart.series):
                if ser.no_fill:
                    continue
                legend_items.append((ser.name or f"Series {idx+1}", ser.color or CHART_PALETTE[idx % len(CHART_PALETTE)]))

    if legend_items:
        lx = x + 12.0
        step_x = min(105.0, (w - 24.0) / max(1, len(legend_items)))
        for label, col in legend_items[:6]:
            cmds.append(DrawRect(x=lx, y=cur_y + 3.0, width=8.0, height=8.0, fill=col, corner_radius=1.5))
            cmds.append(
                DrawTextBox(
                    x=lx + 11.0,
                    y=cur_y - 1.0,
                    width=max(24.0, step_x - 14.0),
                    height=14.0,
                    paragraphs=[TextParagraph(spans=[TextSpan(text=label, font=FontSpec(size_pt=7.5, color=DARK_GRAY))], space_after_pt=0.0)],
                )
            )
            lx += step_x
        cur_y += 15.0

    if chart.chart_type == "pie":
        plot_w = max(20.0, w - 20.0)
        plot_h = max(20.0, (y + h - 8.0) - cur_y)
        s0 = chart.series[0]
        total = sum(max(0.0, v) for v in s0.values)
        if total <= 0:
            return cmds
        cx = x + w * 0.5
        cy = cur_y + plot_h * 0.52
        radius = min(plot_w, plot_h) * 0.44
        angle = -math.pi / 2.0
        for idx, val in enumerate(s0.values):
            v = max(0.0, val)
            sweep = (v / total) * (2.0 * math.pi)
            if sweep <= 1e-4:
                continue
            steps = max(8, int(sweep * 18))
            pts = [(cx, cy)]
            for st in range(steps + 1):
                a = angle + sweep * (st / steps)
                pts.append((cx + radius * math.cos(a), cy + radius * math.sin(a)))
            col = s0.point_colors.get(idx) or s0.color or CHART_PALETTE[idx % len(CHART_PALETTE)]
            cmds.append(DrawPolygon(points=pts, fill=col, stroke=WHITE, stroke_width=1.0, closed=True))
            mid = angle + sweep * 0.5
            pct = (v / total) * 100.0
            if pct >= 6.0:
                lx = cx + radius * 0.65 * math.cos(mid) - 18.0
                ly = cy + radius * 0.65 * math.sin(mid) - 6.0
                cmds.append(
                    DrawTextBox(
                        x=lx,
                        y=ly,
                        width=36.0,
                        height=12.0,
                        paragraphs=[
                            TextParagraph(
                                spans=[TextSpan(text=f"{pct:.0f}%", font=FontSpec(size_pt=7.5, bold=True, color=WHITE))],
                                align="center",
                                space_after_pt=0.0,
                            )
                        ],
                    )
                )
            angle += sweep
        return cmds

    n_cats = max((len(s.values) for s in chart.series), default=0)
    if n_cats == 0:
        return cmds
    cats = list(chart.categories) + [f"#{i+1}" for i in range(len(chart.categories), n_cats)]
    is_stacked = chart.grouping in ("stacked", "percentStacked")

    # Compute value domain
    if is_stacked:
        pos_sums = [0.0] * n_cats
        neg_sums = [0.0] * n_cats
        for s in chart.series:
            for i, v in enumerate(s.values):
                if v >= 0:
                    pos_sums[i] += v
                else:
                    neg_sums[i] += v
        raw_max = max(pos_sums + [0.0])
        raw_min = min(neg_sums + [0.0])
    else:
        all_vals = [v for s in chart.series for v in s.values] or [0.0]
        raw_max = max(max(all_vals), 0.0)
        raw_min = min(min(all_vals), 0.0)

    if chart.val_max is not None and chart.val_max > 0:
        v_min = min(0.0, raw_min)
        v_max = chart.val_max
    else:
        span = (raw_max - raw_min) or 1.0
        mag = 10 ** math.floor(math.log10(max(span, 1e-6)))
        nice_step = mag
        for mult in (0.2, 0.5, 1.0, 2.0, 5.0, 10.0):
            if span / (mag * mult) <= 5:
                nice_step = mag * mult
                break
        v_min = math.floor(raw_min / nice_step) * nice_step if raw_min < 0 else 0.0
        v_max = math.ceil(raw_max / nice_step) * nice_step
        if v_max <= v_min:
            v_max = v_min + 1.0

    # --- Horizontal Bar Chart (`barDir="bar"`) ---
    if chart.chart_type == "bar":
        max_cat_chars = max((len(str(c)) for c in cats), default=4)
        label_col_w = min(w * 0.32, max(48.0, max_cat_chars * 9.5 + 10.0))
        right_pad = 36.0
        plot_x = x + label_col_w
        plot_y = cur_y + 4.0
        plot_w = max(24.0, w - label_col_w - right_pad)
        plot_h = max(24.0, (y + h - (18.0 if chart.show_val_axis else 6.0)) - plot_y)

        row_h = plot_h / n_cats
        order_indices = list(range(n_cats)) if chart.cat_reverse else list(reversed(range(n_cats)))

        # Baseline vertical axis
        zero_x = plot_x + plot_w * ((0.0 - v_min) / (v_max - v_min))
        cmds.append(DrawLine(x1=zero_x, y1=plot_y, x2=zero_x, y2=plot_y + plot_h, color=MID_GRAY, width=0.75))

        for slot_i, c_idx in enumerate(order_indices):
            ry = plot_y + slot_i * row_h
            # Category label on left
            cmds.append(
                DrawTextBox(
                    x=x + 2.0,
                    y=ry,
                    width=label_col_w - 6.0,
                    height=row_h,
                    paragraphs=[
                        TextParagraph(
                            spans=[TextSpan(text=str(cats[c_idx]), font=FontSpec(size_pt=8.5, color=BLACK))],
                            align="right",
                            space_after_pt=0.0,
                        )
                    ],
                    valign="middle",
                    padding_right=2.0,
                    padding_top=0.0,
                    padding_bottom=0.0,
                )
            )

            if is_stacked:
                cur_pos = 0.0
                bar_thick = row_h * 0.62
                by = ry + (row_h - bar_thick) * 0.5
                for s_idx, ser in enumerate(chart.series):
                    val = ser.values[c_idx] if c_idx < len(ser.values) else 0.0
                    x0 = plot_x + plot_w * ((cur_pos - v_min) / (v_max - v_min))
                    x1 = plot_x + plot_w * ((cur_pos + val - v_min) / (v_max - v_min))
                    cur_pos += val
                    if not ser.no_fill and abs(x1 - x0) > 0.3:
                        col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                        cmds.append(DrawRect(x=min(x0, x1), y=by, width=abs(x1 - x0), height=bar_thick, fill=col))
                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        cmds.append(
                            DrawTextBox(
                                x=max(x0, x1) + 3.0,
                                y=by - 2.0,
                                width=44.0,
                                height=bar_thick + 4.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=[TextSpan(text=dl.text, font=FontSpec(size_pt=8.5, bold=dl.bold, color=dl.color or BLACK))],
                                        align="left",
                                        space_after_pt=0.0,
                                    )
                                ],
                                valign="middle",
                                padding_left=1.0,
                                padding_top=0.0,
                                padding_bottom=0.0,
                            )
                        )
            else:
                n_ser = len(chart.series)
                usable_h = row_h * 0.64
                bh = usable_h / max(1, n_ser)
                gy = ry + (row_h - usable_h) * 0.5
                for s_idx, ser in enumerate(chart.series):
                    val = ser.values[c_idx] if c_idx < len(ser.values) else 0.0
                    vx = plot_x + plot_w * ((val - v_min) / (v_max - v_min))
                    left_x = min(zero_x, vx)
                    bw = max(1.0, abs(vx - zero_x))
                    if not ser.no_fill:
                        col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                        cmds.append(DrawRect(x=left_x, y=gy + s_idx * bh, width=bw, height=max(2.0, bh - 1.0), fill=col))
                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        cmds.append(
                            DrawTextBox(
                                x=left_x + bw + 3.0,
                                y=gy + s_idx * bh - 2.0,
                                width=46.0,
                                height=bh + 4.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=[TextSpan(text=dl.text, font=FontSpec(size_pt=8.5, bold=dl.bold, color=dl.color or BLACK))],
                                        align="left",
                                        space_after_pt=0.0,
                                    )
                                ],
                                valign="middle",
                                padding_left=1.0,
                                padding_top=0.0,
                                padding_bottom=0.0,
                            )
                        )
        return cmds

    # --- Vertical Column / Line Charts ---
    left_axis_w = 34.0 if chart.show_val_axis else 8.0
    plot_x = x + left_axis_w
    plot_y = cur_y + 6.0
    plot_w = max(20.0, w - left_axis_w - 8.0)
    plot_h = max(20.0, (y + h - 22.0) - plot_y)

    if chart.show_val_axis:
        ticks = 4
        for t in range(ticks + 1):
            frac = t / ticks
            gy = plot_y + plot_h * (1.0 - frac)
            gval = v_min + (v_max - v_min) * frac
            cmds.append(DrawLine(x1=plot_x, y1=gy, x2=plot_x + plot_w, y2=gy, color=LIGHT_BORDER, width=0.5))
            lbl = f"{gval:,.0f}" if abs(gval) >= 10 or gval == 0 else f"{gval:.1f}"
            cmds.append(
                DrawTextBox(
                    x=x + 2.0,
                    y=gy - 6.0,
                    width=left_axis_w - 4.0,
                    height=12.0,
                    paragraphs=[TextParagraph(spans=[TextSpan(text=lbl, font=FontSpec(size_pt=7.0, color=MID_GRAY))], align="right", space_after_pt=0.0)],
                    padding_right=2.0,
                )
            )

    group_w = plot_w / n_cats
    zero_y = plot_y + plot_h * (1.0 - (0.0 - v_min) / (v_max - v_min))

    if chart.chart_type == "column":
        if is_stacked:
            bar_w = group_w * 0.62
            for c_idx in range(n_cats):
                bx = plot_x + c_idx * group_w + (group_w - bar_w) * 0.5
                cur_pos = 0.0
                cur_neg = 0.0
                for s_idx, ser in enumerate(chart.series):
                    val = ser.values[c_idx] if c_idx < len(ser.values) else 0.0
                    if val >= 0:
                        b_start = cur_pos
                        b_end = cur_pos + val
                        cur_pos = b_end
                    else:
                        b_start = cur_neg
                        b_end = cur_neg + val
                        cur_neg = b_end

                    y0 = plot_y + plot_h * (1.0 - (b_start - v_min) / (v_max - v_min))
                    y1 = plot_y + plot_h * (1.0 - (b_end - v_min) / (v_max - v_min))
                    top_y = min(y0, y1)
                    bh = max(1.0, abs(y1 - y0))

                    if not ser.no_fill and abs(val) > 1e-6:
                        col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                        cmds.append(DrawRect(x=bx, y=top_y, width=bar_w, height=bh, fill=col))

                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        if dl.position == "inEnd":
                            ly = top_y + 2.0
                        elif dl.position == "ctr":
                            ly = top_y + bh * 0.5 - 6.5
                        else:
                            ly = top_y - 14.0
                        cmds.append(
                            DrawTextBox(
                                x=bx - 4.0,
                                y=ly,
                                width=bar_w + 8.0,
                                height=13.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=[TextSpan(text=dl.text, font=FontSpec(size_pt=8.5, bold=dl.bold, color=dl.color or BLACK))],
                                        align="center",
                                        space_after_pt=0.0,
                                    )
                                ],
                                padding_top=0.0,
                                padding_bottom=0.0,
                            )
                        )
        else:
            n_ser = len(chart.series)
            usable_w = group_w * 0.68
            bar_w = usable_w / max(1, n_ser)
            for c_idx in range(n_cats):
                gx = plot_x + c_idx * group_w + (group_w - usable_w) * 0.5
                for s_idx, ser in enumerate(chart.series):
                    val = ser.values[c_idx] if c_idx < len(ser.values) else 0.0
                    val_y = plot_y + plot_h * (1.0 - (val - v_min) / (v_max - v_min))
                    top_y = min(zero_y, val_y)
                    bh = max(1.0, abs(zero_y - val_y))
                    if not ser.no_fill:
                        col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                        cmds.append(DrawRect(x=gx + s_idx * bar_w, y=top_y, width=max(2.0, bar_w - 1.5), height=bh, fill=col, corner_radius=1.0))
                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        ly = (top_y + 2.0) if dl.position == "inEnd" else (top_y - 13.0)
                        cmds.append(
                            DrawTextBox(
                                x=gx + s_idx * bar_w - 6.0,
                                y=ly,
                                width=bar_w + 12.0,
                                height=13.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=[TextSpan(text=dl.text, font=FontSpec(size_pt=8.0, bold=dl.bold, color=dl.color or BLACK))],
                                        align="center",
                                        space_after_pt=0.0,
                                    )
                                ],
                                padding_top=0.0,
                                padding_bottom=0.0,
                            )
                        )

        for c_idx in range(n_cats):
            cmds.append(
                DrawTextBox(
                    x=plot_x + c_idx * group_w,
                    y=plot_y + plot_h + 3.0,
                    width=group_w,
                    height=18.0,
                    paragraphs=[
                        TextParagraph(
                            spans=[TextSpan(text=str(cats[c_idx]), font=FontSpec(size_pt=8.0, color=DARK_GRAY))],
                            align="center",
                            space_after_pt=0.0,
                        )
                    ],
                    padding_left=1.0,
                    padding_right=1.0,
                )
            )

    elif chart.chart_type == "line":
        for s_idx, ser in enumerate(chart.series):
            col = ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
            pts: list[tuple[float, float]] = []
            for c_idx in range(min(n_cats, len(ser.values))):
                px = plot_x + (c_idx + 0.5) * group_w
                py = plot_y + plot_h * (1.0 - (ser.values[c_idx] - v_min) / (v_max - v_min))
                pts.append((px, py))
            for i in range(len(pts) - 1):
                cmds.append(DrawLine(x1=pts[i][0], y1=pts[i][1], x2=pts[i + 1][0], y2=pts[i + 1][1], color=col, width=1.8))
            for px, py in pts:
                cmds.append(DrawEllipse(cx=px, cy=py, rx=2.6, ry=2.6, fill=col, stroke=WHITE, stroke_width=0.8))
        for c_idx in range(n_cats):
            cmds.append(
                DrawTextBox(
                    x=plot_x + c_idx * group_w,
                    y=plot_y + plot_h + 3.0,
                    width=group_w,
                    height=18.0,
                    paragraphs=[
                        TextParagraph(
                            spans=[TextSpan(text=str(cats[c_idx]), font=FontSpec(size_pt=8.0, color=DARK_GRAY))],
                            align="center",
                            space_after_pt=0.0,
                        )
                    ],
                )
            )

    cmds.append(DrawLine(x1=plot_x, y1=zero_y, x2=plot_x + plot_w, y2=zero_y, color=MID_GRAY, width=0.8))
    return cmds
