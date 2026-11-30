"""officelite_pdf: Ultra-lightweight, high-concurrency Office-to-PDF library.

Drop-in Python alternative to `libreoffice --headless --convert-to pdf` for
`.docx`, `.xlsx`, and `.pptx` documents with ~90%+ lower concurrent memory footprint.
"""

from __future__ import annotations

from pathlib import Path
from typing import BinaryIO, Optional, Sequence

from .backends import BackendChoice
from .parsers import OfficeFormat, UnsupportedOfficeFormatError, detect_office_format
from .pool import (
    AsyncConverterPool,
    ConversionOptions,
    ConversionResult,
    ConverterPool,
    OfficeConverter,
    get_current_rss_mb,
)

__version__ = "0.1.0"

_DEFAULT_CONVERTER: Optional[OfficeConverter] = None


def _get_default_converter(backend: BackendChoice = "auto") -> OfficeConverter:
    global _DEFAULT_CONVERTER
    if backend == "auto":
        if _DEFAULT_CONVERTER is None:
            _DEFAULT_CONVERTER = OfficeConverter()
        return _DEFAULT_CONVERTER
    return OfficeConverter(ConversionOptions(backend=backend))


def convert(
    input_path: str | Path,
    output_path: Optional[str | Path] = None,
    *,
    backend: BackendChoice = "auto",
) -> ConversionResult:
    """Convert a `.docx`, `.xlsx`, or `.pptx` file to PDF in-process."""
    return _get_default_converter(backend).convert_file(input_path, output_path)


def convert_bytes(
    data: bytes | BinaryIO,
    *,
    filename_hint: Optional[str] = None,
    fmt: Optional[OfficeFormat] = None,
    backend: BackendChoice = "auto",
) -> bytes:
    """Convert raw Office bytes/stream directly to PDF bytes entirely in RAM (zero temp files)."""
    res = _get_default_converter(backend).convert_bytes(data, filename_hint=filename_hint, fmt=fmt)
    assert res.pdf_bytes is not None
    return res.pdf_bytes


def convert_batch(
    inputs: Sequence[str | Path | tuple[str | Path, Optional[str | Path]]],
    *,
    max_workers: int = 4,
    mode: str = "thread",
    backend: BackendChoice = "auto",
) -> list[ConversionResult]:
    """Convert a batch of Office files concurrently with bounded memory."""
    opts = ConversionOptions(backend=backend)
    with ConverterPool(max_workers=max_workers, mode=mode, options=opts) as pool:  # type: ignore[arg-type]
        return pool.convert_batch(inputs)


__all__ = [
    "__version__",
    "AsyncConverterPool",
    "BackendChoice",
    "ConversionOptions",
    "ConversionResult",
    "ConverterPool",
    "OfficeConverter",
    "OfficeFormat",
    "UnsupportedOfficeFormatError",
    "convert",
    "convert_batch",
    "convert_bytes",
    "detect_office_format",
    "get_current_rss_mb",
]
