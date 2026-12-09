"""officelite_pdf: Fast, commercially governed Office (.docx / .xlsx / .pptx) to PDF & image converter.

Hybrid Dual-Engine Architecture (v0.2.0):
- Primary engine (`officelite_pdf._native`, Rust + PyO3): Zero runtime Python dependencies,
  GIL-released multi-core conversion, multilingual OpenType shaping, PNG/JPEG page output,
  and automatic Excel `sheet_layout` rules.
- Automatic / explicit Pure-Python streaming fallback (`backend="auto"` when `_native` is not
  built, or `backend="python" | "reportlab" | "cairo"`): Zero Office-wrapper dependencies
  (`python-docx`, `openpyxl`, `python-pptx` not required), `/DCTDecode` JPEG passthrough,
  `SafeOOXMLZip` bomb defense, and binary SFNT/TTC `OS/2.fsType` font license governance.
"""

from __future__ import annotations

from dataclasses import replace
import json
from pathlib import Path
import sys
import threading
from typing import BinaryIO, Optional, Sequence, Union

from ._errors import (
    ConversionError,
    ConversionTimeoutError,
    OfficeSecurityError,
    QueueFullError,
    UnsupportedOfficeFormatError,
    get_native_module,
    has_native_engine,
)
from .backends import BackendChoice, LicensePolicy
from .font_guard import FontInspectionResult, FontLicenseError, assert_font_embeddable, inspect_sfnt_font
from .pool import (
    AsyncConverterPool,
    ConversionOptions,
    ConversionResult,
    ConverterPool,
    OfficeConverter,
    OfficeFormat,
    PoolMode,
    SecurityLimits,
    _read_all,
    detect_office_format,
    get_current_rss_mb,
    get_process_tree_rss_mb,
    sanitize_pdf_content_disposition,
    validate_ooxml_archive,
)

_boot_native = get_native_module()
__version__ = _boot_native.version() if _boot_native is not None else "0.2.0"

_CONVERTER_CACHE_LOCK = threading.Lock()
_DEFAULT_CONVERTERS: dict[tuple[bool, BackendChoice, bool, LicensePolicy], OfficeConverter] = {}


def _get_default_converter(
    backend: BackendChoice = "auto",
    *,
    strict_commercial_fonts: bool = False,
    license_policy: LicensePolicy = "allow_mpl_lgpl",
) -> OfficeConverter:
    native_flag = has_native_engine()
    key = (native_flag, backend, strict_commercial_fonts, license_policy)
    conv = _DEFAULT_CONVERTERS.get(key)
    if conv is not None:
        return conv
    with _CONVERTER_CACHE_LOCK:
        conv = _DEFAULT_CONVERTERS.get(key)
        if conv is None:
            conv = OfficeConverter(
                ConversionOptions(
                    backend=backend,
                    strict_commercial_fonts=strict_commercial_fonts,
                    license_policy=license_policy,
                )
            )
            _DEFAULT_CONVERTERS[key] = conv
        return conv


def _resolve_converter(
    *,
    backend: BackendChoice,
    options: Optional[ConversionOptions],
    strict_commercial_fonts: bool,
    license_policy: LicensePolicy,
) -> OfficeConverter:
    if options is None:
        return _get_default_converter(
            backend,
            strict_commercial_fonts=strict_commercial_fonts,
            license_policy=license_policy,
        )
    overrides: dict = {}
    if backend != "auto" and options.backend == "auto":
        overrides["backend"] = backend
    if strict_commercial_fonts and not options.strict_commercial_fonts:
        overrides["strict_commercial_fonts"] = True
    if license_policy != "allow_mpl_lgpl" and options.license_policy == "allow_mpl_lgpl":
        overrides["license_policy"] = license_policy
    eff_opts = replace(options, **overrides) if overrides else options
    return OfficeConverter(eff_opts)


def convert(
    input_path: Union[str, Path],
    output_path: Optional[Union[str, Path]] = None,
    *,
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
    strict_commercial_fonts: bool = False,
    license_policy: LicensePolicy = "allow_mpl_lgpl",
) -> ConversionResult:
    """Convert a `.docx`, `.xlsx`, or `.pptx` file to PDF (default output: same path with `.pdf`)."""
    conv = _resolve_converter(
        backend=backend,
        options=options,
        strict_commercial_fonts=strict_commercial_fonts,
        license_policy=license_policy,
    )
    return conv.convert_file(input_path, output_path)


def convert_bytes(
    data: Union[bytes, bytearray, memoryview, BinaryIO],
    *,
    filename_hint: Optional[str] = None,
    fmt: Optional[str] = None,
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
    strict_commercial_fonts: bool = False,
    license_policy: LicensePolicy = "allow_mpl_lgpl",
):
    """Convert Office bytes (or a binary stream) entirely in memory.

    Returns PDF `bytes`, or — when `options.output_format` is `'png'` / `'jpeg'` — a `list[bytes]`
    with one encoded image per page.
    """
    conv = _resolve_converter(
        backend=backend,
        options=options,
        strict_commercial_fonts=strict_commercial_fonts,
        license_policy=license_policy,
    )
    res = conv.convert_bytes(data, filename_hint=filename_hint, fmt=fmt)
    if res.images is not None:
        return res.images
    assert res.pdf_bytes is not None
    return res.pdf_bytes


