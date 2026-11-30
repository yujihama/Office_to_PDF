"""Shared OpenXML utilities: theme color resolution, unit conversions, and CJK line-breaking."""

from __future__ import annotations

import colorsys
import re
from typing import Callable, Optional
from lxml import etree

from .ir import ColorRGBA, FontRole, FontSpec, TextParagraph, TextSpan

EMU_PER_PT = 12700.0
TWIPS_PER_PT = 20.0

NS = {
    "a": "http://schemas.openxmlformats.org/drawingml/2006/main",
    "r": "http://schemas.openxmlformats.org/officeDocument/2006/relationships",
    "w": "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
    "p": "http://schemas.openxmlformats.org/presentationml/2006/main",
    "c": "http://schemas.openxmlformats.org/drawingml/2006/chart",
}

DEFAULT_OFFICE_THEME: dict[str, str] = {
    "dk1": "000000",
    "lt1": "FFFFFF",
    "dk2": "1F497D",
    "lt2": "EEECE1",
    "accent1": "4472C4",
    "accent2": "ED7D31",
    "accent3": "A5A5A5",
    "accent4": "FFC000",
    "accent5": "5B9BD5",
    "accent6": "70AD47",
    "hlink": "0563C1",
    "folHlink": "954F72",
    "tx1": "000000",
    "tx2": "1F497D",
    "bg1": "FFFFFF",
    "bg2": "EEECE1",
}

SCHEME_ALIASES: dict[str, str] = {
    "tx1": "dk1",
    "tx2": "dk2",
    "bg1": "lt1",
    "bg2": "lt2",
}

# Japanese Kinsoku Shori character sets
KINSOKU_NO_START = set(
    "、。，．・：；？！゛゜´｀¨＾￣＿ヽヾゝゞ〃仝々〆〇ー—‐／＼〜‖｜…‥"
    "’”）〕］｝〉》」』】°′″℃％‰!%),.:;?]}¢°·'\"†‡›℃∶、。〃〆〕〗〞﹚﹜！＂％＇），．：；？］｝～"
    "ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ"
)
KINSOKU_NO_END = set("（〔［｛〈《「『【‘“$([{£¥'\"‹〘〖〝﹙﹛＄（［｛￡￥")

SERIF_HINTS = ("mincho", "明朝", "serif", "times", "georgia", "cambria", "garamond", "yu mincho", "ms mincho")
MONO_HINTS = ("mono", "consolas", "courier", "menlo", "fira code", "等幅", "gothic mono")


def emu_to_pt(emu: Optional[int | float]) -> float:
    if emu is None:
        return 0.0
    return float(emu) / EMU_PER_PT


def twips_to_pt(twips: Optional[int | float]) -> float:
    if twips is None:
        return 0.0
    return float(twips) / TWIPS_PER_PT


def classify_font_role(family_name: Optional[str]) -> FontRole:
    if not family_name:
        return "sans"
    low = family_name.lower()
    if any(k in low for k in MONO_HINTS):
        return "mono"
    if any(k in low for k in SERIF_HINTS):
        return "serif"
    return "sans"


def extract_theme_colors_from_xml(theme_xml_bytes: bytes) -> dict[str, str]:
    """Parse `<a:clrScheme>` from an OpenXML `theme1.xml` payload."""
    palette = dict(DEFAULT_OFFICE_THEME)
    try:
        root = etree.fromstring(theme_xml_bytes)
        clr_scheme = root.find(".//a:clrScheme", namespaces=NS)
        if clr_scheme is None:
            return palette
        for child in clr_scheme:
            tag = etree.QName(child).localname
            srgb = child.find("a:srgbClr", namespaces=NS)
            if srgb is not None and srgb.get("val"):
                palette[tag] = srgb.get("val", "000000")
            else:
                sys_clr = child.find("a:sysClr", namespaces=NS)
                if sys_clr is not None:
                    palette[tag] = sys_clr.get("lastClr") or sys_clr.get("val") or "000000"
        palette["tx1"] = palette.get("dk1", "000000")
        palette["tx2"] = palette.get("dk2", "1F497D")
        palette["bg1"] = palette.get("lt1", "FFFFFF")
        palette["bg2"] = palette.get("lt2", "EEECE1")
    except Exception:
        pass
    return palette


