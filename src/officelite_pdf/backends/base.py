"""Abstract base backend, fast binary-search Shrink-to-Fit solver, & vector chart decomposition."""

from __future__ import annotations

from abc import ABC, abstractmethod
import math
from typing import BinaryIO, Iterable, Optional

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
    intern_font_spec,
)
from ..ooxml_utils import MeasureFunc, PreparedParagraph, default_heuristic_measure, wrap_paragraph_runs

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


LayoutBlocks = list[tuple[float, TextParagraph, list[list[TextSpan]]]]


def compute_paragraphs_blocks(
    paragraphs: Iterable[TextParagraph],
    inner_w: float,
    measure_fn: MeasureFunc,
    scale: float = 1.0,
) -> tuple[float, LayoutBlocks]:
    blocks: LayoutBlocks = []
    total_h = 0.0
    for para in paragraphs:
        lines = wrap_paragraph_runs(para, inner_w, measure_fn=measure_fn, font_scale=scale)
        h = (para.space_before_pt + para.space_after_pt) * scale
        def_sz = 10.5 * scale
        for ln in lines:
            max_sz = max((sp.font.size_pt for sp in ln), default=def_sz)
            h += max_sz * para.line_height_mult
        blocks.append((h, para, lines))
        total_h += h
    return total_h, blocks


def fit_textbox_paragraphs(
    paragraphs: list[TextParagraph] | tuple[TextParagraph, ...],
    *,
    inner_w: float,
    inner_h: float,
    shrink_to_fit: bool,
    measure_fn: MeasureFunc = default_heuristic_measure,
) -> tuple[float, float, LayoutBlocks]:
    """Solve textbox wrapping and optional Shrink-to-Fit scaling via 1-pass tokenization + pure-float binary search."""
    preps = [PreparedParagraph(p, measure_fn) for p in paragraphs]
    h0 = sum(pr.estimate_height_fast(inner_w, 1.0) for pr in preps)

    chosen_scale = 1.0
    if shrink_to_fit and h0 > inner_h and inner_h > 6.0 and h0 > 0.0:
        ratio = inner_h / h0
        lo = max(0.35, min(0.95, ratio * 0.92))
        hi = min(0.98, max(lo + 0.04, math.sqrt(ratio) * 1.06))
        best_scale = lo
        for _ in range(5):
            mid = round((lo + hi) * 0.5, 3)
            if sum(pr.estimate_height_fast(inner_w, mid) for pr in preps) <= inner_h:
                best_scale = mid
                lo = mid
            else:
                hi = mid
        chosen_scale = round(best_scale, 3)

    blocks: LayoutBlocks = []
    total_h = 0.0
    for pr in preps:
        para = pr.para
        lines = pr.materialize_lines(inner_w, chosen_scale, measure_fn)
        bh = (para.space_before_pt + para.space_after_pt) * chosen_scale
        def_sz = 10.5 * chosen_scale
        for ln in lines:
            bh += max((sp.font.size_pt for sp in ln), default=def_sz) * para.line_height_mult
        blocks.append((bh, para, lines))
        total_h += bh
    return chosen_scale, total_h, blocks


def resolve_textbox_layout(
    box: DrawTextBox,
    measure_fn: MeasureFunc,
) -> Optional[tuple[float, float, float, float, float, LayoutBlocks]]:
    """Return `(pad_l, pad_top, inner_w, inner_h, scale, blocks)` reusing parser pre-layout when valid!

    Dynamically compresses excessive padding on ultra-narrow boxes (e.g. `width=1pt`) so glyphs render
    cleanly instead of dropping 100% of text.
    """
    if box.width <= 0.2 or box.height <= 0.2 or not box.paragraphs:
        return None

    pad_l, pad_r = box.padding_left, box.padding_right
    pad_t, pad_b = box.padding_top, box.padding_bottom
    if box.width < pad_l + pad_r + 2.0:
        pad_l = pad_r = max(0.0, box.width * 0.05)
    if box.height < pad_t + pad_b + 2.0:
        pad_t = pad_b = max(0.0, box.height * 0.05)

    inner_w = max(1.0, box.width - pad_l - pad_r)
    inner_h = max(1.0, box.height - pad_t - pad_b)

    target_id = id(getattr(measure_fn, "__self__", None) or measure_fn)
    cached = box._cached_layout
    if cached is not None and cached[0] == target_id:
        _, scale, total_h, blocks = cached
        return pad_l, pad_t, inner_w, inner_h, scale, blocks

    scale, total_h, blocks = fit_textbox_paragraphs(
        box.paragraphs,
        inner_w=inner_w,
        inner_h=inner_h,
        shrink_to_fit=box.shrink_to_fit,
        measure_fn=measure_fn,
    )
    box._cached_layout = (target_id, scale, total_h, blocks)
    return pad_l, pad_t, inner_w, inner_h, scale, blocks


