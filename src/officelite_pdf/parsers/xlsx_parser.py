"""SpreadsheetML (`.xlsx`) print-paginated layout parser -> `PageIR` stream."""

from __future__ import annotations

import datetime as dt
from io import BytesIO
from typing import Any, BinaryIO, Iterator, Optional
import zipfile

import openpyxl
from openpyxl.utils import column_index_from_string, get_column_letter

from ..formula_eval import SheetFormulaEvaluator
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
    VAlign,
)
from ..ooxml_utils import (
    DEFAULT_OFFICE_THEME,
    MeasureFunc,
    apply_excel_tint,
    classify_font_role,
    default_heuristic_measure,
    extract_theme_colors_from_xml,
    measure_paragraph_height,
)

THEME_INDEX_KEYS = ["lt1", "dk1", "lt2", "dk2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6", "hlink", "folHlink"]


def parse_xlsx_pages(
    source: str | bytes | BinaryIO,
    measure_fn: MeasureFunc = default_heuristic_measure,
    show_gridlines: bool = True,
) -> Iterator[PageIR]:
    """Stream worksheets from `.xlsx` as print-paginated `PageIR` objects."""
    if isinstance(source, bytes):
        raw_bytes = source
    elif isinstance(source, str):
        with open(source, "rb") as fh:
            raw_bytes = fh.read()
    else:
        pos = source.tell()
        raw_bytes = source.read()
        source.seek(pos)

    theme = _read_xlsx_theme(raw_bytes)
    wb_formula = openpyxl.load_workbook(BytesIO(raw_bytes), data_only=False)
    wb_cached = openpyxl.load_workbook(BytesIO(raw_bytes), data_only=True)

    # Build sparse raw & cached maps only for non-empty cells so formula evaluation is O(non-empty)
    sheets_raw: dict[str, dict[tuple[int, int], Any]] = {}
    sheets_cached: dict[str, dict[tuple[int, int], Any]] = {}
    sheet_bounds: dict[str, tuple[int, int, int, int]] = {}

    for name in wb_formula.sheetnames:
        ws_f = wb_formula[name]
        ws_c = wb_cached[name]
        if ws_f.sheet_state != "visible":
            continue
        raw_map: dict[tuple[int, int], Any] = {}
        cached_map: dict[tuple[int, int], Any] = {}
        min_r, min_c, max_r, max_c = 10**9, 10**9, 0, 0

        for row in ws_f.iter_rows():
            for cell in row:
                v = cell.value
                has_fill = bool(cell.fill and cell.fill.fill_type and cell.fill.fill_type != "none")
                has_bdr = _cell_has_any_border(cell)
                if v is not None or has_fill or has_bdr:
                    r, c = cell.row, cell.column
                    if v is not None:
                        raw_map[(r, c)] = v
                        cv = ws_c.cell(row=r, column=c).value
                        if cv is not None:
                            cached_map[(r, c)] = cv
                    min_r = min(min_r, r)
                    min_c = min(min_c, c)
                    max_r = max(max_r, r)
                    max_c = max(max_c, c)

        for mr in ws_f.merged_cells.ranges:
            if max_r > 0:
                min_r = min(min_r, mr.min_row)
                min_c = min(min_c, mr.min_col)
                max_r = max(max_r, mr.max_row)
                max_c = max(max_c, mr.max_col)

        sheets_raw[name] = raw_map
        sheets_cached[name] = cached_map
        if max_r > 0 and max_c > 0:
            sheet_bounds[name] = (min_r, min_c, max_r, max_c)

    evaluator = SheetFormulaEvaluator(sheets_raw, sheets_cached)

    for sheet_name in wb_formula.sheetnames:
        ws = wb_formula[sheet_name]
        if ws.sheet_state != "visible" or sheet_name not in sheet_bounds:
            continue
        bounds = sheet_bounds[sheet_name]
        for pg in _paginate_worksheet(ws, sheet_name, bounds, evaluator, theme, measure_fn, show_gridlines):
            yield pg

    wb_formula.close()
    wb_cached.close()


def _read_xlsx_theme(raw_bytes: bytes) -> dict[str, str]:
    try:
        with zipfile.ZipFile(BytesIO(raw_bytes), "r") as zf:
            if "xl/theme/theme1.xml" in zf.namelist():
                return extract_theme_colors_from_xml(zf.read("xl/theme/theme1.xml"))
    except Exception:
        pass
    return dict(DEFAULT_OFFICE_THEME)


