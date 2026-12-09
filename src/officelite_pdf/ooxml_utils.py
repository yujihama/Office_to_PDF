"""Shared OpenXML utilities: theme color resolution, C-fast text sanitization, unit conversions,
and O(N) cached CJK Kinsoku / grapheme-aware line-breaking.
"""

from __future__ import annotations

import colorsys
from functools import lru_cache
import math
import re
import threading
from typing import Callable, Optional
import unicodedata
import weakref

from lxml import etree

from .ir import DEFAULT_FONT_SPEC, ColorRGBA, FontRole, FontSpec, TextParagraph, TextSpan
from .safe_zip import make_safe_xml_parser, sanitize_xml_bytes

EMU_PER_PT = 12700.0
TWIPS_PER_PT = 20.0

A_NS_URI = "http://schemas.openxmlformats.org/drawingml/2006/main"
A_CLRSCHEME_XPATH = f".//{{{A_NS_URI}}}clrScheme"
A_SRGB_TAG = f"{{{A_NS_URI}}}srgbClr"
A_SCHEME_TAG = f"{{{A_NS_URI}}}schemeClr"
A_PRST_TAG = f"{{{A_NS_URI}}}prstClr"
A_SYS_TAG = f"{{{A_NS_URI}}}sysClr"
A_SCRGB_TAG = f"{{{A_NS_URI}}}scrgbClr"
A_HSL_TAG = f"{{{A_NS_URI}}}hslClr"
A_LUM_MOD_TAG = f"{{{A_NS_URI}}}lumMod"
A_LUM_OFF_TAG = f"{{{A_NS_URI}}}lumOff"
A_TINT_TAG = f"{{{A_NS_URI}}}tint"
A_SHADE_TAG = f"{{{A_NS_URI}}}shade"
A_ALPHA_TAG = f"{{{A_NS_URI}}}alpha"
A_SAT_MOD_TAG = f"{{{A_NS_URI}}}satMod"
A_SAT_OFF_TAG = f"{{{A_NS_URI}}}satOff"

NS = {
    "a": A_NS_URI,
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
    "phClr": "accent1",
    "dark1": "dk1",
    "light1": "lt1",
    "dark2": "dk2",
    "light2": "lt2",
    "hyperlink": "hlink",
    "followedHyperlink": "folHlink",
}

SYS_COLOR_FALLBACKS: dict[str, str] = {
    "windowtext": "000000",
    "window": "FFFFFF",
    "buttontext": "000000",
    "buttonface": "F0F0F0",
    "btnface": "F0F0F0",
    "btntext": "000000",
    "captiontext": "000000",
    "activecaption": "99B4D1",
    "inactivecaption": "BFCDDB",
    "highlight": "0078D7",
    "highlighttext": "FFFFFF",
    "graytext": "6D6D6D",
    "infotext": "000000",
    "infobk": "FFFFE1",
    "menutext": "000000",
    "menu": "F0F0F0",
    "windowframe": "646464",
    "3ddkshadow": "696969",
    "3dlight": "E3E3E3",
}

