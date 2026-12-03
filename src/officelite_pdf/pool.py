"""Converter objects and bounded concurrent pools on top of the native engine.

The heavy lifting happens in Rust (`officelite_pdf._native`) with the GIL released, so a
plain thread pool converts documents on all CPU cores inside a single process.
"""

from __future__ import annotations

import asyncio
from concurrent.futures import Executor, Future, ProcessPoolExecutor, ThreadPoolExecutor
from dataclasses import dataclass, field
import os
from pathlib import Path
import sys
import threading
import time
from typing import BinaryIO, Literal, Optional, Sequence, Union

from . import _native

OfficeFormat = Literal["docx", "xlsx", "pptx"]
# "cairo" / "reportlab" are accepted for backwards compatibility and mean the same as "native".
BackendChoice = Literal["auto", "native", "cairo", "reportlab"]

UnsupportedOfficeFormatError = _native.UnsupportedOfficeFormatError
ConversionError = _native.ConversionError

PathLike = Union[str, Path]


def get_current_rss_mb() -> float:
    """Return the current resident set size (RSS) of this process in MiB."""
    if sys.platform.startswith("linux"):
        try:
            with open("/proc/self/status", "r", encoding="utf-8") as fh:
                for line in fh:
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) / 1024.0
        except Exception:
            pass
    try:
        import resource  # not available on Windows
    except ImportError:
        return 0.0
    # Note: outside Linux this is the *peak* RSS, the closest portable figure.
    usage = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    if sys.platform == "darwin":
        return usage / (1024.0 * 1024.0)
    return usage / 1024.0