def _paginate_worksheet(
    ws,
    sheet_name: str,
    bounds: tuple[int, int, int, int],
    evaluator: SheetFormulaEvaluator,
    theme: dict[str, str],
    measure_fn: MeasureFunc,
    show_gridlines: bool,
) -> Iterator[PageIR]:
    min_r, min_c, max_r, max_c = bounds

    # Column widths in PDF points (1 Excel char width ~ 6.1pt + 4pt padding)
    col_widths_raw: dict[int, float] = {}
    for c in range(min_c, max_c + 1):
        letter = get_column_letter(c)
        cd = ws.column_dimensions.get(letter)
        if cd and cd.hidden:
            col_widths_raw[c] = 0.0
        elif cd and cd.width:
            col_widths_raw[c] = max(24.0, float(cd.width) * 6.0 + 4.0)
        else:
            col_widths_raw[c] = 62.0

    # Auto-widen unstyled narrow columns slightly if numeric/date values would clip
    merged_Spans: dict[tuple[int, int], tuple[int, int]] = {}
    merged_skip: set[tuple[int, int]] = set()
    for mr in ws.merged_cells.ranges:
        merged_Spans[(mr.min_row, mr.min_col)] = (mr.max_row - mr.min_row + 1, mr.max_col - mr.min_col + 1)
        for rr in range(mr.min_row, mr.max_row + 1):
            for cc in range(mr.min_col, mr.max_col + 1):
                if (rr, cc) != (mr.min_row, mr.min_col):
                    merged_skip.add((rr, cc))

    formatted_cells: dict[tuple[int, int], tuple[str, FontSpec, HAlign, VAlign, Optional[ColorRGBA], bool]] = {}
    for r in range(min_r, max_r + 1):
        for c in range(min_c, max_c + 1):
            if (r, c) in merged_skip or col_widths_raw.get(c, 0.0) <= 0.0:
                continue
            cell = ws.cell(row=r, column=c)
            val = evaluator.get_value(sheet_name, r, c)
            disp_str, is_num, neg_red = _format_excel_value(val, cell.number_format)
            bg = _resolve_excel_fill(cell.fill, theme)
            f_spec = _resolve_excel_font(cell.font, theme, bg, neg_red)
            h_align: HAlign = "right" if is_num else "left"
            v_align: VAlign = "middle"
            wrap = False
            if cell.alignment:
                if cell.alignment.horizontal in ("center", "centerContinuous"):
                    h_align = "center"
                elif cell.alignment.horizontal == "right":
                    h_align = "right"
                elif cell.alignment.horizontal == "left":
                    h_align = "left"
                if cell.alignment.vertical == "top":
                    v_align = "top"
                elif cell.alignment.vertical == "bottom":
                    v_align = "bottom"
                wrap = bool(cell.alignment.wrap_text) or ("\n" in disp_str)

            formatted_cells[(r, c)] = (disp_str, f_spec, h_align, v_align, bg, wrap)
            # Expand column width slightly for non-wrapped single cells so numbers never show ###
            if (r, c) not in merged_Spans and not wrap and disp_str:
                needed_w = measure_fn(disp_str, f_spec) + 10.0
                if needed_w > col_widths_raw[c] and col_widths_raw[c] < 155.0:
                    col_widths_raw[c] = min(165.0, needed_w)

    total_grid_w = sum(col_widths_raw.values())

    # Page orientation: explicit landscape OR auto-landscape when table exceeds A4 portrait width
    explicit_orient = getattr(ws.page_setup, "orientation", None)
    use_landscape = explicit_orient == "landscape" or (explicit_orient != "portrait" and total_grid_w > 500.0)
    page_w, page_h = (841.89, 595.28) if use_landscape else (595.28, 841.89)
    margin_x = 34.0
    margin_top = 42.0
    margin_bottom = 34.0
    avail_w = page_w - margin_x * 2.0
    avail_h = page_h - margin_top - margin_bottom

    # Fit-to-width scale factor (down to 0.64x readability floor; wider sheets tile horizontally)
    scale = 1.0
    if total_grid_w > avail_w and total_grid_w > 0:
        fit_ratio = avail_w / total_grid_w
        if fit_ratio >= 0.62:
            scale = fit_ratio

    col_widths = {c: w * scale for c, w in col_widths_raw.items()}

    # Row heights after scaling & wrapped text measurement
    row_heights: dict[int, float] = {}
    for r in range(min_r, max_r + 1):
        rd = ws.row_dimensions.get(r)
        if rd and rd.hidden:
            row_heights[r] = 0.0
            continue
        base_rh = (float(rd.height) if (rd and rd.height) else 19.5) * scale
        max_cell_h = max(14.0 * scale, base_rh)
        for c in range(min_c, max_c + 1):
            if (r, c) not in formatted_cells:
                continue
            disp_str, f_spec, h_align, _, _, wrap = formatted_cells[(r, c)]
            if not disp_str:
                continue
            span_r, span_c = merged_Spans.get((r, c), (1, 1))
            if span_r > 1:
                continue
            cw = sum(col_widths.get(cc, 0.0) for cc in range(c, min(max_c + 1, c + span_c)))
            scaled_f = FontSpec(
                role=f_spec.role,
                size_pt=max(6.5, f_spec.size_pt * scale),
                bold=f_spec.bold,
                italic=f_spec.italic,
                underline=f_spec.underline,
                color=f_spec.color,
            )
            if wrap or len(disp_str) > 18:
                tp = TextParagraph(spans=[TextSpan(text=disp_str, font=scaled_f)], align=h_align, line_height_mult=1.22, space_after_pt=0.0)
                ph, _ = measure_paragraph_height(tp, max(10.0, cw - 6.0), measure_fn=measure_fn)
                max_cell_h = max(max_cell_h, ph + 5.0 * scale)
        row_heights[r] = max_cell_h

    # Partition columns into horizontal slices that fit `avail_w`
    visible_cols = [c for c in range(min_c, max_c + 1) if col_widths.get(c, 0.0) > 0.0]
    col_slices: list[list[int]] = []
    cur_cols: list[int] = []
    cur_cw = 0.0
    for c in visible_cols:
        w = col_widths[c]
        if cur_cols and cur_cw + w > avail_w + 0.5:
            col_slices.append(cur_cols)
            cur_cols = [c]
            cur_cw = w
        else:
            cur_cols.append(c)
            cur_cw += w
    if cur_cols:
        col_slices.append(cur_cols)

    # Partition rows into vertical slices that fit `avail_h`
    visible_rows = [r for r in range(min_r, max_r + 1) if row_heights.get(r, 0.0) > 0.0]
    header_rows: list[int] = [visible_rows[0]] if len(visible_rows) > 1 else []
    header_h = sum(row_heights[r] for r in header_rows)

    row_slices: list[list[int]] = []
    cur_rows: list[int] = []
    cur_rh = 0.0
    for r in visible_rows:
        rh = row_heights[r]
        if cur_rows and cur_rh + rh > avail_h:
            row_slices.append(cur_rows)
            cur_rows = list(header_rows) + ([r] if r not in header_rows else [])
            cur_rh = header_h + (rh if r not in header_rows else 0.0)
        else:
            cur_rows.append(r)
            cur_rh += rh
    if cur_rows:
        row_slices.append(cur_rows)

    page_seq = 0
    total_pages_for_sheet = len(row_slices) * len(col_slices)

    for r_slice in row_slices:
        for c_slice in col_slices:
            page_seq += 1
            cmds: list[DrawCommand] = []

            # Sheet title header bar
            hdr_label = f"{sheet_name}" + (f"  ({page_seq}/{total_pages_for_sheet})" if total_pages_for_sheet > 1 else "")
            cmds.append(
                DrawTextBox(
                    x=margin_x,
                    y=15.0,
                    width=avail_w,
                    height=18.0,
                    paragraphs=[
                        TextParagraph(
                            spans=[TextSpan(text=hdr_label, font=FontSpec(size_pt=9.5, bold=True, color=DARK_GRAY))],
                            align="left",
                            space_after_pt=0.0,
                        )
                    ],
                    padding_left=0.0,
                )
            )
            cmds.append(DrawLine(x1=margin_x, y1=34.0, x2=margin_x + avail_w, y2=34.0, color=LIGHT_BORDER, width=0.6))

            col_x_map: dict[int, float] = {}
            pen_x = margin_x
            for c in c_slice:
                col_x_map[c] = pen_x
                pen_x += col_widths[c]

            row_y_map: dict[int, float] = {}
            pen_y = margin_top
            for r in r_slice:
                row_y_map[r] = pen_y
                pen_y += row_heights[r]

            c_set = set(c_slice)
            r_set = set(r_slice)

            # Pass 1: Fills, Gridlines, Text
            for r in r_slice:
                for c in c_slice:
                    if (r, c) in merged_skip:
                        continue
                    span_r, span_c = merged_Spans.get((r, c), (1, 1))
                    cx = col_x_map[c]
                    cy = row_y_map[r]
                    cw = sum(col_widths[cc] for cc in range(c, c + span_c) if cc in c_set)
                    ch = sum(row_heights[rr] for rr in range(r, r + span_r) if rr in r_set)

                    cell_info = formatted_cells.get((r, c))
                    bg = cell_info[4] if cell_info else None
                    grid_stroke = ColorRGBA(0.88, 0.90, 0.93, 1.0) if show_gridlines else None

                    if bg is not None or grid_stroke is not None:
                        cmds.append(DrawRect(x=cx, y=cy, width=cw, height=ch, fill=bg, stroke=grid_stroke, stroke_width=0.35))

                    # Explicit cell borders
                    cell_obj = ws.cell(row=r, column=c)
                    _emit_excel_borders(cell_obj, ws, r, c, span_r, span_c, cx, cy, cw, ch, theme, cmds)

                    if cell_info and cell_info[0]:
                        disp_str, f_spec, h_align, v_align, _, _ = cell_info
                        scaled_f = FontSpec(
                            role=f_spec.role,
                            size_pt=max(6.5, f_spec.size_pt * scale),
                            bold=f_spec.bold,
                            italic=f_spec.italic,
                            underline=f_spec.underline,
                            color=f_spec.color,
                        )
                        cmds.append(
                            DrawTextBox(
                                x=cx,
                                y=cy,
                                width=cw,
                                height=ch,
                                paragraphs=[
                                    TextParagraph(
                                        spans=[TextSpan(text=disp_str, font=scaled_f)],
                                        align=h_align,
                                        line_height_mult=1.20,
                                        space_after_pt=0.0,
                                    )
                                ],
                                valign=v_align,
                                padding_top=2.0 * scale,
                                padding_bottom=2.0 * scale,
                                padding_left=3.5 * scale,
                                padding_right=3.5 * scale,
                                clip=True,
                                shrink_to_fit=True,
                            )
                        )

            # Embedded worksheet images on first page of sheet
            if page_seq == 1 and getattr(ws, "_images", None):
                for img in ws._images:
                    try:
                        blob = img._data()
                        iw = float(getattr(img, "width", 180)) * 0.75 * scale
                        ih = float(getattr(img, "height", 120)) * 0.75 * scale
                        anc_col = min_c
                        anc_row = min_r
                        if hasattr(img.anchor, "_from"):
                            anc_col = img.anchor._from.col + 1
                            anc_row = img.anchor._from.row + 1
                        ix = col_x_map.get(anc_col, margin_x)
                        iy = row_y_map.get(anc_row, margin_top)
                        cmds.append(DrawImage(x=ix, y=iy, width=iw, height=ih, image_bytes=blob))
                    except Exception:
                        pass

            yield PageIR(
                width_pt=page_w,
                height_pt=page_h,
                background=WHITE,
                commands=cmds,
                label=f"{sheet_name} ({page_seq})",
            )


