"""Binary SFNT/TTC font license & OpenType OS/2 fsType governance guard (zero external dependencies).

Protects commercial SaaS and enterprise deployments from silently embedding fonts whose binary
`OS/2.fsType` flags prohibit PDF embedding/subsetting (working around both `libcairo`'s lack of
`fsType` enforcement and ReportLab 4.x's upstream inverted `allowTTFSubsetting` check), as well
as blocking OS-bundled proprietary fonts when `strict_commercial_fonts=True`.
"""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import os
from pathlib import Path
import struct
import subprocess
from typing import Optional


class FontLicenseError(PermissionError):
    """Raised when a font violates OpenType OS/2 fsType embedding flags or commercial font policy."""


@dataclass(frozen=True, slots=True)
class FontInspectionResult:
    path: str
    face_index: int
    family_name: str
    fs_type: Optional[int]
    license_summary: str
    embed_allowed: bool
    commercial_safe: bool
    rejection_reason: Optional[str] = None


# Commercially safe OSS font priority order:
# SIL Open Font License 1.1 / Apache-2.0 / IPA Font License v1.0 / Bitstream Vera
COMMERCIAL_SAFE_SANS_CANDIDATES: tuple[str, ...] = (
    "Noto Sans CJK JP",
    "Noto Sans JP",
    "Source Han Sans JP",
    "IPAexGothic",
    "IPAGothic",
    "IBM Plex Sans JP",
    "M PLUS 1p",
    "VL Gothic",
    "Droid Sans Fallback",
    "DejaVu Sans",
    "Liberation Sans",
)

COMMERCIAL_SAFE_SERIF_CANDIDATES: tuple[str, ...] = (
    "Noto Serif CJK JP",
    "Noto Serif JP",
    "Source Han Serif JP",
    "IPAexMincho",
    "IPAMincho",
    "DejaVu Serif",
    "Liberation Serif",
)

COMMERCIAL_SAFE_MONO_CANDIDATES: tuple[str, ...] = (
    "Noto Sans Mono CJK JP",
    "Source Han Code JP",
    "IPAGothic",
    "DejaVu Sans Mono",
    "Liberation Mono",
)

# Optional fallback list used ONLY when strict_commercial_fonts=False and no OSS CJK font is installed
LEGACY_OS_SANS_FALLBACKS: tuple[str, ...] = ("Hiragino Sans", "Yu Gothic", "Meiryo")
LEGACY_OS_SERIF_FALLBACKS: tuple[str, ...] = ("Hiragino Mincho ProN", "Yu Mincho")

COMMERCIAL_SAFE_ALLOWLIST: frozenset[str] = frozenset(
    name.lower()
    for name in (
        *COMMERCIAL_SAFE_SANS_CANDIDATES,
        *COMMERCIAL_SAFE_SERIF_CANDIDATES,
        *COMMERCIAL_SAFE_MONO_CANDIDATES,
        "noto sans",
        "noto serif",
        "noto sans mono",
        "source han sans",
        "source han serif",
        "ipapgothic",
        "ipapmincho",
    )
)

PROPRIETARY_FONT_DENY_PATTERNS: tuple[str, ...] = (
    "hiragino",
    "ヒラギノ",
    "yu gothic",
    "yugothic",
    "游ゴシック",
    "yu mincho",
    "yumincho",
    "游明朝",
    "meiryo",
    "メイリオ",
    "ms gothic",
    "msgothic",
    "ｍｓ ゴシック",
    "ms pgothic",
    "ms mincho",
    "msmincho",
    "ｍｓ 明朝",
    "ms pmincho",
    "biz udp",
    "calibri",
    "cambria",
    "consolas",
    "segoe",
    "arial",
    "times new roman",
    "helvetica",
    "sf pro",
    "pingfang",
    "morisawa",
    "fontworks",
    "dynafont",
    "kozuka",
    "小塚",
    "リュウミン",
    "新ゴ",
)

_OSS_LICENSE_KEYWORDS: tuple[str, ...] = (
    "open font license",
    "sil open font",
    "ofl",
    "apache license",
    "ipa font license",
    "bitstream vera",
    "public domain",
    "cc0",
    "mit license",
    "bsd license",
)


def _decode_sfnt_name(raw: bytes, platform_id: int) -> str:
    if platform_id in (0, 3):
        return raw.decode("utf-16-be", errors="ignore").strip("\x00").strip()
    return raw.decode("latin-1", errors="ignore").strip("\x00").strip()


