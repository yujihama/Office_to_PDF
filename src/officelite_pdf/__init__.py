"""officelite_pdf: fast Office (.docx / .xlsx / .pptx) to PDF conversion without LibreOffice.

The conversion engine is written in Rust and shipped as a native extension; this package
is a thin, dependency-free Python layer on top of it.
"""

from __future__ import annotations

from pathlib import Path
from typing import BinaryIO, Optional, Sequence, Union

from . import _native
from .pool import (
    AsyncConverterPool,
    BackendChoice,
    ConversionError,
    ConversionOptions,
    ConversionResult,
    ConverterPool,
    OfficeConverter,
    OfficeFormat,
    UnsupportedOfficeFormatError,
    detect_office_format,
    get_current_rss_mb,
)

__version__ = _native.version()

_DEFAULT_CONVERTER: Optional[OfficeConverter] = None


def _get_default_converter() -> OfficeConverter:
    global _DEFAULT_CONVERTER
    if _DEFAULT_CONVERTER is None:
        _DEFAULT_CONVERTER = OfficeConverter()
    return _DEFAULT_CONVERTER


def convert(
    input_path: Union[str, Path],
    output_path: Optional[Union[str, Path]] = None,
    *,
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
) -> ConversionResult:
    """Convert a `.docx`, `.xlsx` or `.pptx` file to PDF (default output: same name with `.pdf`)."""
    conv = OfficeConverter(options) if options is not None else _get_default_converter()
    return conv.convert_file(input_path, output_path)


def convert_bytes(
    data: Union[bytes, bytearray, memoryview, BinaryIO],
    *,
    filename_hint: Optional[str] = None,
    fmt: Optional[str] = None,
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
):
    """Convert Office bytes (or a binary stream) entirely in memory.

    Returns the PDF as bytes, or - when `options.output_format` is "png" / "jpeg" - a list with
    one encoded image per page.
    """
    conv = OfficeConverter(options) if options is not None else _get_default_converter()
    res = conv.convert_bytes(data, filename_hint=filename_hint, fmt=fmt)
    if res.images is not None:
        return res.images
    assert res.pdf_bytes is not None
    return res.pdf_bytes


def convert_batch(
    inputs: Sequence[Union[str, Path, tuple]],
    *,
    max_workers: Optional[int] = None,
    mode: str = "thread",
    backend: BackendChoice = "auto",
    options: Optional[ConversionOptions] = None,
    return_exceptions: bool = False,
) -> list:
    """Convert a batch of Office files concurrently."""
    with ConverterPool(max_workers=max_workers, mode=mode, options=options) as pool:  # type: ignore[arg-type]
        return pool.convert_batch(inputs, return_exceptions=return_exceptions)


def convert_to_images(
    source: Union[str, Path, bytes, bytearray, memoryview, BinaryIO],
    output_base: Optional[Union[str, Path]] = None,
    *,
    image_format: str = "png",
    dpi: float = 150.0,
    jpeg_quality: int = 90,
    options: Optional[ConversionOptions] = None,
) -> list:
    """Render every page as an image.

    - `source` is a file path: pages are written to `<output_base>-1.png`, ... (default: next to
      the input) and the list of written paths is returned.
    - `source` is bytes or a stream: the encoded images are returned as a list of bytes.
    """
    from dataclasses import replace

    opts = replace(options or ConversionOptions(), output_format=image_format, dpi=dpi, jpeg_quality=jpeg_quality)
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
    """How each sheet of a workbook is laid out with `options`, without converting.

    Returns one dict per sheet: `index`, `name`, `hidden`, `layout` (asked for), `pattern` (what
    was done: "rows", "columns", "grid", "flow", "one-page", "content", "print", "skipped" or
    "empty"), `repeat_rows`, `repeat_cols` and `pages` - a list of `{"page": n, "range": "A1:K40"}`
    telling which cells each output page shows. Word and PowerPoint files give an empty list.
    """
    import json

    opts = options or ConversionOptions()
    if isinstance(source, (str, Path)):
        filename_hint = filename_hint or str(source)
        data = Path(source).read_bytes()
    else:
        from .pool import _read_all

        data = _read_all(source)
    text = _native.describe_sheets(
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


def available_font_families(font_dirs: Sequence[Union[str, Path]] = ()) -> list:
    """Font families the engine can use (normalised names)."""
    return _native.font_families([str(d) for d in font_dirs])


__all__ = [
    "__version__",
    "AsyncConverterPool",
    "BackendChoice",
    "ConversionError",
    "ConversionOptions",
    "ConversionResult",
    "ConverterPool",
    "OfficeConverter",
    "OfficeFormat",
    "UnsupportedOfficeFormatError",
    "available_font_families",
    "convert",
    "convert_batch",
    "convert_bytes",
    "convert_to_images",
    "describe_sheets",
    "detect_office_format",
    "get_current_rss_mb",
]