def _cell_has_any_border(cell) -> bool:
    b = cell.border
    if not b:
        return False
    return any(
        getattr(side, "style", None) not in (None, "none")
        for side in (b.left, b.right, b.top, b.bottom)
        if side is not None
    )


def _emit_excel_borders(cell, ws, r: int, c: int, span_r: int, span_c: int, x: float, y: float, w: float, h: float, theme: dict[str, str], cmds: list[DrawCommand]) -> None:
    b = cell.border
    br_cell = ws.cell(row=r + span_r - 1, column=c + span_c - 1) if (span_r > 1 or span_c > 1) else cell
    b_end = br_cell.border

    sides = [
        (b.top if b else None, x, y, x + w, y),
        (b_end.bottom if b_end else None, x, y + h, x + w, y + h),
        (b.left if b else None, x, y, x, y + h),
        (b_end.right if b_end else None, x + w, y, x + w, y + h),
    ]
    for side, x1, y1, x2, y2 in sides:
        if side is None or not side.style or side.style == "none":
            continue
        col = _resolve_openpyxl_color(side.color, theme) or ColorRGBA(0.35, 0.39, 0.46, 1.0)
        st = side.style
        lw = 1.4 if st in ("medium", "thick", "double") else 0.65
        dash = "dashed" if "dash" in st else ("dotted" if "dot" in st else "solid")
        cmds.append(DrawLine(x1=x1, y1=y1, x2=x2, y2=y2, color=col, width=lw, dash=dash))
        if st == "double":
            off = -1.6 if y1 == y2 else 1.6
            cmds.append(
                DrawLine(
                    x1=x1 + (0.0 if y1 == y2 else off),
                    y1=y1 + (off if y1 == y2 else 0.0),
                    x2=x2 + (0.0 if y1 == y2 else off),
                    y2=y2 + (off if y1 == y2 else 0.0),
                    color=col,
                    width=0.55,
                )
            )