@dataclass(frozen=True)
class ConversionOptions:
    """Settings for a conversion.

    compress_level   PDF compression 0-9. Lower = less CPU, larger files (default 3).
    sheet_gridlines  Spreadsheets: True/False forces gridlines, None follows the sheet's print setting.
    sheet_fit_width  Spreadsheets: shrink wide sheets to one page width.
    max_pages        Stop after N pages (0 = no limit); handy for previews.
    font_dirs        Extra font directories / font files searched before the system fonts.
    language         Glyph style for Chinese characters shared by Chinese, Japanese and Korean:
                     "ja", "zh-CN", "zh-TW" or "ko". None = detect from the document.
    output_format    "pdf" (default), "png" or "jpeg": images are produced one per page.
    dpi              Image resolution (dots per inch), default 150.
    jpeg_quality     JPEG quality 1-100, default 90.
    image_threads    Threads that encode pages in parallel (0 = CPU cores).
    sheet_layout     Spreadsheets: "print" (default, the workbook's print settings), "auto" (one
                     page while readable, otherwise readable pages split at natural boundaries
                     such as blank rows, table ends, headings and gaps between shapes),
                     "one-page" (always one page) or "content" (one page as large as the sheet).
                     Also "rows" (long table: all columns on the page width, split by rows),
                     "columns" (wide table: all rows on the page height, split by columns) and
                     "flow" (diagram: readable tiles that overlap a little).
    sheet_min_font   Automatic layouts: smallest typical text size in points after shrinking (default 7).
    sheet_options    Settings for particular sheets, overriding the two above. Keys are sheet
                     names, "#2" (tab position) or "*" (every sheet); values are a dict such as
                     {"layout": "rows", "range": "A1:K300", "repeat_rows": "1:2",
                     "repeat_cols": "A:B", "overlap": "10%", "min_font": 8, "skip": True}
                     or the same as text: "layout=rows,repeat-rows=1:2". A list of rule strings
                     ("Sheet1:layout=rows") is accepted too.

    `backend`, `max_image_px`, `custom_ttf_path` and `gc_threshold_rss_mb` exist for
    compatibility with version 0.1. `custom_ttf_path` is treated as an extra font file;
    the others are ignored (images are embedded without re-encoding, memory is freed
    deterministically by the native engine).
    """

    backend: BackendChoice = "auto"
    compress_level: int = 3
    sheet_gridlines: Optional[bool] = None
    sheet_fit_width: bool = False
    max_pages: int = 0
    font_dirs: tuple = field(default_factory=tuple)
    language: Optional[str] = None
    output_format: str = "pdf"
    dpi: float = 150.0
    jpeg_quality: int = 90
    image_threads: int = 0
    sheet_layout: str = "print"
    sheet_min_font: float = 7.0
    sheet_options: object = None
    max_image_px: int = 0
    custom_ttf_path: Optional[str] = None
    gc_threshold_rss_mb: float = 0.0

    def __post_init__(self) -> None:
        if self.output_format.lower() not in ("pdf", "png", "jpg", "jpeg"):
            raise ValueError(f"unknown output_format {self.output_format!r} (use 'pdf', 'png' or 'jpeg')")
        layouts = ("print", "auto", "one-page", "content", "rows", "columns", "flow")
        if self.sheet_layout.lower().replace("_", "-") not in layouts:
            raise ValueError(f"unknown sheet_layout {self.sheet_layout!r} (use one of {', '.join(layouts)})")
        if not 1.0 <= float(self.sheet_min_font) <= 72.0:
            raise ValueError("sheet_min_font must be between 1 and 72 points")
        _native.check_sheet_rules(self.sheet_rules())

    def sheet_rules(self) -> list:
        """`sheet_options` as rule strings ("Sheet1:layout=rows,repeat-rows=1:2")."""
        opts = self.sheet_options
        if not opts:
            return []
        if isinstance(opts, str):
            return [line for line in (l.strip() for l in opts.splitlines()) if line and not line.startswith("//")]
        if isinstance(opts, (list, tuple)):
            return [str(r) for r in opts]
        rules = []
        for sheet, settings in dict(opts).items():
            if isinstance(settings, str):
                text = settings
            else:
                parts = []
                for key, value in dict(settings).items():
                    key = str(key).replace("_", "-")
                    if value is None:
                        value = "none"
                    elif isinstance(value, bool):
                        value = "true" if value else "false"
                    parts.append(f"{key}={value}")
                text = ",".join(parts)
            rules.append(f"{sheet}:{text}")
        return rules

    def _native_kwargs(self) -> dict:
        dirs = [str(d) for d in self.font_dirs]
        if self.custom_ttf_path:
            dirs.insert(0, str(self.custom_ttf_path))
        return {
            "compress_level": int(self.compress_level),
            "gridlines": self.sheet_gridlines,
            "fit_width": bool(self.sheet_fit_width),
            "max_pages": int(self.max_pages),
            "font_dirs": dirs,
            "language": self.language,
            "sheet_layout": self.sheet_layout,
            "min_font": float(self.sheet_min_font),
            "sheet_rules": self.sheet_rules(),
        }

    @property
    def is_image(self) -> bool:
        return self.output_format.lower() in ("png", "jpg", "jpeg")

    @property
    def image_extension(self) -> str:
        return ".png" if self.output_format.lower() == "png" else ".jpg"

    def _image_kwargs(self) -> dict:
        kw = self._native_kwargs()
        kw.update(
            image_format=self.output_format.lower(),
            dpi=float(self.dpi),
            jpeg_quality=int(self.jpeg_quality),
            threads=int(self.image_threads),
        )
        return kw


@dataclass(frozen=True)
class ConversionResult:
    input_name: str
    output_path: Optional[str]
    format: str
    backend_used: str
    pages: int
    pdf_size_bytes: int
    elapsed_ms: float
    worker_rss_mb: float
    pdf_bytes: Optional[bytes] = None
    # Image output: one entry per page (paths for files, bytes for in-memory conversion).
    output_paths: tuple = ()
    images: Optional[list] = None


def detect_office_format(source: Union[PathLike, bytes, BinaryIO], filename_hint: Optional[str] = None) -> str:
    """Return "docx", "xlsx" or "pptx" by inspecting the package contents."""
    if isinstance(source, (str, Path)):
        hint = filename_hint or str(source)
        with open(source, "rb") as fh:
            data = fh.read()
    else:
        hint = filename_hint
        data = _read_all(source)
    return _native.detect_format(data, hint)


def _read_all(data: Union[bytes, bytearray, memoryview, BinaryIO]) -> bytes:
    if isinstance(data, bytes):
        return data
    if isinstance(data, (bytearray, memoryview)):
        return bytes(data)
    pos = data.tell() if hasattr(data, "tell") else None
    raw = data.read()
    if pos is not None and hasattr(data, "seek"):
        try:
            data.seek(pos)
        except Exception:
            pass
    return raw