PRESET_COLORS: dict[str, str] = {
    "aliceblue": "F0F8FF",
    "antiquewhite": "FAEBD7",
    "aqua": "00FFFF",
    "aquamarine": "7FFFD4",
    "azure": "F0FFFF",
    "beige": "F5F5DC",
    "bisque": "FFE4C4",
    "black": "000000",
    "blanchedalmond": "FFEBCD",
    "blue": "0000FF",
    "blueviolet": "8A2BE2",
    "brown": "A52A2A",
    "burlywood": "DEB887",
    "cadetblue": "5F9EA0",
    "chartreuse": "7FFF00",
    "chocolate": "D2691E",
    "coral": "FF7F50",
    "cornflowerblue": "6495ED",
    "cornsilk": "FFF8DC",
    "crimson": "DC143C",
    "cyan": "00FFFF",
    "darkblue": "00008B",
    "darkcyan": "008B8B",
    "darkgoldenrod": "B8860B",
    "darkgray": "A9A9A9",
    "darkgreen": "006400",
    "darkgrey": "A9A9A9",
    "darkkhaki": "BDB76B",
    "darkmagenta": "8B008B",
    "darkolivegreen": "556B2F",
    "darkorange": "FF8C00",
    "darkorchid": "9932CC",
    "darkred": "8B0000",
    "darksalmon": "E9967A",
    "darkseagreen": "8FBC8F",
    "darkslateblue": "483D8B",
    "darkslategray": "2F4F4F",
    "darkslategrey": "2F4F4F",
    "darkturquoise": "00CED1",
    "darkviolet": "9400D3",
    "deeppink": "FF1493",
    "deepskyblue": "00BFFF",
    "dimgray": "696969",
    "dimgrey": "696969",
    "dodgerblue": "1E90FF",
    "firebrick": "B22222",
    "floralwhite": "FFFAF0",
    "forestgreen": "228B22",
    "fuchsia": "FF00FF",
    "gainsboro": "DCDCDC",
    "ghostwhite": "F8F8FF",
    "gold": "FFD700",
    "goldenrod": "DAA520",
    "gray": "808080",
    "green": "008000",
    "greenyellow": "ADFF2F",
    "grey": "808080",
    "honeydew": "F0FFF0",
    "hotpink": "FF69B4",
    "indianred": "CD5C5C",
    "indigo": "4B0082",
    "ivory": "FFFFF0",
    "khaki": "F0E68C",
    "lavender": "E6E6FA",
    "lavenderblush": "FFF0F5",
    "lawngreen": "7CFC00",
    "lemonchiffon": "FFFACD",
    "lightblue": "ADD8E6",
    "lightcoral": "F08080",
    "lightcyan": "E0FFFF",
    "lightgoldenrodyellow": "FAFAD2",
    "lightgray": "D3D3D3",
    "lightgreen": "90EE90",
    "lightgrey": "D3D3D3",
    "lightpink": "FFB6C1",
    "lightsalmon": "FFA07A",
    "lightseagreen": "20B2AA",
    "lightskyblue": "87CEFA",
    "lightslategray": "778899",
    "lightslategrey": "778899",
    "lightsteelblue": "B0C4DE",
    "lightyellow": "FFFFE0",
    "lime": "00FF00",
    "limegreen": "32CD32",
    "linen": "FAF0E6",
    "ltgray": "D3D3D3",
    "dkgray": "A9A9A9",
    "magenta": "FF00FF",
    "maroon": "800000",
    "medaquamarine": "66CDAA",
    "mediumaquamarine": "66CDAA",
    "mediumblue": "0000CD",
    "mediumorchid": "BA55D3",
    "mediumpurple": "9370DB",
    "mediumseagreen": "3CB371",
    "mediumslateblue": "7B68EE",
    "mediumspringgreen": "00FA9A",
    "mediumturquoise": "48D1CC",
    "mediumvioletred": "C71585",
    "midnightblue": "191970",
    "mintcream": "F5FFFA",
    "mistyrose": "FFE4E1",
    "moccasin": "FFE4B5",
    "navajowhite": "FFDEAD",
    "navy": "000080",
    "oldlace": "FDF5E6",
    "olive": "808000",
    "olivedrab": "6B8E23",
    "orange": "FFA500",
    "orangered": "FF4500",
    "orchid": "DA70D6",
    "palegoldenrod": "EEE8AA",
    "palegreen": "98FB98",
    "paleturquoise": "AFEEEE",
    "palevioletred": "DB7093",
    "papayawhip": "FFEFD5",
    "peachpuff": "FFDAB9",
    "peru": "CD853F",
    "pink": "FFC0CB",
    "plum": "DDA0DD",
    "powderblue": "B0E0E6",
    "purple": "800080",
    "red": "FF0000",
    "rosybrown": "BC8F8F",
    "royalblue": "4169E1",
    "saddlebrown": "8B4513",
    "salmon": "FA8072",
    "sandybrown": "F4A460",
    "seagreen": "2E8B57",
    "seashell": "FFF5EE",
    "sienna": "A0522D",
    "silver": "C0C0C0",
    "skyblue": "87CEEB",
    "slateblue": "6A5ACD",
    "slategray": "708090",
    "slategrey": "708090",
    "snow": "FFFAFA",
    "springgreen": "00FF7F",
    "steelblue": "4682B4",
    "tan": "D2B48C",
    "teal": "008080",
    "thistle": "D8BFD8",
    "tomato": "FF6347",
    "turquoise": "40E0D0",
    "violet": "EE82EE",
    "wheat": "F5DEB3",
    "white": "FFFFFF",
    "whitesmoke": "F5F5F5",
    "yellow": "FFFF00",
    "yellowgreen": "9ACD32",
}

KINSOKU_NO_START: frozenset[str] = frozenset(
    "、。，．・：；？！゛゜´｀¨＾￣＿ヽヾゝゞ〃仝々〆〇ー—‐／＼〜‖｜…‥"
    "’”）〕］｝〉》」』】°′″℃％‰!%),.:;?]}¢·†‡›∶〗〞﹚﹜！％＇），．：；？］｝～"
    "ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ"
)
KINSOKU_NO_END: frozenset[str] = frozenset("（〔［｛〈《「『【‘“$([{£¥‹〘〖〝﹙﹛＄（［｛￡￥")

MONO_HINTS = ("mono", "consolas", "courier", "menlo", "monaco", "fira code", "source code", "等幅", "gothic mono")
SANS_HINTS = ("sans", "gothic", "ゴシック", "meiryo", "メイリオ", "calibri", "arial", "helvetica", "segoe", "verdana", "tahoma")
SERIF_HINTS = ("mincho", "明朝", "serif", "times", "georgia", "cambria", "garamond")

_HEX6_RE = re.compile(r"^[0-9A-Fa-f]{6}$")
_OOXML_HEX_ESCAPE_RE = re.compile(r"_x([0-9A-Fa-f]{4})_")
# C-speed full-Unicode clean check (matches ASCII + Japanese/CJK when no control/tab/surrogate chars exist!)
_DIRTY_ML_RE = re.compile(r"[\x00-\x09\x0b-\x1f\x7f-\x9f\ud800-\udfff\ufffe\uffff]")
_DIRTY_SL_RE = re.compile(r"[\x00-\x1f\x7f-\x9f\ud800-\udfff\ufffe\uffff]")
_ZERO_WIDTH_RE = re.compile(r"[\u200b-\u200f\ufeff\ufe00-\ufe0f\U000e0100-\U000e01ef]+")


