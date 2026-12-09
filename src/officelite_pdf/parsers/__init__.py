"""Format dispatcher for OpenXML Office documents (`.docx`, `.xlsx`, `.pptx`)."""

from __future__ import annotations

from pathlib import Path
from typing import BinaryIO, Iterator

from ..ir import PageIR
from ..ooxml_utils import MeasureFunc, default_heuristic_measure
from ..safe_zip import (
    OfficeFormat,
    OfficeSecurityError,
    SafeOOXMLZip,
    UnsupportedOfficeFormatError,
)
from .docx_parser import parse_docx_pages
from .pptx_parser import parse_pptx_pages
from .xlsx_parser import parse_xlsx_pages


def detect_office_format(source: str | Path | bytes | BinaryIO, filename_hint: str | None = None) -> OfficeFormat:
    """Inspect and validate the actual OpenXML ZIP archive (never trusting file extensions blindly)."""
    with SafeOOXMLZip(source) as szf:
        if szf.detected_format is not None:
            return szf.detected_format

    # Fallback error message including hint context
    raise UnsupportedOfficeFormatError(
        f"Unsupported or invalid Office OpenXML document format (hint={filename_hint!r}). "
        "Only valid .docx, .xlsx, and .pptx OpenXML ZIP archives are supported."
    )


def iter_office_pages(
    source: str | Path | bytes | BinaryIO,
    fmt: OfficeFormat | None = None,
    measure_fn: MeasureFunc = default_heuristic_measure,
    filename_hint: str | None = None,
) -> Iterator[PageIR]:
    resolved_fmt = fmt or detect_office_format(source, filename_hint=filename_hint)
    if resolved_fmt == "docx":
        return parse_docx_pages(source, measure_fn=measure_fn)
    if resolved_fmt == "xlsx":
        return parse_xlsx_pages(source, measure_fn=measure_fn)
    if resolved_fmt == "pptx":
        return parse_pptx_pages(source, measure_fn=measure_fn)
    raise UnsupportedOfficeFormatError(f"Unsupported format: {resolved_fmt}")


__all__ = [
    "OfficeFormat",
    "OfficeSecurityError",
    "UnsupportedOfficeFormatError",
    "detect_office_format",
    "iter_office_pages",
]