class OfficeConverter:
    """Reusable, thread-safe converter. Fonts are scanned once per process and shared."""

    backend_name = "native"

    def __init__(self, options: Optional[ConversionOptions] = None) -> None:
        self.options = options or ConversionOptions()
        self._kw = self.options._native_kwargs()

    def convert_file(self, input_path: PathLike, output_path: Optional[PathLike] = None) -> ConversionResult:
        """Convert a file. For image output, `output_path` is the base name: pages are written as
        `<base>-1.png`, `<base>-2.png`, ... (an extension on `output_path` is ignored)."""
        t0 = time.perf_counter()
        in_p = Path(input_path)
        if self.options.is_image:
            base = Path(output_path) if output_path is not None else in_p.with_suffix("")
            if base.suffix.lower() in (".pdf", ".png", ".jpg", ".jpeg"):
                base = base.with_suffix("")
            fmt, pages, size, paths = _native.convert_file_to_images(in_p, base, **self.options._image_kwargs())
            paths = tuple(str(p) for p in paths)
            return ConversionResult(
                input_name=in_p.name,
                output_path=paths[0] if paths else None,
                format=fmt,
                backend_used=self.backend_name,
                pages=pages,
                pdf_size_bytes=size,
                elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                worker_rss_mb=get_current_rss_mb(),
                output_paths=paths,
            )
        out_p = Path(output_path) if output_path is not None else in_p.with_suffix(".pdf")
        fmt, pages, size = _native.convert_file(in_p, out_p, **self._kw)
        return ConversionResult(
            input_name=in_p.name,
            output_path=str(out_p),
            format=fmt,
            backend_used=self.backend_name,
            pages=pages,
            pdf_size_bytes=size,
            elapsed_ms=(time.perf_counter() - t0) * 1000.0,
            worker_rss_mb=get_current_rss_mb(),
        )

    def convert_bytes(
        self,
        data: Union[bytes, bytearray, memoryview, BinaryIO],
        filename_hint: Optional[str] = None,
        fmt: Optional[str] = None,
    ) -> ConversionResult:
        t0 = time.perf_counter()
        raw = _read_all(data)
        hint = filename_hint or (f"memory.{fmt}" if fmt else None)
        if self.options.is_image:
            images, detected, pages = _native.convert_bytes_to_images(raw, hint, **self.options._image_kwargs())
            return ConversionResult(
                input_name=filename_hint or f"memory.{detected}",
                output_path=None,
                format=detected,
                backend_used=self.backend_name,
                pages=pages,
                pdf_size_bytes=sum(len(i) for i in images),
                elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                worker_rss_mb=get_current_rss_mb(),
                images=list(images),
            )
        pdf, detected, pages = _native.convert_bytes(raw, hint, **self._kw)
        return ConversionResult(
            input_name=filename_hint or f"memory.{detected}",
            output_path=None,
            format=detected,
            backend_used=self.backend_name,
            pages=pages,
            pdf_size_bytes=len(pdf),
            elapsed_ms=(time.perf_counter() - t0) * 1000.0,
            worker_rss_mb=get_current_rss_mb(),
            pdf_bytes=pdf,
        )


def _process_worker_convert_file(input_path: str, output_path: Optional[str], options: ConversionOptions) -> ConversionResult:
    return OfficeConverter(options).convert_file(input_path, output_path)