def safe_float(val: Optional[str | int | float], default: float = 0.0) -> float:
    if val is None:
        return default
    try:
        f = float(val)
        return f if math.isfinite(f) else default
    except (ValueError, TypeError):
        return default


def safe_int(val: Optional[str | int | float], default: int = 0) -> int:
    if val is None:
        return default
    if isinstance(val, int):
        return val
    try:
        return int(val)
    except (ValueError, TypeError):
        try:
            f = float(val)
            return int(round(f)) if math.isfinite(f) else default
        except (ValueError, TypeError):
            return default


def parse_ooxml_fraction(val: Optional[str], default: Optional[float] = None) -> Optional[float]:
    if not val:
        return default
    s = val.strip()
    try:
        if s.endswith("%"):
            f = float(s[:-1]) / 100.0
        else:
            f = float(s) / 100000.0
        return f if math.isfinite(f) else default
    except ValueError:
        return default


def emu_to_pt(emu: Optional[int | float | str]) -> float:
    if emu is None:
        return 0.0
    if isinstance(emu, (int, float)):
        return float(emu) / EMU_PER_PT
    return safe_float(emu, 0.0) / EMU_PER_PT


def twips_to_pt(twips: Optional[int | float | str]) -> float:
    if twips is None:
        return 0.0
    if isinstance(twips, (int, float)):
        return float(twips) / TWIPS_PER_PT
    return safe_float(twips, 0.0) / TWIPS_PER_PT


@lru_cache(maxsize=512)
def classify_font_role(family_name: Optional[str]) -> FontRole:
    if not family_name:
        return "sans"
    low = family_name.lower()
    if any(k in low for k in MONO_HINTS):
        return "mono"
    if any(k in low for k in SANS_HINTS):
        return "sans"
    if any(k in low for k in SERIF_HINTS):
        return "serif"
    return "sans"


def sanitize_ooxml_text(text: Optional[str], *, preserve_newlines: bool = True) -> str:
    """C-regex accelerated sanitizer decoding `_xHHHH_`, stripping NULL/C0/C1 controls, and repairing surrogates."""
    if not text:
        return ""
    # Fast C-engine scan handles 99.9% of ASCII + Japanese strings with ZERO Python char iteration!
    if "_x" not in text:
        dirty_re = _DIRTY_ML_RE if preserve_newlines else _DIRTY_SL_RE
        if dirty_re.search(text) is None:
            return text

    s = _OOXML_HEX_ESCAPE_RE.sub(lambda m: chr(int(m.group(1), 16)), text) if "_x" in text else text
    if "\r" in s:
        s = s.replace("\r\n", "\n").replace("\r", "\n")

    out: list[str] = []
    i = 0
    n = len(s)
    while i < n:
        ch = s[i]
        cp = ord(ch)
        if 0x20 <= cp <= 0x7E or (0xA0 <= cp <= 0xD7FF) or (0xE000 <= cp <= 0xFFFD) or cp >= 0x10000:
            out.append(ch)
        elif cp == 0x09:
            out.append("    ")
        elif cp in (0x0A, 0x0B, 0x0C):
            out.append("\n" if preserve_newlines else " ")
        elif 0xD800 <= cp <= 0xDBFF:
            if i + 1 < n and 0xDC00 <= ord(s[i + 1]) <= 0xDFFF:
                out.append(chr(0x10000 + ((cp - 0xD800) << 10) + (ord(s[i + 1]) - 0xDC00)))
                i += 2
                continue
            out.append("\ufffd")
        elif 0xDC00 <= cp <= 0xDFFF:
            out.append("\ufffd")
        i += 1
    return "".join(out)


def strip_zero_width_for_toy_font(text: str) -> str:
    """C-regex accelerated zero-width / variation-selector stripper preventing Cairo `.notdef` tofu."""
    if not text or _ZERO_WIDTH_RE.search(text) is None:
        return text
    return _ZERO_WIDTH_RE.sub("", text)


def extract_theme_colors_from_xml(theme_xml_bytes: bytes) -> dict[str, str]:
    palette = dict(DEFAULT_OFFICE_THEME)
    if not theme_xml_bytes:
        return palette
    try:
        try:
            root = etree.fromstring(theme_xml_bytes, parser=make_safe_xml_parser(recover=False))
        except etree.XMLSyntaxError:
            root = etree.fromstring(sanitize_xml_bytes(theme_xml_bytes), parser=make_safe_xml_parser(recover=True))
        clr_scheme = root.find(A_CLRSCHEME_XPATH)
        if clr_scheme is None:
            return palette
        for child in clr_scheme:
            tag = child.tag
            local = tag.rsplit("}", 1)[-1] if "}" in tag else tag
            srgb = child.find(A_SRGB_TAG)
            if srgb is not None:
                v = (srgb.get("val") or "").strip()
                if _HEX6_RE.match(v):
                    palette[local] = v.upper()
                    continue
            sys_clr = child.find(A_SYS_TAG)
            if sys_clr is not None:
                last_c = (sys_clr.get("lastClr") or "").strip()
                if _HEX6_RE.match(last_c):
                    palette[local] = last_c.upper()
                else:
                    val_name = (sys_clr.get("val") or "").strip().lower()
                    palette[local] = SYS_COLOR_FALLBACKS.get(val_name, palette.get(local, "000000"))
        palette["tx1"] = palette.get("dk1", "000000")
        palette["tx2"] = palette.get("dk2", "1F497D")
        palette["bg1"] = palette.get("lt1", "FFFFFF")
        palette["bg2"] = palette.get("lt2", "EEECE1")
    except Exception:
        pass
    return palette