def apply_luminance_mod_off(
    base: ColorRGBA,
    lum_mod: Optional[float] = None,
    lum_off: Optional[float] = None,
    tint: Optional[float] = None,
    shade: Optional[float] = None,
    alpha: Optional[float] = None,
) -> ColorRGBA:
    """Apply DrawingML `lumMod`, `lumOff`, `tint`, `shade`, and `alpha` modifiers."""
    r, g, b, a = base.r, base.g, base.b, base.a
    if lum_mod is not None or lum_off is not None:
        h, l, s = colorsys.rgb_to_hls(r, g, b)
        if lum_mod is not None:
            l = l * lum_mod
        if lum_off is not None:
            l = l + lum_off
        l = max(0.0, min(1.0, l))
        r, g, b = colorsys.hls_to_rgb(h, l, s)
    if tint is not None:
        # OpenXML tint moves color toward white
        if tint >= 0:
            r = r + (1.0 - r) * (1.0 - tint) if tint <= 1.0 else r
        else:
            r = r * (1.0 + tint)
    if shade is not None:
        r *= shade
        g *= shade
        b *= shade
    if alpha is not None:
        a = max(0.0, min(1.0, alpha))
    return ColorRGBA(max(0.0, min(1.0, r)), max(0.0, min(1.0, g)), max(0.0, min(1.0, b)), a)


def resolve_drawingml_color(elem: Optional[etree._Element], theme: dict[str, str]) -> Optional[ColorRGBA]:
    """Resolve `<a:solidFill>` or color parent containing `<a:srgbClr>` or `<a:schemeClr>`."""
    if elem is None:
        return None
    srgb = elem.find("a:srgbClr", namespaces=NS)
    clr_node = srgb
    base_hex: Optional[str] = None
    if srgb is not None and srgb.get("val"):
        base_hex = srgb.get("val")
    else:
        scheme = elem.find("a:schemeClr", namespaces=NS)
        if scheme is not None and scheme.get("val"):
            clr_node = scheme
            key = scheme.get("val", "")
            base_hex = theme.get(key) or theme.get(SCHEME_ALIASES.get(key, ""), "000000")
        else:
            prst = elem.find("a:prstClr", namespaces=NS)
            if prst is not None and prst.get("val"):
                clr_node = prst
                prst_map = {
                    "white": "FFFFFF",
                    "black": "000000",
                    "red": "FF0000",
                    "blue": "0000FF",
                    "green": "008000",
                    "yellow": "FFFF00",
                    "gray": "808080",
                    "lightGray": "D3D3D3",
                    "darkGray": "A9A9A9",
                }
                base_hex = prst_map.get(prst.get("val", ""), "000000")

    if not base_hex or clr_node is None:
        return None

    base = ColorRGBA.from_hex(base_hex)
    lum_mod_el = clr_node.find("a:lumMod", namespaces=NS)
    lum_off_el = clr_node.find("a:lumOff", namespaces=NS)
    shade_el = clr_node.find("a:shade", namespaces=NS)
    alpha_el = clr_node.find("a:alpha", namespaces=NS)

    lum_mod = int(lum_mod_el.get("val")) / 100000.0 if lum_mod_el is not None and lum_mod_el.get("val") else None
    lum_off = int(lum_off_el.get("val")) / 100000.0 if lum_off_el is not None and lum_off_el.get("val") else None
    shade = int(shade_el.get("val")) / 100000.0 if shade_el is not None and shade_el.get("val") else None
    alpha = int(alpha_el.get("val")) / 100000.0 if alpha_el is not None and alpha_el.get("val") else None

    # OpenXML <a:tint val="60000"/> keeps 60% color + 40% white in DrawingML
    tint_el = clr_node.find("a:tint", namespaces=NS)
    if tint_el is not None and tint_el.get("val"):
        t_val = int(tint_el.get("val")) / 100000.0
        base = ColorRGBA(
            1.0 - (1.0 - base.r) * t_val,
            1.0 - (1.0 - base.g) * t_val,
            1.0 - (1.0 - base.b) * t_val,
            base.a,
        )

    return apply_luminance_mod_off(base, lum_mod=lum_mod, lum_off=lum_off, shade=shade, alpha=alpha)