def _clean_val(v: float) -> float:
    return float(v) if (isinstance(v, (int, float)) and math.isfinite(v)) else 0.0


def _contrast_label_color(bg: ColorRGBA) -> ColorRGBA:
    lum = 0.2126 * bg.r + 0.7152 * bg.g + 0.0722 * bg.b
    return WHITE if lum < 0.48 else BLACK


def decompose_chart_to_primitives(chart: DrawChart) -> list[DrawCommand]:
    """Lower a `DrawChart` IR node into pure vector `DrawCommand` primitives with full edge-case safety."""
    cmds: list[DrawCommand] = []
    x, y, w, h = chart.x, chart.y, chart.width, chart.height
    if w < 24.0 or h < 24.0 or not chart.series:
        return cmds

    if chart.show_frame:
        cmds.append(DrawRect(x=x, y=y, width=w, height=h, fill=WHITE, stroke=LIGHT_BORDER, stroke_width=0.75, corner_radius=4.0))

    cur_y = y + 4.0
    if chart.title:
        title_font = intern_font_spec("sans", 10.0, True, False, False, False, BLACK)
        cmds.append(
            DrawTextBox(
                x=x + 8.0,
                y=cur_y,
                width=w - 16.0,
                height=18.0,
                paragraphs=[TextParagraph(spans=(TextSpan(text=chart.title, font=title_font),), align="center", space_after_pt=0.0)],
            )
        )
        cur_y += 18.0

    legend_items: list[tuple[str, ColorRGBA]] = []
    if chart.has_legend:
        if chart.chart_type == "pie":
            s0 = chart.series[0]
            for idx, cat in enumerate(chart.categories or [f"#{i + 1}" for i in range(len(s0.values))]):
                col = s0.point_colors.get(idx) or CHART_PALETTE[idx % len(CHART_PALETTE)]
                legend_items.append((str(cat), col))
        elif len(chart.series) > 1:
            for idx, ser in enumerate(chart.series):
                if ser.no_fill:
                    continue
                legend_items.append((ser.name or f"Series {idx + 1}", ser.color or CHART_PALETTE[idx % len(CHART_PALETTE)]))

    if legend_items:
        lx = x + 12.0
        step_x = min(105.0, (w - 24.0) / max(1, min(6, len(legend_items))))
        leg_font = intern_font_spec("sans", 7.5, False, False, False, False, DARK_GRAY)
        for label, col in legend_items[:6]:
            cmds.append(DrawRect(x=lx, y=cur_y + 3.0, width=8.0, height=8.0, fill=col, corner_radius=1.5))
            cmds.append(
                DrawTextBox(
                    x=lx + 11.0,
                    y=cur_y - 1.0,
                    width=max(20.0, step_x - 14.0),
                    height=14.0,
                    paragraphs=[TextParagraph(spans=(TextSpan(text=label, font=leg_font),), space_after_pt=0.0)],
                )
            )
            lx += step_x
        cur_y += 15.0

    # --- Pie Chart ---
    if chart.chart_type == "pie":
        plot_w = max(20.0, w - 20.0)
        plot_h = max(20.0, (y + h - 8.0) - cur_y)
        s0 = chart.series[0]
        clean_vals = [max(0.0, _clean_val(v)) for v in s0.values]
        total = sum(clean_vals)
        if total <= 1e-12:
            return cmds
        cx = x + w * 0.5
        cy = cur_y + plot_h * 0.52
        radius = min(plot_w, plot_h) * 0.44
        non_zero = [i for i, v in enumerate(clean_vals) if v > 1e-9]
        pct_font = intern_font_spec("sans", 7.5, True, False, False, False, WHITE)

        if len(non_zero) == 1:
            idx = non_zero[0]
            col = s0.point_colors.get(idx) or s0.color or CHART_PALETTE[idx % len(CHART_PALETTE)]
            cmds.append(DrawEllipse(cx=cx, cy=cy, rx=radius, ry=radius, fill=col, stroke=WHITE, stroke_width=1.0))
            cmds.append(
                DrawTextBox(
                    x=cx - 20.0,
                    y=cy - 6.0,
                    width=40.0,
                    height=12.0,
                    paragraphs=[TextParagraph(spans=(TextSpan(text="100%", font=pct_font),), align="center", space_after_pt=0.0)],
                )
            )
            return cmds

        angle = -math.pi / 2.0
        for idx, v in enumerate(clean_vals):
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
                        paragraphs=[TextParagraph(spans=(TextSpan(text=f"{pct:.0f}%", font=pct_font),), align="center", space_after_pt=0.0)],
                    )
                )
            angle += sweep
        return cmds

    n_cats = max((len(s.values) for s in chart.series), default=0)
    if n_cats == 0:
        return cmds
    cats = list(chart.categories) + [f"#{i + 1}" for i in range(len(chart.categories), n_cats)]
    is_pct_stacked = chart.grouping == "percentStacked"
    is_stacked = chart.grouping in ("stacked", "percentStacked")

    # Sanitize & optionally normalize `percentStacked` values per category (zero-sum safe!)
    norm_matrix: list[list[float]] = []
    for ser in chart.series:
        row_v = [_clean_val(ser.values[i]) if i < len(ser.values) else 0.0 for i in range(n_cats)]
        norm_matrix.append(row_v)

    if is_pct_stacked:
        for c_i in range(n_cats):
            denom = sum(abs(norm_matrix[s_i][c_i]) for s_i in range(len(chart.series)))
            if denom > 1e-12:
                for s_i in range(len(chart.series)):
                    norm_matrix[s_i][c_i] = (norm_matrix[s_i][c_i] / denom) * 100.0
            else:
                for s_i in range(len(chart.series)):
                    norm_matrix[s_i][c_i] = 0.0

    # Compute value domain
    if is_stacked:
        pos_sums = [0.0] * n_cats
        neg_sums = [0.0] * n_cats
        for s_vals in norm_matrix:
            for i, v in enumerate(s_vals):
                if v >= 0.0:
                    pos_sums[i] += v
                else:
                    neg_sums[i] += v
        raw_max = max(pos_sums + [0.0])
        raw_min = min(neg_sums + [0.0])
    else:
        all_vals = [v for s_vals in norm_matrix for v in s_vals] or [0.0]
        raw_max = max(max(all_vals), 0.0)
        raw_min = min(min(all_vals), 0.0)

    if is_pct_stacked:
        v_min = -100.0 if raw_min < -1e-6 else 0.0
        v_max = 100.0 if (raw_max > 1e-6 or v_min == 0.0) else 0.0
        if v_max <= v_min:
            v_max = v_min + 100.0
    elif chart.val_max is not None and math.isfinite(chart.val_max) and chart.val_max > 0.0:
        v_min = min(0.0, raw_min)
        v_max = max(chart.val_max, v_min + 1e-3)
    else:
        span = (raw_max - raw_min) if (raw_max - raw_min) > 1e-9 else 1.0
        mag = 10.0 ** math.floor(math.log10(max(span, 1e-6)))
        nice_step = mag
        for mult in (0.2, 0.5, 1.0, 2.0, 5.0, 10.0):
            if span / (mag * mult) <= 5.0:
                nice_step = mag * mult
                break
        v_min = math.floor(raw_min / nice_step) * nice_step if raw_min < 0.0 else 0.0
        v_max = math.ceil(raw_max / nice_step) * nice_step if raw_max > 0.0 else 0.0
        if v_max - v_min <= 1e-9:
            v_max = v_min + 1.0

    v_span = v_max - v_min

    def _clamp_ratio(val: float) -> float:
        return max(0.0, min(1.0, (val - v_min) / v_span))

    # --- Horizontal Bar Chart (`barDir="bar"`) ---
    if chart.chart_type == "bar":
        max_cat_chars = max((len(str(c)) for c in cats), default=4)
        label_col_w = min(w * 0.32, max(44.0, max_cat_chars * 8.5 + 8.0))
        right_pad = 34.0
        plot_x = x + label_col_w
        plot_y = cur_y + 4.0
        plot_w = max(24.0, w - label_col_w - right_pad)
        plot_h = max(24.0, (y + h - (18.0 if chart.show_val_axis else 6.0)) - plot_y)

        if chart.show_val_axis:
            ticks = 4
            ax_font = intern_font_spec("sans", 7.0, False, False, False, False, MID_GRAY)
            for t in range(ticks + 1):
                frac = t / ticks
                gx = plot_x + plot_w * frac
                gval = v_min + v_span * frac
                cmds.append(DrawLine(x1=gx, y1=plot_y, x2=gx, y2=plot_y + plot_h, color=LIGHT_BORDER, width=0.5))
                lbl = f"{gval:.0f}%" if is_pct_stacked else (f"{gval:,.0f}" if abs(gval) >= 10 or gval == 0 else f"{gval:.1f}")
                cmds.append(
                    DrawTextBox(
                        x=gx - 20.0,
                        y=plot_y + plot_h + 2.0,
                        width=40.0,
                        height=12.0,
                        paragraphs=[TextParagraph(spans=(TextSpan(text=lbl, font=ax_font),), align="center", space_after_pt=0.0)],
                    )
                )

        row_h = plot_h / n_cats
        order_indices = list(range(n_cats)) if chart.cat_reverse else list(reversed(range(n_cats)))
        zero_x = plot_x + plot_w * _clamp_ratio(0.0)
        cat_font = intern_font_spec("sans", 8.5, False, False, False, False, BLACK)

        for slot_i, c_idx in enumerate(order_indices):
            ry = plot_y + slot_i * row_h
            cmds.append(
                DrawTextBox(
                    x=x + 2.0,
                    y=ry,
                    width=label_col_w - 6.0,
                    height=row_h,
                    paragraphs=[TextParagraph(spans=(TextSpan(text=str(cats[c_idx]), font=cat_font),), align="right", space_after_pt=0.0)],
                    valign="middle",
                    padding_right=2.0,
                    padding_top=0.0,
                    padding_bottom=0.0,
                )
            )

            if is_stacked:
                cur_pos = 0.0
                cur_neg = 0.0
                bar_thick = row_h * 0.62
                by = ry + (row_h - bar_thick) * 0.5
                for s_idx, ser in enumerate(chart.series):
                    val = norm_matrix[s_idx][c_idx]
                    if abs(val) <= 1e-9:
                        continue
                    if val >= 0.0:
                        b0, b1 = cur_pos, cur_pos + val
                        cur_pos = b1
                    else:
                        b0, b1 = cur_neg, cur_neg + val
                        cur_neg = b1
                    x0 = plot_x + plot_w * _clamp_ratio(b0)
                    x1 = plot_x + plot_w * _clamp_ratio(b1)
                    seg_x = min(x0, x1)
                    seg_w = abs(x1 - x0)
                    col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                    if not ser.no_fill and seg_w > 0.3:
                        cmds.append(DrawRect(x=seg_x, y=by, width=seg_w, height=bar_thick, fill=col))
                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        dl_txt = f"{val:.0f}%" if (is_pct_stacked and "%" not in dl.text) else dl.text
                        if dl.position == "ctr" and seg_w >= 24.0 and not ser.no_fill:
                            fg_c = dl.color or _contrast_label_color(col)
                            lx_d, lw_d, al_d = seg_x, seg_w, "center"
                        elif val < 0.0:
                            fg_c = dl.color or BLACK
                            lx_d, lw_d, al_d = seg_x - 46.0, 43.0, "right"
                        else:
                            fg_c = dl.color or BLACK
                            lx_d, lw_d, al_d = seg_x + seg_w + 3.0, 44.0, "left"
                        cmds.append(
                            DrawTextBox(
                                x=lx_d,
                                y=by - 2.0,
                                width=lw_d,
                                height=bar_thick + 4.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=(TextSpan(text=dl_txt, font=intern_font_spec("sans", 8.0, dl.bold, False, False, False, fg_c)),),
                                        align=al_d,  # type: ignore[arg-type]
                                        space_after_pt=0.0,
                                    )
                                ],
                                valign="middle",
                                padding_left=1.0,
                                padding_right=1.0,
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
                    val = norm_matrix[s_idx][c_idx]
                    vx = plot_x + plot_w * _clamp_ratio(val)
                    left_x = min(zero_x, vx)
                    bw = abs(vx - zero_x)
                    if not ser.no_fill and bw > 0.4:
                        col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                        cmds.append(DrawRect(x=left_x, y=gy + s_idx * bh, width=bw, height=max(2.0, bh - 1.0), fill=col))
                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        lx_d = (left_x - 47.0) if val < 0.0 else (left_x + bw + 3.0)
                        al_d: str = "right" if val < 0.0 else "left"
                        cmds.append(
                            DrawTextBox(
                                x=lx_d,
                                y=gy + s_idx * bh - 2.0,
                                width=44.0,
                                height=bh + 4.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=(TextSpan(text=dl.text, font=intern_font_spec("sans", 8.0, dl.bold, False, False, False, dl.color or BLACK)),),
                                        align=al_d,  # type: ignore[arg-type]
                                        space_after_pt=0.0,
                                    )
                                ],
                                valign="middle",
                                padding_left=1.0,
                                padding_right=1.0,
                                padding_top=0.0,
                                padding_bottom=0.0,
                            )
                        )

        cmds.append(DrawLine(x1=zero_x, y1=plot_y, x2=zero_x, y2=plot_y + plot_h, color=MID_GRAY, width=0.75))
        return cmds

    # --- Vertical Column / Line Charts ---
    left_axis_w = 36.0 if chart.show_val_axis else 8.0
    plot_x = x + left_axis_w
    plot_y = cur_y + 6.0
    plot_w = max(20.0, w - left_axis_w - 8.0)
    plot_h = max(20.0, (y + h - 22.0) - plot_y)

    if chart.show_val_axis:
        ticks = 4
        ax_font = intern_font_spec("sans", 7.0, False, False, False, False, MID_GRAY)
        for t in range(ticks + 1):
            frac = t / ticks
            gy = plot_y + plot_h * (1.0 - frac)
            gval = v_min + v_span * frac
            cmds.append(DrawLine(x1=plot_x, y1=gy, x2=plot_x + plot_w, y2=gy, color=LIGHT_BORDER, width=0.5))
            lbl = f"{gval:.0f}%" if is_pct_stacked else (f"{gval:,.0f}" if abs(gval) >= 10 or gval == 0 else f"{gval:.1f}")
            cmds.append(
                DrawTextBox(
                    x=x + 2.0,
                    y=gy - 6.0,
                    width=left_axis_w - 4.0,
                    height=12.0,
                    paragraphs=[TextParagraph(spans=(TextSpan(text=lbl, font=ax_font),), align="right", space_after_pt=0.0)],
                    padding_right=2.0,
                )
            )

    group_w = plot_w / n_cats
    zero_y = plot_y + plot_h * (1.0 - _clamp_ratio(0.0))
    cat_font_v = intern_font_spec("sans", 8.0, False, False, False, False, DARK_GRAY)

    if chart.chart_type == "column":
        if is_stacked:
            bar_w = group_w * 0.62
            for c_idx in range(n_cats):
                bx = plot_x + c_idx * group_w + (group_w - bar_w) * 0.5
                cur_pos = 0.0
                cur_neg = 0.0
                for s_idx, ser in enumerate(chart.series):
                    val = norm_matrix[s_idx][c_idx]
                    if abs(val) <= 1e-9:
                        continue
                    if val >= 0.0:
                        b_start, b_end = cur_pos, cur_pos + val
                        cur_pos = b_end
                    else:
                        b_start, b_end = cur_neg, cur_neg + val
                        cur_neg = b_end

                    y0 = plot_y + plot_h * (1.0 - _clamp_ratio(b_start))
                    y1 = plot_y + plot_h * (1.0 - _clamp_ratio(b_end))
                    top_y = min(y0, y1)
                    bh = abs(y1 - y0)
                    col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]

                    if not ser.no_fill and bh > 0.3:
                        cmds.append(DrawRect(x=bx, y=top_y, width=bar_w, height=bh, fill=col))

                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        dl_txt = f"{val:.0f}%" if (is_pct_stacked and "%" not in dl.text) else dl.text
                        if dl.position == "ctr" and bh >= 12.0 and not ser.no_fill:
                            ly = top_y + bh * 0.5 - 6.0
                            fg_c = dl.color or _contrast_label_color(col)
                        elif dl.position == "inEnd" and bh >= 12.0:
                            ly = (top_y + bh - 13.0) if val < 0.0 else (top_y + 2.0)
                            fg_c = dl.color or (_contrast_label_color(col) if not ser.no_fill else BLACK)
                        else:
                            ly = (top_y + bh + 2.0) if val < 0.0 else max(cur_y - 2.0, top_y - 13.0)
                            fg_c = dl.color or BLACK
                        cmds.append(
                            DrawTextBox(
                                x=bx - 4.0,
                                y=ly,
                                width=bar_w + 8.0,
                                height=13.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=(TextSpan(text=dl_txt, font=intern_font_spec("sans", 8.0, dl.bold, False, False, False, fg_c)),),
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
                    val = norm_matrix[s_idx][c_idx]
                    val_y = plot_y + plot_h * (1.0 - _clamp_ratio(val))
                    top_y = min(zero_y, val_y)
                    bh = abs(zero_y - val_y)
                    if not ser.no_fill and bh > 0.4:
                        col = ser.point_colors.get(c_idx) or ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
                        cmds.append(DrawRect(x=gx + s_idx * bar_w, y=top_y, width=max(2.0, bar_w - 1.5), height=bh, fill=col, corner_radius=1.0))
                    if c_idx in ser.data_labels:
                        dl = ser.data_labels[c_idx]
                        if dl.position == "inEnd" and bh >= 13.0:
                            ly = (top_y + bh - 13.0) if val < 0.0 else (top_y + 2.0)
                        else:
                            ly = (top_y + bh + 2.0) if val < 0.0 else max(cur_y - 2.0, top_y - 13.0)
                        cmds.append(
                            DrawTextBox(
                                x=gx + s_idx * bar_w - 6.0,
                                y=ly,
                                width=bar_w + 12.0,
                                height=13.0,
                                paragraphs=[
                                    TextParagraph(
                                        spans=(TextSpan(text=dl.text, font=intern_font_spec("sans", 8.0, dl.bold, False, False, False, dl.color or BLACK)),),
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
                    paragraphs=[TextParagraph(spans=(TextSpan(text=str(cats[c_idx]), font=cat_font_v),), align="center", space_after_pt=0.0)],
                    padding_left=1.0,
                    padding_right=1.0,
                )
            )

    elif chart.chart_type == "line":
        running_pos = [0.0] * n_cats
        running_neg = [0.0] * n_cats
        for s_idx, ser in enumerate(chart.series):
            col = ser.color or CHART_PALETTE[s_idx % len(CHART_PALETTE)]
            pts: list[tuple[float, float]] = []
            for c_idx in range(n_cats):
                v = norm_matrix[s_idx][c_idx]
                if is_stacked:
                    if v >= 0.0:
                        running_pos[c_idx] += v
                        plot_v = running_pos[c_idx]
                    else:
                        running_neg[c_idx] += v
                        plot_v = running_neg[c_idx]
                else:
                    plot_v = v
                px = plot_x + (c_idx + 0.5) * group_w
                py = plot_y + plot_h * (1.0 - _clamp_ratio(plot_v))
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
                    paragraphs=[TextParagraph(spans=(TextSpan(text=str(cats[c_idx]), font=cat_font_v),), align="center", space_after_pt=0.0)],
                )
            )

    cmds.append(DrawLine(x1=plot_x, y1=zero_y, x2=plot_x + plot_w, y2=zero_y, color=MID_GRAY, width=0.8))
    return cmds