def _resolve_openpyxl_color(c_obj, theme: dict[str, str]) -> Optional[ColorRGBA]:
    if c_obj is None:
        return None
    ctype = getattr(c_obj, "type", None)
    tint = float(getattr(c_obj, "tint", 0.0) or 0.0)
    if ctype == "rgb" and getattr(c_obj, "rgb", None):
        rgb_str = str(c_obj.rgb)
        if rgb_str in ("00000000", "00FFFFFF") and tint == 0.0:
            return None
        if len(rgb_str) >= 6 and all(ch in "0123456789ABCDEFabcdef" for ch in rgb_str[-6:]):
            return apply_excel_tint(rgb_str[-6:], tint)
    elif ctype == "theme" and getattr(c_obj, "theme", None) is not None:
        t_idx = int(c_obj.theme)
        if 0 <= t_idx < len(THEME_INDEX_KEYS):
            base_hex = theme.get(THEME_INDEX_KEYS[t_idx], "000000")
            return apply_excel_tint(base_hex, tint)
    return None


def _resolve_excel_fill(fill, theme: dict[str, str]) -> Optional[ColorRGBA]:
    if fill is None or not fill.fill_type or fill.fill_type == "none":
        return None
    return _resolve_openpyxl_color(fill.fgColor, theme) or _resolve_openpyxl_color(fill.start_color, theme)