def apply_excel_tint(rgb_hex: str, tint: float) -> ColorRGBA:
    """Apply SpreadsheetML tint (-1.0..1.0) to a base hex color."""
    base = ColorRGBA.from_hex(rgb_hex[-6:])
    if abs(tint) < 1e-5:
        return base
    h, l, s = colorsys.rgb_to_hls(base.r, base.g, base.b)
    if tint < 0:
        l = l * (1.0 + tint)
    else:
        l = l * (1.0 - tint) + tint
    r, g, b = colorsys.hls_to_rgb(h, max(0.0, min(1.0, l)), s)
    return ColorRGBA(r, g, b, 1.0)


# --- Tokenization & CJK Kinsoku Line Wrapping ---

_TOKEN_RE = re.compile(
    r"(\n|[ \t]+|[A-Za-z0-9_@./:#$%&*+=~^-]+|[\u4e00-\u9fff\u3040-\u30ff\uff00-\uffef\u3000-\u303f]|.)",
    re.DOTALL,
)


@staticmethod
def _is_cjk_char(ch: str) -> bool:
    if not ch:
        return False
    cp = ord(ch[0])
    return (
        0x3000 <= cp <= 0x30FF
        or 0x3400 <= cp <= 0x4DBF
        or 0x4E00 <= cp <= 0x9FFF
        or 0xF900 <= cp <= 0xFAFF
        or 0xFF00 <= cp <= 0xFFEF
    )


MeasureFunc = Callable[[str, FontSpec], float]


def default_heuristic_measure(text: str, font: FontSpec) -> float:
    """Fast fallback width estimator when no native font surface is passed."""
    total = 0.0
    for ch in text:
        cp = ord(ch)
        if cp < 128:
            if ch in "ilI.,:;|! ":
                w = 0.30
            elif ch in "mwMW@%":
                w = 0.82
            else:
                w = 0.56
        elif 0xFF61 <= cp <= 0xFF9F:
            w = 0.52
        else:
            w = 1.00
        total += w * font.size_pt
    if font.bold:
        total *= 1.04
    return total