def inspect_sfnt_font(
    path: str | os.PathLike[str],
    face_index: int = 0,
    *,
    strict_commercial_fonts: bool = False,
    require_subsetting: bool = True,
) -> FontInspectionResult:
    """Inspect a `.ttf`, `.otf`, or `.ttc` binary for `OS/2.fsType` and license metadata."""
    p_str = str(path)
    try:
        st = os.stat(p_str)
    except OSError as exc:
        raise FontLicenseError(f"Cannot stat font file '{p_str}': {exc}") from exc
    return _inspect_sfnt_cached(
        p_str,
        st.st_mtime_ns,
        st.st_size,
        int(face_index),
        bool(strict_commercial_fonts),
        bool(require_subsetting),
    )


@lru_cache(maxsize=256)
def _inspect_sfnt_cached(
    p_str: str,
    _mtime_ns: int,
    _file_size: int,
    face_index: int,
    strict_commercial_fonts: bool,
    require_subsetting: bool,
) -> FontInspectionResult:
    try:
        with open(p_str, "rb") as fh:
            data = fh.read()
    except OSError as exc:
        raise FontLicenseError(f"Cannot read font file '{p_str}': {exc}") from exc

    if len(data) < 12:
        raise FontLicenseError(f"Truncated or invalid font binary: '{p_str}'")

    magic = data[:4]
    if magic == b"ttcf":
        _maj, _min, num_fonts = struct.unpack(">HHI", data[4:12])
        if num_fonts == 0 or len(data) < 12 + 4 * num_fonts:
            raise FontLicenseError(f"Corrupt TTC header in '{p_str}'")
        if not (0 <= face_index < num_fonts):
            raise FontLicenseError(f"TTC face_index={face_index} out of range (0..{num_fonts - 1}) in '{p_str}'")
        base = struct.unpack(">I", data[12 + 4 * face_index : 16 + 4 * face_index])[0]
    elif magic in (b"\x00\x01\x00\x00", b"OTTO", b"true", b"typ1"):
        base = 0
    else:
        return FontInspectionResult(
            path=p_str,
            face_index=face_index,
            family_name=Path(p_str).stem,
            fs_type=None,
            license_summary="",
            embed_allowed=False,
            commercial_safe=False,
            rejection_reason="Non-SFNT legacy font lacks verifiable OS/2 fsType table",
        )

    if base + 12 > len(data):
        raise FontLicenseError(f"Corrupt SFNT table directory offset in '{p_str}'")

    num_tables = struct.unpack(">H", data[base + 4 : base + 6])[0]
    tables: dict[bytes, tuple[int, int]] = {}
    pos = base + 12
    for _ in range(num_tables):
        if pos + 16 > len(data):
            break
        t_tag = data[pos : pos + 4]
        _csum, t_off, t_len = struct.unpack(">III", data[pos + 4 : pos + 16])
        tables[t_tag] = (t_off, t_len)
        pos += 16

    fs_type: Optional[int] = None
    if b"OS/2" in tables:
        os2_off, os2_len = tables[b"OS/2"]
        if os2_len >= 10 and os2_off + 10 <= len(data):
            fs_type = struct.unpack(">H", data[os2_off + 8 : os2_off + 10])[0]

    names: dict[int, str] = {}
    if b"name" in tables:
        n_off, n_len = tables[b"name"]
        if n_len >= 6 and n_off + 6 <= len(data):
            _fmt, count, str_off = struct.unpack(">HHH", data[n_off : n_off + 6])
            storage = n_off + str_off
            rec = n_off + 6
            for _ in range(count):
                if rec + 12 > n_off + n_len or rec + 12 > len(data):
                    break
                plat_id, _enc_id, _lang_id, name_id, length, val_off = struct.unpack(">HHHHHH", data[rec : rec + 12])
                rec += 12
                if name_id in (0, 1, 13, 14, 16):
                    s0, s1 = storage + val_off, storage + val_off + length
                    if s1 <= len(data):
                        txt = _decode_sfnt_name(data[s0:s1], plat_id)
                        if txt and (name_id not in names or plat_id == 3):
                            names[name_id] = txt

    family = names.get(16) or names.get(1) or Path(p_str).stem
    lic_text = " | ".join(v for nid in (13, 14, 0) if (v := names.get(nid)))

    reasons: list[str] = []
    embed_ok = True

    if fs_type is None:
        embed_ok = False
        reasons.append("Missing OS/2 table (cannot verify fsType embedding permission)")
    else:
        # OpenType spec ISO/IEC 14496-22: bits 0-3 define embedding permission level.
        # In legacy OS/2 v0-v2 fonts, if multiple bits among 1, 2, 3 are set, least restrictive wins.
        perm_bits = fs_type & 0x000F
        if perm_bits in (0x0001, 0x0002, 0x0003):
            embed_ok = False
            reasons.append(f"OS/2 fsType=0x{fs_type:04X}: Restricted License Embedding (PDF embedding prohibited)")
        if fs_type & 0x0200:
            embed_ok = False
            reasons.append(f"OS/2 fsType=0x{fs_type:04X}: Bitmap-only embedding (outline embedding prohibited)")
        if require_subsetting and (fs_type & 0x0100):
            embed_ok = False
            reasons.append(f"OS/2 fsType=0x{fs_type:04X}: No-Subsetting flag (0x0100) prohibits glyph subsetting")
        if strict_commercial_fonts and perm_bits == 0x0004:
            reasons.append(f"OS/2 fsType=0x{fs_type:04X}: Preview & Print Only rejected under strict_commercial_fonts")

    fam_low = family.lower()
    path_low = p_str.lower()
    lic_low = lic_text.lower()

    is_denied = any(pat in fam_low or pat in path_low for pat in PROPRIETARY_FONT_DENY_PATTERNS)
    has_copyleft_without_exception = (
        ("agpl" in lic_low or "gpl" in lic_low or "general public license" in lic_low)
        and "font exception" not in lic_low
    )
    is_oss_verified = (
        not is_denied
        and not has_copyleft_without_exception
        and (fam_low in COMMERCIAL_SAFE_ALLOWLIST or any(k in lic_low for k in _OSS_LICENSE_KEYWORDS))
    )

    if strict_commercial_fonts:
        if is_denied:
            reasons.append(f"Font '{family}' ({p_str}) matches OS-bundled or proprietary vendor denylist")
        if has_copyleft_without_exception:
            reasons.append(f"Font '{family}' carries GPL/AGPL license without explicit Font Exception")
        if not is_oss_verified:
            reasons.append(f"Font '{family}' is not verified as SIL OFL / Apache-2.0 / IPA commercial-safe font")

    return FontInspectionResult(
        path=p_str,
        face_index=face_index,
        family_name=family,
        fs_type=fs_type,
        license_summary=lic_text[:240],
        embed_allowed=embed_ok,
        commercial_safe=embed_ok and is_oss_verified,
        rejection_reason="; ".join(reasons) if reasons else None,
    )