def _resolve_excel_font(font, theme: dict[str, str], cell_bg: Optional[ColorRGBA], neg_red: bool) -> FontSpec:
    if neg_red:
        col = ColorRGBA.from_hex("DC2626")
    else:
        col = _resolve_openpyxl_color(font.color if font else None, theme)
        if col is None:
            if cell_bg is not None and (0.2126 * cell_bg.r + 0.7152 * cell_bg.g + 0.0722 * cell_bg.b) < 0.42:
                col = WHITE
            else:
                col = BLACK
    sz = float(font.sz) if (font and font.sz) else 10.0
    return FontSpec(
        role=classify_font_role(font.name if font else None),
        size_pt=sz,
        bold=bool(font and font.bold),
        italic=bool(font and font.italic),
        underline=bool(font and font.underline and font.underline != "none"),
        color=col,
    )


def _format_excel_value(val: Any, num_fmt: Optional[str]) -> tuple[str, bool, bool]:
    """Return `(display_string, is_numeric_right_aligned, is_negative_red)`."""
    if val is None:
        return "", False, False
    if isinstance(val, bool):
        return ("TRUE" if val else "FALSE"), False, False
    if isinstance(val, (dt.datetime, dt.date)):
        if isinstance(val, dt.datetime) and (val.hour or val.minute or val.second):
            return val.strftime("%Y-%m-%d %H:%M"), True, False
        return val.strftime("%Y-%m-%d"), True, False

    if isinstance(val, (int, float)):
        fmt = (num_fmt or "General").strip()
        neg_red = "[Red]" in fmt or "[赤]" in fmt
        sections = fmt.split(";")
        active_fmt = sections[1] if (val < 0 and len(sections) > 1) else sections[0]

        if "%" in active_fmt:
            decimals = active_fmt.split("%")[0].split(".")[1].count("0") if "." in active_fmt.split("%")[0] else 0
            return f"{val * 100:,.{decimals}f}%", True, neg_red and val < 0

        prefix = ""
        if "¥" in active_fmt or "￥" in active_fmt:
            prefix = "¥"
        elif "$" in active_fmt:
            prefix = "$"

        decimals = 0
        if "." in active_fmt:
            dec_part = active_fmt.split(".")[1]
            decimals = sum(1 for ch in dec_part if ch in ("0", "#"))

        use_comma = "," in active_fmt or fmt == "General" and abs(val) >= 1000 and isinstance(val, int)
        use_parens = "(" in active_fmt and ")" in active_fmt and val < 0
        abs_v = abs(val) if (use_parens or (len(sections) > 1 and val < 0 and "-" not in active_fmt)) else val

        if isinstance(val, float) and fmt == "General" and not val.is_integer():
            num_s = f"{val:g}"
        elif use_comma:
            num_s = f"{abs_v:,.{decimals}f}"
        else:
            num_s = f"{abs_v:.{decimals}f}"

        if use_parens:
            return f"({prefix}{num_s})", True, neg_red
        if val < 0 and not num_s.startswith("-") and len(sections) == 1:
            return f"-{prefix}{num_s}", True, neg_red
        return f"{prefix}{num_s}", True, neg_red and val < 0

    return str(val), False, False