def wrap_paragraph_runs(
    para: TextParagraph,
    max_width_pt: float,
    measure_fn: MeasureFunc = default_heuristic_measure,
    font_scale: float = 1.0,
) -> list[list[TextSpan]]:
    """Wrap rich `TextParagraph` spans into visual lines honoring Latin words & Japanese Kinsoku."""
    avail_first = max(8.0, max_width_pt - para.indent_left_pt - para.indent_right_pt - para.first_line_indent_pt)
    avail_next = max(8.0, max_width_pt - para.indent_left_pt - para.indent_right_pt)
    if para.bullet_prefix:
        bullet_font = para.spans[0].font if para.spans else FontSpec(size_pt=10.5 * font_scale)
        scaled_bf = FontSpec(
            role=bullet_font.role,
            size_pt=bullet_font.size_pt * font_scale,
            bold=bullet_font.bold,
            color=bullet_font.color,
        )
        b_w = measure_fn(para.bullet_prefix + " ", scaled_bf)
        avail_first = max(8.0, avail_first - b_w)
        avail_next = max(8.0, avail_next - b_w)

    # Flatten into atomic (token, scaled_span_template) units
    tokens: list[tuple[str, TextSpan]] = []
    for sp in para.spans:
        if not sp.text:
            continue
        scaled_font = (
            sp.font
            if abs(font_scale - 1.0) < 1e-4
            else FontSpec(
                role=sp.font.role,
                size_pt=sp.font.size_pt * font_scale,
                bold=sp.font.bold,
                italic=sp.font.italic,
                underline=sp.font.underline,
                strike=sp.font.strike,
                color=sp.font.color,
                family_hint=sp.font.family_hint,
            )
        )
        tmpl = TextSpan(text="", font=scaled_font, highlight=sp.highlight, link_url=sp.link_url)
        for m in _TOKEN_RE.finditer(sp.text):
            tokens.append((m.group(0), tmpl))

    # Merge Kinsoku punctuation onto its adjacent token so line-breaks respect Japanese typography
    merged_tokens: list[tuple[str, TextSpan]] = []
    idx = 0
    while idx < len(tokens):
        tok, tmpl = tokens[idx]
        if tok == "\n":
            merged_tokens.append((tok, tmpl))
            idx += 1
            continue
        # Attach leading no-end opening brackets to next token if same style
        if len(tok) == 1 and tok in KINSOKU_NO_END and idx + 1 < len(tokens) and tokens[idx + 1][0] != "\n":
            nxt_tok, nxt_tmpl = tokens[idx + 1]
            if nxt_tmpl.font == tmpl.font:
                tokens[idx + 1] = (tok + nxt_tok, nxt_tmpl)
                idx += 1
                continue
        # Attach trailing no-start punctuation to previous token if same style
        if len(tok) == 1 and tok in KINSOKU_NO_START and merged_tokens and merged_tokens[-1][0] != "\n":
            prev_tok, prev_tmpl = merged_tokens[-1]
            if prev_tmpl.font == tmpl.font and len(prev_tok) <= 24:
                merged_tokens[-1] = (prev_tok + tok, prev_tmpl)
                idx += 1
                continue
        merged_tokens.append((tok, tmpl))
        idx += 1

    if not merged_tokens:
        default_font = para.spans[0].font if para.spans else FontSpec(size_pt=10.5 * font_scale)
        return [[TextSpan(text="", font=default_font)]]

    lines: list[list[TextSpan]] = []
    cur_line: list[TextSpan] = []
    cur_w = 0.0
    cur_limit = avail_first

    def flush_line() -> None:
        nonlocal cur_line, cur_w, cur_limit
        # Trim trailing spaces on wrapped lines
        if cur_line and cur_line[-1].text.endswith(" "):
            stripped = cur_line[-1].text.rstrip(" ")
            cur_line[-1] = TextSpan(
                text=stripped,
                font=cur_line[-1].font,
                highlight=cur_line[-1].highlight,
                link_url=cur_line[-1].link_url,
            )
        lines.append(cur_line if cur_line else [TextSpan(text="", font=merged_tokens[0][1].font)])
        cur_line = []
        cur_w = 0.0
        cur_limit = avail_next

    def append_piece(piece: str, tmpl: TextSpan) -> None:
        if cur_line and cur_line[-1].font == tmpl.font and cur_line[-1].highlight == tmpl.highlight and cur_line[-1].link_url == tmpl.link_url:
            cur_line[-1] = TextSpan(
                text=cur_line[-1].text + piece,
                font=tmpl.font,
                highlight=tmpl.highlight,
                link_url=tmpl.link_url,
            )
        else:
            cur_line.append(TextSpan(text=piece, font=tmpl.font, highlight=tmpl.highlight, link_url=tmpl.link_url))

    for tok, tmpl in merged_tokens:
        if tok == "\n":
            flush_line()
            continue
        if not cur_line and tok.strip(" ") == "":
            continue
        w = measure_fn(tok, tmpl.font)
        if cur_w + w <= cur_limit or (not cur_line and w <= cur_limit):
            append_piece(tok, tmpl)
            cur_w += w
        elif w > cur_limit:
            # Long single token (e.g. URL or unspaced string): break character by character
            if cur_line:
                flush_line()
            for ch in tok:
                cw = measure_fn(ch, tmpl.font)
                if cur_line and cur_w + cw > cur_limit:
                    flush_line()
                append_piece(ch, tmpl)
                cur_w += cw
        else:
            flush_line()
            if tok.strip(" ") != "":
                append_piece(tok, tmpl)
                cur_w = w

    if cur_line or not lines:
        flush_line()

    return lines


def measure_paragraph_height(
    para: TextParagraph,
    max_width_pt: float,
    measure_fn: MeasureFunc = default_heuristic_measure,
    font_scale: float = 1.0,
) -> tuple[float, list[list[TextSpan]]]:
    """Return `(total_height_pt_including_spacing, wrapped_lines)`."""
    lines = wrap_paragraph_runs(para, max_width_pt, measure_fn=measure_fn, font_scale=font_scale)
    content_h = 0.0
    for ln in lines:
        max_sz = max((sp.font.size_pt for sp in ln), default=10.5 * font_scale)
        content_h += max_sz * para.line_height_mult
    total_h = para.space_before_pt * font_scale + content_h + para.space_after_pt * font_scale
    return total_h, lines