def assert_font_embeddable(
    path: str | os.PathLike[str],
    face_index: int = 0,
    *,
    strict_commercial_fonts: bool = False,
) -> FontInspectionResult:
    """Validate font file and raise `FontLicenseError` if technical or commercial policy fails."""
    res = inspect_sfnt_font(path, face_index, strict_commercial_fonts=strict_commercial_fonts)
    if res.rejection_reason is not None:
        raise FontLicenseError(f"Font embedding blocked for '{res.path}' (face={face_index}): {res.rejection_reason}")
    return res


@lru_cache(maxsize=128)
def verify_fontconfig_family(
    family: str,
    *,
    strict_commercial_fonts: bool = False,
    resolved_files: Optional[tuple[tuple[str, int], ...]] = None,
) -> bool:
    """Verify that `family` resolves to embeddable font files across regular/bold/italic variants."""
    if resolved_files:
        for file_path, idx in resolved_files:
            if not file_path or not os.path.isfile(file_path):
                return False
            try:
                res = inspect_sfnt_font(file_path, idx, strict_commercial_fonts=strict_commercial_fonts)
            except FontLicenseError:
                return False
            if res.rejection_reason is not None:
                return False
        return True

    for style_spec in (
        "weight=normal:slant=roman",
        "weight=bold:slant=roman",
        "weight=normal:slant=italic",
        "weight=bold:slant=italic",
    ):
        try:
            out = (
                subprocess.check_output(
                    ["fc-match", "-f", "%{file}\t%{index}\n", f"{family}:{style_spec}"],
                    timeout=2,
                )
                .decode("utf-8", errors="ignore")
                .strip()
            )
        except Exception:
            return False
        parts = out.split("\t")
        if not parts or not parts[0] or not os.path.isfile(parts[0]):
            return False
        try:
            idx = int(parts[1]) if len(parts) > 1 else 0
        except ValueError:
            idx = 0
        try:
            res = inspect_sfnt_font(parts[0], idx, strict_commercial_fonts=strict_commercial_fonts)
        except FontLicenseError:
            return False
        if res.rejection_reason is not None:
            return False
    return True