@lru_cache(maxsize=4096)
def _apply_modifiers_cached(
    base: ColorRGBA,
    lum_mod: Optional[float],
    lum_off: Optional[float],
    tint: Optional[float],
    shade: Optional[float],
    sat_mod: Optional[float],
    sat_off: Optional[float],
    alpha: Optional[float],
) -> ColorRGBA:
    r, g, b, a = base.r, base.g, base.b, base.a
    if lum_mod is not None or lum_off is not None or sat_mod is not None or sat_off is not None:
        h, l, s = colorsys.rgb_to_hls(r, g, b)
        if sat_mod is not None:
            s *= sat_mod
        if sat_off is not None:
            s += sat_off
        s = 0.0 if s <= 0.0 else (1.0 if s >= 1.0 else s)
        if lum_mod is not None:
            l *= lum_mod
        if lum_off is not None:
            l += lum_off
        l = 0.0 if l <= 0.0 else (1.0 if l >= 1.0 else l)
        r, g, b = colorsys.hls_to_rgb(h, l, s)

    if tint is not None:
        if tint >= 0.0:
            t = min(1.0, tint)
            r = 1.0 - (1.0 - r) * t
            g = 1.0 - (1.0 - g) * t
            b = 1.0 - (1.0 - b) * t
        else:
            factor = max(0.0, 1.0 + tint)
            r *= factor
            g *= factor
            b *= factor

    if shade is not None:
        sh = max(0.0, min(1.0, shade))
        r *= sh
        g *= sh
        b *= sh

    if alpha is not None:
        a = 0.0 if alpha <= 0.0 else (1.0 if alpha >= 1.0 else alpha)

    return ColorRGBA(
        0.0 if r <= 0.0 else (1.0 if r >= 1.0 else r),
        0.0 if g <= 0.0 else (1.0 if g >= 1.0 else g),
        0.0 if b <= 0.0 else (1.0 if b >= 1.0 else b),
        a,
    )


def apply_luminance_mod_off(
    base: ColorRGBA,
    lum_mod: Optional[float] = None,
    lum_off: Optional[float] = None,
    tint: Optional[float] = None,
    shade: Optional[float] = None,
    alpha: Optional[float] = None,
    sat_mod: Optional[float] = None,
    sat_off: Optional[float] = None,
) -> ColorRGBA:
    if (
        lum_mod is None
        and lum_off is None
        and tint is None
        and shade is None
        and sat_mod is None
        and sat_off is None
        and alpha is None
    ):
        return base
    return _apply_modifiers_cached(
        base,
        round(lum_mod, 5) if lum_mod is not None else None,
        round(lum_off, 5) if lum_off is not None else None,
        round(tint, 5) if tint is not None else None,
        round(shade, 5) if shade is not None else None,
        round(sat_mod, 5) if sat_mod is not None else None,
        round(sat_off, 5) if sat_off is not None else None,
        round(alpha, 5) if alpha is not None else None,
    )


def resolve_drawingml_color(elem: Optional[etree._Element], theme: dict[str, str]) -> Optional[ColorRGBA]:
    if elem is None:
        return None

    clr_node: Optional[etree._Element] = None
    base: Optional[ColorRGBA] = None

    for child in elem:
        ctag = child.tag
        if ctag == A_SRGB_TAG:
            val = child.get("val")
            if val:
                clr_node = child
                base = ColorRGBA.from_hex(val)
                break
        elif ctag == A_SCHEME_TAG:
            key = child.get("val")
            if key:
                clr_node = child
                hex_val = theme.get(key) or theme.get(SCHEME_ALIASES.get(key, ""), "000000")
                base = ColorRGBA.from_hex(hex_val)
                break
        elif ctag == A_PRST_TAG:
            val = child.get("val")
            if val:
                clr_node = child
                base = ColorRGBA.from_hex(PRESET_COLORS.get(val.lower(), "000000"))
                break
        elif ctag == A_SYS_TAG:
            clr_node = child
            last_c = (child.get("lastClr") or "").strip()
            if _HEX6_RE.match(last_c):
                base = ColorRGBA.from_hex(last_c)
            else:
                v_low = (child.get("val") or "").strip().lower()
                base = ColorRGBA.from_hex(SYS_COLOR_FALLBACKS.get(v_low, "000000"))
            break
        elif ctag == A_SCRGB_TAG:
            clr_node = child
            r_f = parse_ooxml_fraction(child.get("r"), 0.0) or 0.0
            g_f = parse_ooxml_fraction(child.get("g"), 0.0) or 0.0
            b_f = parse_ooxml_fraction(child.get("b"), 0.0) or 0.0
            base = ColorRGBA(max(0.0, min(1.0, r_f)), max(0.0, min(1.0, g_f)), max(0.0, min(1.0, b_f)), 1.0)
            break
        elif ctag == A_HSL_TAG:
            clr_node = child
            hue = (safe_float(child.get("hue"), 0.0) / 60000.0 % 360.0) / 360.0
            sat = max(0.0, min(1.0, parse_ooxml_fraction(child.get("sat"), 0.0) or 0.0))
            lum = max(0.0, min(1.0, parse_ooxml_fraction(child.get("lum"), 0.0) or 0.0))
            rr, gg, bb = colorsys.hls_to_rgb(hue, lum, sat)
            base = ColorRGBA(rr, gg, bb, 1.0)
            break

    if base is None or clr_node is None:
        return None
    if len(clr_node) == 0:
        return base

    lum_mod = lum_off = tint = shade = sat_mod = sat_off = alpha = None
    for mod in clr_node:
        mtag = mod.tag
        mval = mod.get("val")
        if not mval:
            continue
        if mtag == A_LUM_MOD_TAG:
            lum_mod = parse_ooxml_fraction(mval)
        elif mtag == A_LUM_OFF_TAG:
            lum_off = parse_ooxml_fraction(mval)
        elif mtag == A_TINT_TAG:
            tint = parse_ooxml_fraction(mval)
        elif mtag == A_SHADE_TAG:
            shade = parse_ooxml_fraction(mval)
        elif mtag == A_ALPHA_TAG:
            alpha = parse_ooxml_fraction(mval)
        elif mtag == A_SAT_MOD_TAG:
            sat_mod = parse_ooxml_fraction(mval)
        elif mtag == A_SAT_OFF_TAG:
            sat_off = parse_ooxml_fraction(mval)

    return apply_luminance_mod_off(
        base,
        lum_mod=lum_mod,
        lum_off=lum_off,
        tint=tint,
        shade=shade,
        alpha=alpha,
        sat_mod=sat_mod,
        sat_off=sat_off,
    )


