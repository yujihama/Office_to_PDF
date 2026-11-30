"""Memory-bounded concurrent conversion pool (`ThreadPool`, `ProcessPool`, and `asyncio`).

Why this eliminates LibreOffice's concurrent startup bottleneck:
- No `soffice.bin` subprocess cold-start, no `javaldx` probe, and no profile directory lockfiles.
- In `"thread"` mode (default), workers share a single process and font catalog (~60-95 MB total RSS
  even at 8-16x concurrency), releasing the GIL during Cairo C PDF surface rendering.
- In `"process"` mode (for strict isolation on huge untrusted files), `max_tasks_per_child` and an
  RSS soft-limit trigger `gc.collect()` or worker recycling so long-lived servers never leak RAM.
"""

from __future__ import annotations

import asyncio
from concurrent.futures import Executor, ProcessPoolExecutor, ThreadPoolExecutor, as_completed
from dataclasses import dataclass
import gc
from io import BytesIO
import os
from pathlib import Path
import resource
import sys
import threading
import time
from typing import BinaryIO, Literal, Optional, Sequence

from .backends import BackendChoice, create_backend
from .parsers import OfficeFormat, detect_office_format, iter_office_pages


def get_current_rss_mb() -> float:
    """Return current resident set size (RSS) of this process in MiB."""
    if sys.platform.startswith("linux"):
        try:
            with open("/proc/self/status", "r", encoding="utf-8") as fh:
                for line in fh:
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) / 1024.0
        except Exception:
            pass
    usage = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    if sys.platform == "darwin":
        return usage / (1024.0 * 1024.0)
    return usage / 1024.0


@dataclass(frozen=True, slots=True)
class ConversionOptions:
    backend: BackendChoice = "auto"
    max_image_px: int = 1600
    custom_ttf_path: Optional[str] = None
    gc_threshold_rss_mb: float = 256.0


@dataclass(frozen=True, slots=True)
class ConversionResult:
    input_name: str
    output_path: Optional[str]
    format: OfficeFormat
    backend_used: str
    pages: int
    pdf_size_bytes: int
    elapsed_ms: float
    worker_rss_mb: float
    pdf_bytes: Optional[bytes] = None


class OfficeConverter:
    """Thread-safe, reusable single-instance converter sharing font & backend state."""

    def __init__(self, options: Optional[ConversionOptions] = None) -> None:
        self.options = options or ConversionOptions()
        self._backend = create_backend(self.options.backend, custom_ttf_path=self.options.custom_ttf_path)

    @property
    def backend_name(self) -> str:
        return self._backend.name

    def convert_file(self, input_path: str | Path, output_path: Optional[str | Path] = None) -> ConversionResult:
        t0 = time.perf_counter()
        in_p = Path(input_path)
        fmt = detect_office_format(in_p, filename_hint=in_p.name)
        out_p = Path(output_path) if output_path is not None else in_p.with_suffix(".pdf")
        out_p.parent.mkdir(parents=True, exist_ok=True)

        pages_iter = iter_office_pages(in_p, fmt=fmt, measure_fn=self._backend.measure_text)
        with open(out_p, "wb") as out_fh:
            page_count = self._backend.render_pages(pages_iter, out_fh, max_image_px=self.options.max_image_px)

        pdf_size = out_p.stat().st_size
        rss_now = self._maybe_gc()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return ConversionResult(
            input_name=in_p.name,
            output_path=str(out_p),
            format=fmt,
            backend_used=self._backend.name,
            pages=page_count,
            pdf_size_bytes=pdf_size,
            elapsed_ms=elapsed_ms,
            worker_rss_mb=rss_now,
        )

    def convert_bytes(
        self,
        data: bytes | BinaryIO,
        filename_hint: Optional[str] = None,
        fmt: Optional[OfficeFormat] = None,
    ) -> ConversionResult:
        t0 = time.perf_counter()
        resolved_fmt = fmt or detect_office_format(data, filename_hint=filename_hint)
        pages_iter = iter_office_pages(data, fmt=resolved_fmt, measure_fn=self._backend.measure_text, filename_hint=filename_hint)
        out_buf = BytesIO()
        page_count = self._backend.render_pages(pages_iter, out_buf, max_image_px=self.options.max_image_px)
        pdf_raw = out_buf.getvalue()
        rss_now = self._maybe_gc()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return ConversionResult(
            input_name=filename_hint or f"memory.{resolved_fmt}",
            output_path=None,
            format=resolved_fmt,
            backend_used=self._backend.name,
            pages=page_count,
            pdf_size_bytes=len(pdf_raw),
            elapsed_ms=elapsed_ms,
            worker_rss_mb=rss_now,
            pdf_bytes=pdf_raw,
        )

    def _maybe_gc(self) -> float:
        rss = get_current_rss_mb()
        if rss > self.options.gc_threshold_rss_mb:
            gc.collect()
            rss = get_current_rss_mb()
        return rss