class ConverterPool:
    """Bounded batch/server pool.

    mode="thread" (default): one process, all cores (the native engine releases the GIL).
    mode="process": separate worker processes, for callers who want OS-level isolation.
    """

    def __init__(
        self,
        max_workers: Optional[int] = None,
        mode: Literal["thread", "process"] = "thread",
        max_inflight: Optional[int] = None,
        max_tasks_per_worker: int = 1000,
        options: Optional[ConversionOptions] = None,
    ) -> None:
        self.max_workers = max_workers or (os.cpu_count() or 2)
        self.mode = mode
        self.options = options or ConversionOptions()
        if self.options.is_image and self.options.image_threads == 0 and self.max_workers > 1:
            # Files already run in parallel: do not also fan out every file's page encoding.
            from dataclasses import replace

            self.options = replace(self.options, image_threads=1)
        self._semaphore = threading.BoundedSemaphore(max_inflight or self.max_workers * 2)
        self._converter = OfficeConverter(self.options)
        self._executor: Executor
        if mode == "process":
            kwargs = {"max_tasks_per_child": max_tasks_per_worker} if sys.version_info >= (3, 11) else {}
            self._executor = ProcessPoolExecutor(max_workers=self.max_workers, **kwargs)
        else:
            self._executor = ThreadPoolExecutor(max_workers=self.max_workers, thread_name_prefix="officelite")

    def submit_file(self, input_path: PathLike, output_path: Optional[PathLike] = None) -> "Future[ConversionResult]":
        in_s = str(input_path)
        out_s = str(output_path) if output_path is not None else None
        if self.mode == "process":
            return self._executor.submit(_process_worker_convert_file, in_s, out_s, self.options)

        def _task() -> ConversionResult:
            with self._semaphore:
                return self._converter.convert_file(in_s, out_s)

        return self._executor.submit(_task)

    def submit_bytes(self, data: bytes, filename_hint: Optional[str] = None) -> "Future[ConversionResult]":
        if self.mode == "process":
            raise ValueError("submit_bytes is only available in thread mode")

        def _task() -> ConversionResult:
            with self._semaphore:
                return self._converter.convert_bytes(data, filename_hint)

        return self._executor.submit(_task)

    def convert_batch(
        self,
        jobs: Sequence[Union[PathLike, tuple]],
        return_exceptions: bool = False,
    ) -> list:
        """Convert many files concurrently, preserving input order.

        With `return_exceptions=True` a failed file yields its exception object instead of
        aborting the whole batch.
        """
        futures = []
        for item in jobs:
            if isinstance(item, tuple):
                futures.append(self.submit_file(item[0], item[1]))
            else:
                futures.append(self.submit_file(item, None))
        results = []
        for f in futures:
            try:
                results.append(f.result())
            except Exception as exc:  # noqa: BLE001 - reported to the caller
                if not return_exceptions:
                    raise
                results.append(exc)
        return results

    def close(self) -> None:
        self._executor.shutdown(wait=True)

    def __enter__(self) -> "ConverterPool":
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()


class AsyncConverterPool:
    """asyncio front-end for web servers (FastAPI / Starlette / aiohttp).

    `max_queue_size` bounds the number of requests admitted at once (back-pressure).
    """

    def __init__(
        self,
        max_workers: Optional[int] = None,
        max_queue_size: int = 32,
        options: Optional[ConversionOptions] = None,
    ) -> None:
        self._converter = OfficeConverter(options)
        self._executor = ThreadPoolExecutor(max_workers=max_workers or (os.cpu_count() or 2), thread_name_prefix="officelite-async")
        self._max_queue_size = max_queue_size
        self._sem: Optional[asyncio.Semaphore] = None

    def _semaphore(self) -> asyncio.Semaphore:
        # Created lazily so the pool can be constructed before the event loop exists.
        if self._sem is None:
            self._sem = asyncio.Semaphore(self._max_queue_size)
        return self._sem

    async def convert_bytes(self, data: bytes, filename_hint: Optional[str] = None, fmt: Optional[str] = None) -> ConversionResult:
        async with self._semaphore():
            loop = asyncio.get_running_loop()
            return await loop.run_in_executor(self._executor, self._converter.convert_bytes, data, filename_hint, fmt)

    async def convert_file(self, input_path: PathLike, output_path: Optional[PathLike] = None) -> ConversionResult:
        async with self._semaphore():
            loop = asyncio.get_running_loop()
            return await loop.run_in_executor(self._executor, self._converter.convert_file, input_path, output_path)

    async def convert_many(self, paths: Sequence[PathLike], output_dir: Optional[PathLike] = None) -> list:
        out_root = Path(output_dir) if output_dir else None
        in_paths = [Path(p) for p in paths]
        # `report.docx` + `report.xlsx` in one folder -> `report_docx.pdf`, `report_xlsx.pdf`
        stems = [p.stem for p in in_paths]
        tasks = []
        for in_p in in_paths:
            name = f"{in_p.stem}.pdf" if stems.count(in_p.stem) == 1 else f"{in_p.stem}_{in_p.suffix.lstrip('.').lower()}.pdf"
            out_p = (out_root / name) if out_root else (in_p.with_name(name) if stems.count(in_p.stem) > 1 else None)
            tasks.append(self.convert_file(in_p, out_p))
        return list(await asyncio.gather(*tasks))

    def shutdown(self) -> None:
        self._executor.shutdown(wait=True)