@lru_cache(maxsize=4096)
def _apply_excel_tint_cached(hex6: str, tint_q: float) -> ColorRGBA:
    base = ColorRGBA.from_hex(hex6)
    if abs(tint_q) < 1e-5:
        return base
    h, l, s = colorsys.rgb_to_hls(base.r, base.g, base.b)
    if tint_q < 0.0:
        l = l * (1.0 + tint_q)
    else:
        l = l * (1.0 - tint_q) + tint_q
    r, g, b = colorsys.hls_to_rgb(h, max(0.0, min(1.0, l)), s)
    return ColorRGBA(r, g, b, 1.0)


def apply_excel_tint(rgb_hex: str, tint: float) -> ColorRGBA:
    if not rgb_hex:
        return ColorRGBA(0.0, 0.0, 0.0, 1.0)
    return _apply_excel_tint_cached(rgb_hex[-6:], round(float(tint), 5))


def _is_cjk_char(ch: str) -> bool:
    if not ch:
        return False
    cp = ord(ch[0])
    return (
        0x3000 <= cp <= 0x30FF
        or 0x31F0 <= cp <= 0x31FF
        or 0x3400 <= cp <= 0x4DBF
        or 0x4E00 <= cp <= 0x9FFF
        or 0xF900 <= cp <= 0xFAFF
        or 0xFF00 <= cp <= 0xFFEF
        or 0x20000 <= cp <= 0x323AF
    )


def _is_cluster_extender(cp: int, ch: str) -> bool:
    return (
        0x0300 <= cp <= 0x036F
        or cp in (0x3099, 0x309A, 0x200D)
        or 0xFE00 <= cp <= 0xFE0F
        or 0xE0100 <= cp <= 0xE01EF
        or 0x1F3FB <= cp <= 0x1F3FF
        or unicodedata.combining(ch) > 0
    )


def iter_grapheme_clusters(text: str) -> list[str]:
    if not text:
        return []
    if text.isascii():
        return list(text)
    clusters: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        cp = ord(ch)
        if 0x1F1E6 <= cp <= 0x1F1FF and i + 1 < n and 0x1F1E6 <= ord(text[i + 1]) <= 0x1F1FF:
            clusters.append(text[i : i + 2])
            i += 2
            continue
        j = i + 1
        while j < n:
            nxt_ch = text[j]
            nxt_cp = ord(nxt_ch)
            if nxt_cp == 0x200D and j + 1 < n:
                j += 2
                continue
            if _is_cluster_extender(nxt_cp, nxt_ch):
                j += 1
                continue
            break
        clusters.append(text[i:j])
        i = j
    return clusters


_EXT_PAT = r"(?:\u200d.|[\u0300-\u036f\u3099\u309a\ufe00-\ufe0f\U000e0100-\U000e01ef\U0001f3fb-\U0001f3ff])*"
_TOKEN_RE = re.compile(
    rf"\n|[ \t]+|[A-Za-z0-9_@./:#$%&*+=~^-]+(?:'[A-Za-z0-9_]+)*|[\U0001f1e6-\U0001f1ff]{{2}}|.{_EXT_PAT}",
    re.DOTALL,
)

MeasureFunc = Callable[[str, FontSpec], float]


def default_heuristic_measure(text: str, font: FontSpec) -> float:
    if not text:
        return 0.0
    total = 0.0
    for ch in text:
        cp = ord(ch)
        if cp < 128:
            if ch == "\t":
                w = 1.20
            elif ch in "ilI.,:;|! ":
                w = 0.30
            elif ch in "mwMW@%":
                w = 0.82
            else:
                w = 0.56
        elif _is_cluster_extender(cp, ch) or (0x200B <= cp <= 0x200F) or cp == 0xFEFF:
            w = 0.0
        elif 0xFF61 <= cp <= 0xFF9F:
            w = 0.52
        else:
            w = 1.00
        total += w
    total *= font.size_pt
    if font.bold:
        total *= 1.04
    return total