# Process-worker singleton for `mode="process"`
_PROC_CONVERTER: Optional[OfficeConverter] = None


def _process_worker_convert_file(
    input_path: str,
    output_path: Optional[str],
    options: ConversionOptions,
) -> ConversionResult:
    global _PROC_CONVERTER
    if _PROC_CONVERTER is None or _PROC_CONVERTER.options != options:
        _PROC_CONVERTER = OfficeConverter(options)
    return _PROC_CONVERTER.convert_file(input_path, output_path)


class ConverterPool:
    """Bounded-concurrency batch & server pool supporting `"thread"` and `"process"` modes."""

    def __init__(
        self,
        max_workers: Optional[int] = None,
        mode: Literal["thread", "process"] = "thread",
        max_inflight: Optional[int] = None,
        max_tasks_per_worker: int = 100,
        options: Optional[ConversionOptions] = None,
    ) -> None:
        self.max_workers = max_workers or min(8, (os.cpu_count() or 2) * 2)
        self.mode = mode
        self.options = options or ConversionOptions()
        self._semaphore = threading.BoundedSemaphore(max_inflight or (self.max_workers * 2))
        self._converter = OfficeConverter(self.options) if mode == "thread" else None
        self._executor: Executor
        if mode == "process":
            # Python 3.11+ ProcessPoolExecutor supports max_tasks_per_child natively!
            self._executor = ProcessPoolExecutor(
                max_workers=self.max_workers,
                max_tasks_per_child=max_tasks_per_worker,
            )
        else:
            self._executor = ThreadPoolExecutor(max_workers=self.max_workers, thread_name_prefix="officelite")

    def submit_file(self, input_path: str | Path, output_path: Optional[str | Path] = None):
        in_s = str(input_path)
        out_s = str(output_path) if output_path is not None else None
        if self.mode == "thread":
            assert self._converter is not None

            def _task() -> ConversionResult:
                with self._semaphore:
                    return self._converter.convert_file(in_s, out_s)

            return self._executor.submit(_task)
        else:
            return self._executor.submit(_process_worker_convert_file, in_s, out_s, self.options)

    def convert_batch(
        self,
        jobs: Sequence[tuple[str | Path, Optional[str | Path]] | str | Path],
    ) -> list[ConversionResult]:
        """Convert multiple Office files concurrently while preserving input order."""
        futures = []
        for item in jobs:
            if isinstance(item, tuple):
                futures.append(self.submit_file(item[0], item[1]))
            else:
                futures.append(self.submit_file(item, None))
        return [f.result() for f in futures]

    def close(self) -> None:
        self._executor.shutdown(wait=True)

    def __enter__(self) -> "ConverterPool":
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()


class AsyncConverterPool:
    """Asyncio-native bounded pool ideal for FastAPI / Starlette / aiohttp servers."""

    def __init__(
        self,
        max_workers: int = 4,
        max_queue_size: int = 32,
        options: Optional[ConversionOptions] = None,
    ) -> None:
        self._converter = OfficeConverter(options)
        self._executor = ThreadPoolExecutor(max_workers=max_workers, thread_name_prefix="officelite-async")
        self._sem = asyncio.Semaphore(max_queue_size)

    async def convert_bytes(
        self,
        data: bytes,
        filename_hint: Optional[str] = None,
        fmt: Optional[OfficeFormat] = None,
    ) -> ConversionResult:
        async with self._sem:
            loop = asyncio.get_running_loop()
            return await loop.run_in_executor(
                self._executor,
                self._converter.convert_bytes,
                data,
                filename_hint,
                fmt,
            )

    async def convert_file(
        self,
        input_path: str | Path,
        output_path: Optional[str | Path] = None,
    ) -> ConversionResult:
        async with self._sem:
            loop = asyncio.get_running_loop()
            return await loop.run_in_executor(
                self._executor,
                self._converter.convert_file,
                input_path,
                output_path,
            )

    async def convert_many(self, paths: Sequence[str | Path], output_dir: Optional[str | Path] = None) -> list[ConversionResult]:
        tasks = []
        out_root = Path(output_dir) if output_dir else None
        for p in paths:
            in_p = Path(p)
            out_p = (out_root / f"{in_p.stem}.pdf") if out_root else None
            tasks.append(self.convert_file(in_p, out_p))
        return list(await asyncio.gather(*tasks))

    def shutdown(self) -> None:
        self._executor.shutdown(wait=True)