def convert_batch(
    inputs: Sequence[Union[str, Path, tuple]],
    *,
    max_workers: Optional[int] = None,
    mode: PoolMode = "auto",
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
    return_exceptions: bool = False,
    strict_commercial_fonts: bool = False,
    license_policy: LicensePolicy = "allow_mpl_lgpl",
) -> list:
    """Convert a batch of Office files concurrently."""
    if options is None:
        eff_opts = ConversionOptions(
            backend=backend,
            strict_commercial_fonts=strict_commercial_fonts,
            license_policy=license_policy,
        )
    else:
        overrides: dict = {}
        if backend != "auto" and options.backend == "auto":
            overrides["backend"] = backend
        if strict_commercial_fonts and not options.strict_commercial_fonts:
            overrides["strict_commercial_fonts"] = True
        if license_policy != "allow_mpl_lgpl" and options.license_policy == "allow_mpl_lgpl":
            overrides["license_policy"] = license_policy
        eff_opts = replace(options, **overrides) if overrides else options
    with ConverterPool(max_workers=max_workers, mode=mode, options=eff_opts) as pool:
        return pool.convert_batch(inputs, return_exceptions=return_exceptions)


def convert_to_images(
    source: Union[str, Path, bytes, bytearray, memoryview, BinaryIO],
    output_base: Optional[Union[str, Path]] = None,
    *,
    image_format: str = "png",
    dpi: float = 150.0,
    jpeg_quality: int = 90,
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
) -> list:
    """Render every page of an Office document as a PNG or JPEG image."""
    base_opts = options or ConversionOptions(backend=backend)
    opts = replace(base_opts, output_format=image_format, dpi=dpi, jpeg_quality=jpeg_quality)
    if backend != "auto" and base_opts.backend == "auto":
        opts = replace(opts, backend=backend)
    conv = OfficeConverter(opts)
    if isinstance(source, (str, Path)):
        return list(conv.convert_file(source, output_base).output_paths)
    return conv.convert_bytes(source).images or []


def describe_sheets(
    source: Union[str, Path, bytes, bytearray, memoryview, BinaryIO],
    *,
    options: Optional[ConversionOptions] = None,
    filename_hint: Optional[str] = None,
) -> list:
    """Inspect how each worksheet of a workbook is laid out with `options`, without converting."""
    native = get_native_module()
    if native is None:
        raise RuntimeError(
            "describe_sheets() requires the compiled Rust native engine ('officelite_pdf._native')."
        )
    opts = options or ConversionOptions()
    if isinstance(source, (str, Path)):
        filename_hint = filename_hint or str(source)
        data = Path(source).read_bytes()
    else:
        data = _read_all(source)
    text = native.describe_sheets(
        data,
        filename_hint,
        image_format=opts.output_format.lower() if opts.is_image else None,
        dpi=float(opts.dpi),
        sheet_layout=opts.sheet_layout,
        min_font=float(opts.sheet_min_font),
        sheet_rules=opts.sheet_rules(),
        font_dirs=opts._native_kwargs()["font_dirs"],
    )
    return json.loads(text)


def available_font_families(font_dirs: Sequence[Union[str, Path]] = ()) -> list[str]:
    """Font families available for rendering (normalized lower-case names)."""
    native = get_native_module()
    if native is not None:
        return native.font_families([str(d) for d in font_dirs])

    # Pure-Python SFNT/TTC directory fallback when `_native` is absent
    search_roots = [Path(d) for d in font_dirs]
    if sys.platform.startswith("linux"):
        search_roots += [Path("/usr/share/fonts"), Path("/usr/local/share/fonts"), Path.home() / ".local/share/fonts"]
    elif sys.platform == "darwin":
        search_roots += [Path("/System/Library/Fonts"), Path("/Library/Fonts"), Path.home() / "Library/Fonts"]
    elif sys.platform == "win32":
        windir = Path(sys.prefix).anchor or "C:\\"
        search_roots += [Path(windir) / "Windows" / "Fonts"]

    families: set[str] = set()
    for root in search_roots:
        if not root.exists():
            continue
        files = [root] if root.is_file() else [
            p for p in root.rglob("*") if p.suffix.lower() in {".ttf", ".otf", ".ttc", ".otc"}
        ]
        for fpath in files:
            try:
                info = inspect_sfnt_font(fpath)
                if info.embed_allowed and info.family_name:
                    families.add(info.family_name.strip().lower())
            except Exception:
                continue
    return sorted(families)


__all__ = [
    "__version__",
    "AsyncConverterPool",
    "BackendChoice",
    "ConversionError",
    "ConversionOptions",
    "ConversionResult",
    "ConversionTimeoutError",
    "ConverterPool",
    "FontInspectionResult",
    "FontLicenseError",
    "LicensePolicy",
    "OfficeConverter",
    "OfficeFormat",
    "OfficeSecurityError",
    "PoolMode",
    "QueueFullError",
    "SecurityLimits",
    "UnsupportedOfficeFormatError",
    "assert_font_embeddable",
    "available_font_families",
    "convert",
    "convert_batch",
    "convert_bytes",
    "convert_to_images",
    "describe_sheets",
    "detect_office_format",
    "get_current_rss_mb",
    "get_process_tree_rss_mb",
    "has_native_engine",
    "inspect_sfnt_font",
    "sanitize_pdf_content_disposition",
    "validate_ooxml_archive",
]