_MEASURE_TLS = threading.local()
_MAX_CACHE_PER_FONT = 8192


def _get_cached_measure_map(measure_fn: MeasureFunc) -> dict[tuple, dict[str, float]]:
    reg: Optional[dict[int, tuple[weakref.ref, dict[tuple, dict[str, float]]]]] = getattr(_MEASURE_TLS, "reg", None)
    if reg is None:
        reg = {}
        _MEASURE_TLS.reg = reg

    target_obj = getattr(measure_fn, "__self__", None) or measure_fn
    key_id = id(target_obj)
    entry = reg.get(key_id)
    if entry is not None:
        ref, font_map = entry
        if ref() is target_obj:
            return font_map

    font_map: dict[tuple, dict[str, float]] = {}
    try:
        ref = weakref.ref(target_obj)
    except TypeError:
        ref = lambda: target_obj  # type: ignore[assignment]
    if len(reg) > 16:
        reg.clear()
    reg[key_id] = (ref, font_map)
    return font_map


def cached_measure_text(text: str, font: FontSpec, measure_fn: MeasureFunc) -> float:
    if not text:
        return 0.0
    font_map = _get_cached_measure_map(measure_fn)
    mkey = font.metric_key
    tok_cache = font_map.get(mkey)
    if tok_cache is None:
        tok_cache = {}
        font_map[mkey] = tok_cache
    w = tok_cache.get(text)
    if w is not None:
        return w
    w = measure_fn(text, font)
    if len(text) <= 64:
        if len(tok_cache) >= _MAX_CACHE_PER_FONT:
            tok_cache.clear()
        tok_cache[text] = w
    return w


def _is_opening_ascii_quote(tok: str, prev_tok: Optional[str]) -> bool:
    if tok not in ('"', "'"):
        return False
    if prev_tok is None or prev_tok == "\n" or prev_tok[-1].isspace() or prev_tok[-1] in KINSOKU_NO_END:
        return True
    return False


# Pre-tokenized paragraph representation for zero-regex Shrink-to-Fit binary search!
Piece = tuple[str, FontSpec, Optional[ColorRGBA], Optional[str]]


