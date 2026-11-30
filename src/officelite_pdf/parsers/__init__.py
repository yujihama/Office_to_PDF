"""Format dispatcher for OpenXML Office documents (`.docx`, `.xlsx`, `.pptx`)."""

from __future__ import annotations

from io import BytesIO
from pathlib import Path
from typing import BinaryIO, Iterator, Literal
import zipfile

from ..ir import PageIR
from ..ooxml_utils import MeasureFunc, default_heuristic_measure
from .docx_parser import parse_docx_pages
from .pptx_parser import parse_pptx_pages
from .xlsx_parser import parse_xlsx_pages

OfficeFormat = Literal["docx", "xlsx", "pptx"]


class UnsupportedOfficeFormatError(ValueError):
    """Raised when input is not a supported `.docx`, `.xlsx`, or `.pptx` OpenXML archive."""


def detect_office_format(source: str | Path | bytes | BinaryIO, filename_hint: str | None = None) -> OfficeFormat:
    hint = (filename_hint or (str(source) if isinstance(source, (str, Path)) else "")).lower()
    if hint.endswith((".docx", ".docm", ".dotx")):
        return "docx"
    if hint.endswith((".xlsx", ".xlsm", ".xltx")):
        return "xlsx"
    if hint.endswith((".pptx", ".pptm", ".potx")):
        return "pptx"

    # Inspect ZIP entries for stream/bytes inputs without extension
    raw: bytes
    if isinstance(source, bytes):
        raw = source
    elif isinstance(source, (str, Path)):
        with open(source, "rb") as fh:
            raw = fh.read()
    else:
        pos = source.tell()
        raw = source.read()
        source.seek(pos)

    try:
        with zipfile.ZipFile(BytesIO(raw), "r") as zf:
            names = set(zf.namelist())
            if "word/document.xml" in names:
                return "docx"
            if "xl/workbook.xml" in names:
                return "xlsx"
            if "ppt/presentation.xml" in names:
                return "pptx"
    except zipfile.BadZipFile as exc:
        raise UnsupportedOfficeFormatError(
            "Input is not a valid OpenXML ZIP archive (.docx / .xlsx / .pptx). Legacy binary .doc/.xls/.ppt are not supported."
        ) from exc

    raise UnsupportedOfficeFormatError(f"Unsupported Office document format (hint={filename_hint!r}).")


def iter_office_pages(
    source: str | Path | bytes | BinaryIO,
    fmt: OfficeFormat | None = None,
    measure_fn: MeasureFunc = default_heuristic_measure,
    filename_hint: str | None = None,
) -> Iterator[PageIR]:
    resolved_fmt = fmt or detect_office_format(source, filename_hint=filename_hint)
    src_norm = str(source) if isinstance(source, Path) else source
    if resolved_fmt == "docx":
        return parse_docx_pages(src_norm, measure_fn=measure_fn)
    if resolved_fmt == "xlsx":
        return parse_xlsx_pages(src_norm, measure_fn=measure_fn)
    if resolved_fmt == "pptx":
        return parse_pptx_pages(src_norm, measure_fn=measure_fn)
    raise UnsupportedOfficeFormatError(f"Unsupported format: {resolved_fmt}")