class PreparedParagraph:
    """Holds pre-sanitized, pre-clustered Kinsoku tokens and base (scale=1.0) widths for O(N) re-scaling."""

    __slots__ = ("para", "bullet_w0", "clusters", "cluster_w0", "cluster_kind", "max_sz0_per_cluster", "fallback_font")

    def __init__(self, para: TextParagraph, measure_fn: MeasureFunc) -> None:
        self.para = para
        font_map = _get_cached_measure_map(measure_fn)

        def _m(txt: str, fnt: FontSpec) -> float:
            if not txt:
                return 0.0
            tc = font_map.get(fnt.metric_key)
            if tc is None:
                tc = {}
                font_map[fnt.metric_key] = tc
            val = tc.get(txt)
            if val is not None:
                return val
            val = measure_fn(txt, fnt)
            if len(txt) <= 64:
                if len(tc) >= _MAX_CACHE_PER_FONT:
                    tc.clear()
                tc[txt] = val
            return val

        self.bullet_w0 = 0.0
        if para.bullet_prefix:
            clean_bp = sanitize_ooxml_text(para.bullet_prefix, preserve_newlines=False)
            bf = para.spans[0].font if para.spans else DEFAULT_FONT_SPEC
            self.bullet_w0 = _m(clean_bp + " ", bf)

        raw_tokens: list[Piece] = []
        for sp in para.spans:
            if not sp.text:
                continue
            clean_txt = sanitize_ooxml_text(sp.text, preserve_newlines=True)
            if not clean_txt:
                continue
            f0 = sp.font
            hl = sp.highlight
            lu = sp.link_url
            for tok in _TOKEN_RE.findall(clean_txt):
                raw_tokens.append((tok, f0, hl, lu))

        self.fallback_font = raw_tokens[0][1] if raw_tokens else (para.spans[0].font if para.spans else DEFAULT_FONT_SPEC)
        clusters: list[list[Piece]] = []
        pending_openers: list[Piece] = []
        prev_tok_str: Optional[str] = None

        for tok, sf, hl, lu in raw_tokens:
            if tok == "\n":
                if pending_openers:
                    clusters.append(pending_openers)
                    pending_openers = []
                clusters.append([(tok, sf, hl, lu)])
                prev_tok_str = "\n"
                continue

            is_opener = (tok in KINSOKU_NO_END) or _is_opening_ascii_quote(tok, prev_tok_str)
            if is_opener:
                if pending_openers and pending_openers[-1][1] is sf and pending_openers[-1][2] == hl and pending_openers[-1][3] == lu:
                    p_t, p_f, p_h, p_l = pending_openers[-1]
                    pending_openers[-1] = (p_t + tok, p_f, p_h, p_l)
                else:
                    pending_openers.append((tok, sf, hl, lu))
                prev_tok_str = tok
                continue

            cur_cluster: list[Piece] = []
            if pending_openers:
                if not tok.isspace():
                    cur_cluster.extend(pending_openers)
                    pending_openers = []
                else:
                    clusters.append(pending_openers)
                    pending_openers = []

            if cur_cluster and cur_cluster[-1][1] is sf and cur_cluster[-1][2] == hl and cur_cluster[-1][3] == lu:
                p_t, p_f, p_h, p_l = cur_cluster[-1]
                cur_cluster[-1] = (p_t + tok, p_f, p_h, p_l)
            else:
                cur_cluster.append((tok, sf, hl, lu))

            is_closer = (tok in KINSOKU_NO_START) or (tok in ('"', "'") and not is_opener)
            if is_closer and len(cur_cluster) == 1 and clusters and clusters[-1][0][0] != "\n" and not clusters[-1][-1][0].isspace():
                prev_cl = clusters[-1]
                if prev_cl[-1][1] is sf and prev_cl[-1][2] == hl and prev_cl[-1][3] == lu:
                    p_t, p_f, p_h, p_l = prev_cl[-1]
                    prev_cl[-1] = (p_t + tok, p_f, p_h, p_l)
                else:
                    prev_cl.append((tok, sf, hl, lu))
            else:
                clusters.append(cur_cluster)
            prev_tok_str = tok

        if pending_openers:
            clusters.append(pending_openers)

        self.clusters = clusters
        self.cluster_w0: list[float] = []
        # 0 = normal, 1 = newline, 2 = pure space
        self.cluster_kind: list[int] = []
        self.max_sz0_per_cluster: list[float] = []

        for cl in clusters:
            if len(cl) == 1 and cl[0][0] == "\n":
                self.cluster_kind.append(1)
                self.cluster_w0.append(0.0)
                self.max_sz0_per_cluster.append(cl[0][1].size_pt)
            elif len(cl) == 1 and cl[0][0].strip(" \t") == "":
                self.cluster_kind.append(2)
                self.cluster_w0.append(_m(cl[0][0], cl[0][1]))
                self.max_sz0_per_cluster.append(cl[0][1].size_pt)
            else:
                self.cluster_kind.append(0)
                w_sum = 0.0
                msz = 0.0
                for p_txt, p_fnt, _, _ in cl:
                    w_sum += _m(p_txt, p_fnt)
                    if p_fnt.size_pt > msz:
                        msz = p_fnt.size_pt
                self.cluster_w0.append(w_sum)
                self.max_sz0_per_cluster.append(msz or 10.5)

    def estimate_height_fast(self, max_width_pt: float, scale: float) -> float:
        """Pure floating-point height solver (ZERO regexes, ZERO `measure_fn`, ZERO object allocations!)."""
        para = self.para
        eff_w = max(2.0, max_width_pt)
        avail_first = max(2.0, eff_w - para.indent_left_pt - para.indent_right_pt - para.first_line_indent_pt)
        avail_next = max(2.0, eff_w - para.indent_left_pt - para.indent_right_pt)
        bw = self.bullet_w0 * scale
        if bw > 0.0:
            if avail_first > bw + 4.0:
                avail_first -= bw
            if avail_next > bw + 4.0:
                avail_next -= bw

        if not self.clusters:
            return (para.space_before_pt + para.space_after_pt + self.fallback_font.size_pt * para.line_height_mult) * scale

        content_h = 0.0
        cur_w = 0.0
        cur_max_sz0 = 0.0
        has_tokens = False
        cur_limit = avail_first
        lh_mult = para.line_height_mult
        def_sz0 = self.fallback_font.size_pt

        for w0, kind, msz0 in zip(self.cluster_w0, self.cluster_kind, self.max_sz0_per_cluster):
            if kind == 1:
                content_h += (cur_max_sz0 or def_sz0) * scale * lh_mult
                cur_w = 0.0
                cur_max_sz0 = 0.0
                has_tokens = False
                cur_limit = avail_next
                continue
            if not has_tokens and kind == 2:
                continue
            w = w0 * scale
            if cur_w + w <= cur_limit:
                cur_w += w
                has_tokens = True
                if msz0 > cur_max_sz0:
                    cur_max_sz0 = msz0
            elif w > cur_limit:
                if has_tokens:
                    content_h += (cur_max_sz0 or def_sz0) * scale * lh_mult
                    cur_limit = avail_next
                n_splits = max(1, math.ceil(w / max(1.0, cur_limit)))
                content_h += (n_splits - 1) * msz0 * scale * lh_mult
                cur_w = w - (n_splits - 1) * cur_limit
                cur_max_sz0 = msz0
                has_tokens = True
            else:
                content_h += (cur_max_sz0 or def_sz0) * scale * lh_mult
                cur_limit = avail_next
                if kind == 2:
                    cur_w = 0.0
                    cur_max_sz0 = 0.0
                    has_tokens = False
                else:
                    cur_w = w
                    cur_max_sz0 = msz0
                    has_tokens = True

        if has_tokens or content_h == 0.0:
            content_h += (cur_max_sz0 or def_sz0) * scale * lh_mult

        return (para.space_before_pt + para.space_after_pt) * scale + content_h

    def materialize_lines(self, max_width_pt: float, scale: float, measure_fn: MeasureFunc) -> list[list[TextSpan]]:
        """Materialize final `TextSpan` lines once at the chosen `scale`."""
        para = self.para
        eff_w = max(2.0, max_width_pt)
        avail_first = max(2.0, eff_w - para.indent_left_pt - para.indent_right_pt - para.first_line_indent_pt)
        avail_next = max(2.0, eff_w - para.indent_left_pt - para.indent_right_pt)
        bw = self.bullet_w0 * scale
        if bw > 0.0:
            if avail_first > bw + 4.0:
                avail_first -= bw
            if avail_next > bw + 4.0:
                avail_next -= bw

        fb_scaled = self.fallback_font.scaled(scale)
        if not self.clusters:
            return [[TextSpan(text="", font=fb_scaled)]]

        lines: list[list[TextSpan]] = []
        cur_runs: list[list] = []
        cur_w = 0.0
        cur_limit = avail_first

        def flush_line() -> None:
            nonlocal cur_runs, cur_w, cur_limit
            if not cur_runs:
                lines.append([TextSpan(text="", font=fb_scaled)])
            else:
                built = [TextSpan(text="".join(rc), font=rf, highlight=rh, link_url=rl) for rc, rf, rh, rl in cur_runs]
                while built and built[-1].text and built[-1].text[-1] in (" ", "\t"):
                    trimmed = built[-1].text.rstrip(" \t")
                    if trimmed:
                        built[-1] = TextSpan(text=trimmed, font=built[-1].font, highlight=built[-1].highlight, link_url=built[-1].link_url)
                        break
                    built.pop()
                lines.append(built if built else [TextSpan(text="", font=fb_scaled)])
            cur_runs = []
            cur_w = 0.0
            cur_limit = avail_next

        def append_piece(txt: str, fnt: FontSpec, hl: Optional[ColorRGBA], lu: Optional[str]) -> None:
            if cur_runs and cur_runs[-1][1] is fnt and cur_runs[-1][2] == hl and cur_runs[-1][3] == lu:
                cur_runs[-1][0].append(txt)
            elif cur_runs and cur_runs[-1][1] == fnt and cur_runs[-1][2] == hl and cur_runs[-1][3] == lu:
                cur_runs[-1][0].append(txt)
            else:
                cur_runs.append([[txt], fnt, hl, lu])

        for cl, w0, kind in zip(self.clusters, self.cluster_w0, self.cluster_kind):
            if kind == 1:
                flush_line()
                continue
            if not cur_runs and kind == 2:
                continue

            cl_w = w0 * scale
            if cur_w + cl_w <= cur_limit:
                for p_txt, p_f0, p_hl, p_lu in cl:
                    append_piece(p_txt, p_f0.scaled(scale), p_hl, p_lu)
                cur_w += cl_w
            elif cl_w > cur_limit:
                if cur_runs:
                    flush_line()
                flat_graphemes: list[Piece] = []
                for p_txt, p_f0, p_hl, p_lu in cl:
                    pf = p_f0.scaled(scale)
                    for g in iter_grapheme_clusters(p_txt):
                        if g in KINSOKU_NO_START and flat_graphemes and flat_graphemes[-1][1:] == (pf, p_hl, p_lu):
                            prev_g, prev_f, prev_h, prev_l = flat_graphemes[-1]
                            if cached_measure_text(prev_g + g, prev_f, measure_fn) <= cur_limit:
                                flat_graphemes[-1] = (prev_g + g, prev_f, prev_h, prev_l)
                                continue
                        flat_graphemes.append((g, pf, p_hl, p_lu))
                for g_txt, g_fnt, g_hl, g_lu in flat_graphemes:
                    gw = cached_measure_text(g_txt, g_fnt, measure_fn)
                    if cur_runs and cur_w + gw > cur_limit:
                        flush_line()
                    append_piece(g_txt, g_fnt, g_hl, g_lu)
                    cur_w += gw
            else:
                flush_line()
                if kind != 2:
                    for p_txt, p_f0, p_hl, p_lu in cl:
                        if not cur_runs and p_txt.strip(" \t") == "":
                            continue
                        append_piece(p_txt, p_f0.scaled(scale), p_hl, p_lu)
                    cur_w = cl_w

        if cur_runs or not lines:
            flush_line()
        return lines


def wrap_paragraph_runs(
    para: TextParagraph,
    max_width_pt: float,
    measure_fn: MeasureFunc = default_heuristic_measure,
    font_scale: float = 1.0,
) -> list[list[TextSpan]]:
    """Wrap rich `TextParagraph` spans into visual lines honoring Latin words, grapheme clusters, & Japanese Kinsoku."""
    prep = PreparedParagraph(para, measure_fn)
    return prep.materialize_lines(max_width_pt, font_scale, measure_fn)


def measure_paragraph_height(
    para: TextParagraph,
    max_width_pt: float,
    measure_fn: MeasureFunc = default_heuristic_measure,
    font_scale: float = 1.0,
) -> tuple[float, list[list[TextSpan]]]:
    """Return `(total_height_pt_including_spacing, wrapped_lines)`."""
    lines = wrap_paragraph_runs(para, max_width_pt, measure_fn=measure_fn, font_scale=font_scale)
    content_h = 0.0
    default_sz = 10.5 * font_scale
    for ln in lines:
        max_sz = max((sp.font.size_pt for sp in ln), default=default_sz)
        content_h += max_sz * para.line_height_mult
    total_h = para.space_before_pt * font_scale + content_h + para.space_after_pt * font_scale
    return total_h, lines
