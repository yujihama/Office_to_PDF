"""Unified Dual-Engine converter objects and memory-bounded concurrent pools.

Architecture (Option B — Hybrid Rust Primary + Pure-Python Streaming Fallback):
- Primary engine (`backend="auto"` when `officelite_pdf._native` is compiled, or `backend="native"`):
  Executes inside the zero-dependency Rust engine with the GIL released, scaling across all CPU
  cores inside a single process (`mode="thread"`) and supporting PDF + PNG/JPEG output + Excel
  `sheet_layout` / `sheet_options`.
- Fallback / explicit Python engine (`backend="auto"` when `_native` is not built, or explicit
  `backend="python" | "reportlab" | "cairo"`):
  Executes the zero-Office-wrapper Pure-Python v0.2.0 streaming OOXML engine (`lxml` + `Pillow` +
  `ReportLab` / `Cairo`) with adaptive `mode="auto"` process/thread topology, `/DCTDecode` JPEG
  passthrough, `SafeOOXMLZip` single-pass bomb defense, and `_AdaptiveGCGuard`.
- Commercial governance across ALL backends:
  Binary SFNT/TTC `OS/2.fsType` inspection (`font_guard.py` + Rust `fonts.rs`), `license_policy`,
  and RFC 6266 / RFC 5987 UTF-8 `Content-Disposition` sanitization.
"""

from __future__ import annotations

import asyncio
from concurrent.futures import (
    FIRST_COMPLETED,
    Executor,
    Future,
    ProcessPoolExecutor,
    ThreadPoolExecutor,
    wait,
)
from dataclasses import dataclass, field, replace
import gc
from io import BytesIO
import multiprocessing
import os
from pathlib import Path
import re
import sys
import threading
import time
from typing import TYPE_CHECKING, BinaryIO, Literal, Optional, Sequence, Union
from urllib.parse import quote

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
from .font_guard import assert_font_embeddable
from .safe_zip import DEFAULT_SECURITY_LIMITS, OfficeFormat, SecurityLimits, validate_ooxml_archive

if TYPE_CHECKING:
    from .backends.base import PDFRendererBackend

PoolMode = Literal["auto", "thread", "process"]
PathLike = Union[str, Path]

_IS_LINUX = sys.platform.startswith("linux")
_IS_DARWIN = sys.platform == "darwin"
_SUPPORTS_MAX_TASKS_PER_CHILD = sys.version_info >= (3, 11)
_PAGE_SIZE_BYTES = (
    os.sysconf("SC_PAGE_SIZE")
    if hasattr(os, "sysconf") and "SC_PAGE_SIZE" in getattr(os, "sysconf_names", ())
    else 4096
)
_PAGE_SIZE_MB = _PAGE_SIZE_BYTES / (1024.0 * 1024.0)

_ALLOWED_LAYOUTS = ("print", "auto", "one-page", "content", "rows", "columns", "flow")
_ALLOWED_RULE_KEYS = frozenset(
    {"layout", "range", "repeat-rows", "repeat-cols", "overlap", "min-font", "skip", "gridlines", "fit-width"}
)
_FONT_FILE_EXTS = {".ttf", ".otf", ".ttc", ".otc"}


def sanitize_pdf_content_disposition(
    raw_filename: Optional[str],
    disposition: Literal["inline", "attachment"] = "inline",
) -> tuple[str, str]:
    """Sanitize an untrusted upload filename and build an RFC 6266 / RFC 5987 safe header."""
    candidate = (raw_filename or "document").strip()
    leaf = re.split(r"[/\\]", candidate)[-1]
    leaf = re.sub(r'[\x00-\x1f\x7f"\\;]+', "_", leaf)
    stem = Path(leaf).stem.strip(" ._") or "document"
    stem = stem[:100]

    ascii_stem = re.sub(r"[^A-Za-z0-9._-]+", "_", stem).strip("._-") or "document"
    ascii_pdf = f"{ascii_stem[:100]}.pdf"
    utf8_pdf = f"{stem}.pdf"

    if utf8_pdf == ascii_pdf:
        return stem, f'{disposition}; filename="{ascii_pdf}"'

    encoded_utf8 = quote(utf8_pdf, safe="")
    return stem, f"{disposition}; filename=\"{ascii_pdf}\"; filename*=UTF-8''{encoded_utf8}"


def get_current_rss_mb() -> float:
    """Return current resident set size (RSS) of this process in MiB via single-line `/proc/self/statm`."""
    if _IS_LINUX:
        try:
            with open("/proc/self/statm", "rb") as fh:
                parts = fh.read(64).split()
                if len(parts) >= 2:
                    return int(parts[1]) * _PAGE_SIZE_MB
        except Exception:
            pass
    try:
        import resource  # not available on Windows
    except ImportError:
        return 0.0
    usage = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    if _IS_DARWIN:
        return usage / (1024.0 * 1024.0)
    return usage / 1024.0


def get_process_tree_rss_mb(extra_pids: Sequence[int] = ()) -> float:
    """Return combined RSS of current process plus active worker child PIDs on Linux."""
    total = get_current_rss_mb()
    if _IS_LINUX and extra_pids:
        seen = {os.getpid()}
        for pid in extra_pids:
            if pid <= 0 or pid in seen:
                continue
            seen.add(pid)
            try:
                with open(f"/proc/{pid}/statm", "rb") as fh:
                    parts = fh.read(64).split()
                    if len(parts) >= 2:
                        total += int(parts[1]) * _PAGE_SIZE_MB
            except Exception:
                pass
    return total


def _detect_cgroup_memory_limit_mb() -> Optional[float]:
    if not _IS_LINUX:
        return None
    for path in ("/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"):
        try:
            with open(path, "r", encoding="utf-8") as fh:
                val = fh.read().strip()
            if val and val != "max":
                lim_b = int(val)
                if 0 < lim_b < (1 << 50):
                    return lim_b / (1024.0 * 1024.0)
        except Exception:
            pass
    return None


def _is_main_spawn_safe() -> bool:
    """Return True if `__main__` can safely use `multiprocessing` `'spawn'` without re-running top-level code."""
    main_mod = sys.modules.get("__main__")
    if main_mod is None:
        return False
    if getattr(main_mod, "__spec__", None) is not None:
        return True
    main_file = getattr(main_mod, "__file__", None)
    if not main_file or not os.path.isfile(main_file):
        return False
    try:
        with open(main_file, "r", encoding="utf-8", errors="ignore") as fh:
            src = fh.read(65536)
        return "__main__" in src
    except Exception:
        return False


def _ensure_src_on_pythonpath() -> None:
    """Propagate package parent directory into `PYTHONPATH` so `spawn` workers find uninstalled checkouts."""
    pkg_parent = str(Path(__file__).resolve().parents[1])
    cur = os.environ.get("PYTHONPATH", "")
    paths = cur.split(os.pathsep) if cur else []
    if pkg_parent not in paths:
        os.environ["PYTHONPATH"] = f"{pkg_parent}{os.pathsep}{cur}" if cur else pkg_parent


def _will_use_native(backend: BackendChoice) -> bool:
    if backend == "native":
        return True
    if backend == "auto":
        return has_native_engine()
    return False


def resolve_pool_topology(
    mode: PoolMode,
    max_workers: Optional[int],
    batch_size: Optional[int] = None,
    *,
    use_native: bool = False,
) -> tuple[Literal["thread", "process"], int]:
    """Select optimal concurrency mode & worker count for either GIL-free Rust or Pure-Python engines."""
    cpus = max(1, os.cpu_count() or 2)
    if mode == "thread":
        default_w = cpus if use_native else min(4, cpus)
        return "thread", max(1, max_workers or default_w)
    if mode == "process":
        default_w = cpus if use_native else min(8, cpus)
        return "process", max(1, max_workers or default_w)

    # mode == "auto": Rust releases the GIL so 1 process with threads scales across all cores cleanly.
    if use_native:
        return "thread", max(1, max_workers or cpus)

    mem_lim = _detect_cgroup_memory_limit_mb()
    if (
        cpus <= 1
        or not _is_main_spawn_safe()
        or (mem_lim is not None and mem_lim < 384.0)
        or (batch_size is not None and batch_size <= 4)
    ):
        return "thread", max(1, max_workers or min(4, cpus))
    return "process", max(1, max_workers or min(8, cpus))


class _AdaptiveGCGuard:
    """Throttled RSS sampler & hysteresis/cooldown GC trigger preventing Stop-the-World GC spirals."""

    def __init__(self, threshold_mb: float) -> None:
        self.threshold_mb = threshold_mb
        self._lock = threading.Lock()
        self._cached_rss = 0.0
        self._last_sample_t = 0.0
        self._sample_counter = 0
        self._last_gc_t = 0.0
        self._post_gc_baseline = threshold_mb

    def check(self) -> float:
        now = time.monotonic()
        self._sample_counter += 1
        if self._cached_rss > 0.0 and (self._sample_counter & 15) != 0 and (now - self._last_sample_t) < 1.0:
            return self._cached_rss

        rss = get_current_rss_mb()
        self._cached_rss = rss
        self._last_sample_t = now

        if self.threshold_mb <= 0.0:
            return rss

        effective_trigger = max(self.threshold_mb, self._post_gc_baseline + 24.0)
        if rss > effective_trigger and (now - self._last_gc_t) >= 10.0:
            if self._lock.acquire(blocking=False):
                try:
                    if (now - self._last_gc_t) >= 10.0:
                        gc.collect(generation=1)
                        rss_after = get_current_rss_mb()
                        if rss_after > effective_trigger:
                            gc.collect()
                            rss_after = get_current_rss_mb()
                        self._last_gc_t = time.monotonic()
                        self._post_gc_baseline = max(self.threshold_mb, rss_after)
                        self._cached_rss = rss_after
                        rss = rss_after
                finally:
                    self._lock.release()
        return rss


def _check_sheet_rules_fallback(rules: list[str]) -> None:
    """Validate `sheet_options` rule strings in pure Python when `_native` is not compiled."""
    for rule in rules:
        if ":" not in rule:
            raise ValueError(f"invalid sheet rule {rule!r}: expected 'Sheet:setting=value'")
        sheet, body = rule.split(":", 1)
        if not sheet.strip():
            raise ValueError(f"invalid sheet rule {rule!r}: empty sheet selector")
        for item in body.split(","):
            item = item.strip()
            if not item:
                continue
            if "=" in item:
                k, v = item.split("=", 1)
                k = k.strip().lower().replace("_", "-")
                v = v.strip()
            else:
                k, v = item.lower().replace("_", "-"), "true"
            if k not in _ALLOWED_RULE_KEYS:
                raise ValueError(f"unknown sheet setting {k!r} in rule {rule!r}")
            if k == "layout" and v.lower().replace("_", "-") not in _ALLOWED_LAYOUTS:
                raise ValueError(f"unknown sheet layout {v!r} in rule {rule!r}")


@dataclass(frozen=True)
class ConversionOptions:
    """Unified settings for both the Rust native engine and Pure-Python streaming fallback engine."""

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
    max_image_px: int = 1600
    custom_ttf_path: Optional[str] = None
    gc_threshold_rss_mb: float = 256.0
    strict_commercial_fonts: bool = False
    license_policy: LicensePolicy = "allow_mpl_lgpl"
    security_limits: SecurityLimits = DEFAULT_SECURITY_LIMITS

    def __post_init__(self) -> None:
        if self.output_format.lower() not in ("pdf", "png", "jpg", "jpeg"):
            raise ValueError(f"unknown output_format {self.output_format!r} (use 'pdf', 'png' or 'jpeg')")
        if self.sheet_layout.lower().replace("_", "-") not in _ALLOWED_LAYOUTS:
            raise ValueError(
                f"unknown sheet_layout {self.sheet_layout!r} (use one of {', '.join(_ALLOWED_LAYOUTS)})"
            )
        if not 1.0 <= float(self.sheet_min_font) <= 72.0:
            raise ValueError("sheet_min_font must be between 1 and 72 points")
        if self.license_policy == "permissive_only" and self.backend == "cairo":
            raise PermissionError(
                "Backend 'cairo' (pycairo / libcairo: MPL-1.1 OR LGPL-2.1) is disabled under "
                "license_policy='permissive_only'. Use backend='native', 'reportlab', or 'auto'."
            )
        rules = self.sheet_rules()
        native = get_native_module()
        if native is not None:
            native.check_sheet_rules(rules)
        elif rules:
            _check_sheet_rules_fallback(rules)

    def sheet_rules(self) -> list[str]:
        """`sheet_options` serialized as rule strings (`'Sheet1:layout=rows,repeat-rows=1:2'`)."""
        opts = self.sheet_options
        if not opts:
            return []
        if isinstance(opts, str):
            return [line for line in (ln.strip() for ln in opts.splitlines()) if line and not line.startswith("//")]
        if isinstance(opts, (list, tuple)):
            return [str(r) for r in opts]
        rules = []
        for sheet, settings in dict(opts).items():  # type: ignore[arg-type]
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
    output_paths: tuple = ()
    images: Optional[list] = None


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


def detect_office_format(
    source: Union[PathLike, bytes, bytearray, memoryview, BinaryIO],
    filename_hint: Optional[str] = None,
) -> OfficeFormat:
    """Return `'docx'`, `'xlsx'`, or `'pptx'` by inspecting the OpenXML package contents."""
    native = get_native_module()
    if native is not None:
        if isinstance(source, (str, Path)):
            hint = filename_hint or str(source)
            with open(source, "rb") as fh:
                data = fh.read()
        else:
            hint = filename_hint
            data = _read_all(source)
        return native.detect_format(data, hint)  # type: ignore[return-value]

    from .parsers import detect_office_format as _py_detect

    if isinstance(source, (bytearray, memoryview)):
        source = bytes(source)
    return _py_detect(source, filename_hint=filename_hint)


def _render_pdf_bytes_to_images_python(
    pdf_bytes: bytes,
    *,
    image_format: str,
    dpi: float,
    jpeg_quality: int,
) -> list[bytes]:
    """Fallback PDF -> PNG/JPEG page rasterizer via `pypdfium2` + `Pillow` when `_native` is absent."""
    try:
        from PIL import Image  # noqa: F401
        import pypdfium2 as pdfium
    except ImportError as exc:
        raise ConversionError(
            "Image output ('png' / 'jpeg') without the compiled native Rust engine requires 'pypdfium2' and 'Pillow'."
        ) from exc

    fmt_upper = "PNG" if image_format.lower() == "png" else "JPEG"
    scale = float(dpi) / 72.0
    out_images: list[bytes] = []
    doc = pdfium.PdfDocument(pdf_bytes)
    try:
        for i in range(len(doc)):
            pil_img = doc[i].render(scale=scale).to_pil()
            if fmt_upper == "JPEG" and pil_img.mode != "RGB":
                pil_img = pil_img.convert("RGB")
            buf = BytesIO()
            if fmt_upper == "PNG":
                pil_img.save(buf, format="PNG")
            else:
                pil_img.save(buf, format="JPEG", quality=max(1, min(100, int(jpeg_quality))))
            out_images.append(buf.getvalue())
    finally:
        doc.close()
    return out_images


def _validate_explicit_font_paths(options: ConversionOptions) -> None:
    """Enforce binary SFNT `OS/2.fsType` embedding permissions on explicitly supplied font files."""
    candidates: list[Path] = []
    if options.custom_ttf_path:
        candidates.append(Path(options.custom_ttf_path))
    for d in options.font_dirs:
        p = Path(str(d))
        if p.suffix.lower() in _FONT_FILE_EXTS or p.is_file():
            candidates.append(p)
    for p in candidates:
        assert_font_embeddable(p, strict_commercial_fonts=options.strict_commercial_fonts)


class OfficeConverter:
    """Reusable, thread-safe converter supporting both Rust `_native` and Pure-Python engines."""

    def __init__(self, options: Optional[ConversionOptions] = None) -> None:
        self.options = options or ConversionOptions()
        _validate_explicit_font_paths(self.options)

        native = get_native_module()
        if self.options.backend == "native":
            if native is None:
                raise RuntimeError(
                    "Backend 'native' requested, but 'officelite_pdf._native' is not compiled. "
                    "Build with `maturin develop --release` or use backend='auto' / 'reportlab' / 'cairo'."
                )
            self._use_native = True
        elif self.options.backend == "auto":
            self._use_native = native is not None
        else:
            self._use_native = False

        self._native_mod = native if self._use_native else None
        self._kw = self.options._native_kwargs() if self._use_native else {}
        self._backend: Optional[PDFRendererBackend] = None
        if not self._use_native:
            from .backends import create_backend

            self._backend = create_backend(
                self.options.backend,
                custom_ttf_path=self.options.custom_ttf_path,
                strict_commercial_fonts=self.options.strict_commercial_fonts,
                license_policy=self.options.license_policy,
            )
        self._gc_guard = _AdaptiveGCGuard(self.options.gc_threshold_rss_mb)

    @property
    def backend_name(self) -> str:
        if self._use_native:
            return "native"
        assert self._backend is not None
        return self._backend.name

    def _iter_python_pages(self, source: Union[Path, bytes, BinaryIO], fmt: OfficeFormat, hint: Optional[str]):
        from .parsers import iter_office_pages

        assert self._backend is not None
        pages_iter = iter_office_pages(
            source,
            fmt=fmt,
            measure_fn=self._backend.measure_text,
            filename_hint=hint,
        )
        max_p = int(self.options.max_pages)
        if max_p > 0:
            from itertools import islice

            return islice(pages_iter, max_p)
        return pages_iter

    def convert_file(self, input_path: PathLike, output_path: Optional[PathLike] = None) -> ConversionResult:
        t0 = time.perf_counter()
        in_p = Path(input_path)

        if self._use_native:
            assert self._native_mod is not None
            if self.options.is_image:
                base = Path(output_path) if output_path is not None else in_p.with_suffix("")
                if base.suffix.lower() in (".pdf", ".png", ".jpg", ".jpeg"):
                    base = base.with_suffix("")
                fmt, pages, size, paths = self._native_mod.convert_file_to_images(
                    in_p, base, **self.options._image_kwargs()
                )
                paths_t = tuple(str(p) for p in paths)
                return ConversionResult(
                    input_name=in_p.name,
                    output_path=paths_t[0] if paths_t else None,
                    format=fmt,
                    backend_used="native",
                    pages=pages,
                    pdf_size_bytes=size,
                    elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                    worker_rss_mb=self._gc_guard.check(),
                    output_paths=paths_t,
                )
            out_p = Path(output_path) if output_path is not None else in_p.with_suffix(".pdf")
            fmt, pages, size = self._native_mod.convert_file(in_p, out_p, **self._kw)
            return ConversionResult(
                input_name=in_p.name,
                output_path=str(out_p),
                format=fmt,
                backend_used="native",
                pages=pages,
                pdf_size_bytes=size,
                elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                worker_rss_mb=self._gc_guard.check(),
            )

        # Pure-Python v0.2.0 streaming fallback engine
        if not in_p.is_file():
            raise FileNotFoundError(f"Input Office file not found: {in_p}")
        from .parsers import detect_office_format as _py_detect

        assert self._backend is not None
        fmt_py = _py_detect(in_p, filename_hint=in_p.name)
        pages_iter = self._iter_python_pages(in_p, fmt_py, in_p.name)

        if self.options.is_image:
            pdf_buf = BytesIO()
            page_count = self._backend.render_pages(pages_iter, pdf_buf, max_image_px=self.options.max_image_px)
            imgs = _render_pdf_bytes_to_images_python(
                pdf_buf.getvalue(),
                image_format=self.options.output_format,
                dpi=self.options.dpi,
                jpeg_quality=self.options.jpeg_quality,
            )
            base = Path(output_path) if output_path is not None else in_p.with_suffix("")
            if base.suffix.lower() in (".pdf", ".png", ".jpg", ".jpeg"):
                base = base.with_suffix("")
            base.parent.mkdir(parents=True, exist_ok=True)
            ext = self.options.image_extension
            written: list[str] = []
            for idx, img_b in enumerate(imgs, 1):
                dest = base.with_name(f"{base.name}-{idx}{ext}")
                dest.write_bytes(img_b)
                written.append(str(dest))
            paths_t = tuple(written)
            return ConversionResult(
                input_name=in_p.name,
                output_path=paths_t[0] if paths_t else None,
                format=fmt_py,
                backend_used=self._backend.name,
                pages=page_count,
                pdf_size_bytes=sum(len(b) for b in imgs),
                elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                worker_rss_mb=self._gc_guard.check(),
                output_paths=paths_t,
            )

        out_p = Path(output_path) if output_path is not None else in_p.with_suffix(".pdf")
        out_p.parent.mkdir(parents=True, exist_ok=True)
        with open(out_p, "wb") as out_fh:
            page_count = self._backend.render_pages(pages_iter, out_fh, max_image_px=self.options.max_image_px)
        pdf_size = out_p.stat().st_size
        return ConversionResult(
            input_name=in_p.name,
            output_path=str(out_p),
            format=fmt_py,
            backend_used=self._backend.name,
            pages=page_count,
            pdf_size_bytes=pdf_size,
            elapsed_ms=(time.perf_counter() - t0) * 1000.0,
            worker_rss_mb=self._gc_guard.check(),
        )

    def convert_bytes(
        self,
        data: Union[bytes, bytearray, memoryview, BinaryIO],
        filename_hint: Optional[str] = None,
        fmt: Optional[str] = None,
    ) -> ConversionResult:
        t0 = time.perf_counter()

        if self._use_native:
            assert self._native_mod is not None
            raw = _read_all(data)
            hint = filename_hint or (f"memory.{fmt}" if fmt else None)
            if self.options.is_image:
                images, detected, pages = self._native_mod.convert_bytes_to_images(
                    raw, hint, **self.options._image_kwargs()
                )
                return ConversionResult(
                    input_name=filename_hint or f"memory.{detected}",
                    output_path=None,
                    format=detected,
                    backend_used="native",
                    pages=pages,
                    pdf_size_bytes=sum(len(i) for i in images),
                    elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                    worker_rss_mb=self._gc_guard.check(),
                    images=list(images),
                )
            pdf, detected, pages = self._native_mod.convert_bytes(raw, hint, **self._kw)
            return ConversionResult(
                input_name=filename_hint or f"memory.{detected}",
                output_path=None,
                format=detected,
                backend_used="native",
                pages=pages,
                pdf_size_bytes=len(pdf),
                elapsed_ms=(time.perf_counter() - t0) * 1000.0,
                worker_rss_mb=self._gc_guard.check(),
                pdf_bytes=pdf,
            )

        # Pure-Python v0.2.0 streaming fallback engine
        from .parsers import detect_office_format as _py_detect

        assert self._backend is not None
        src_data: Union[bytes, BinaryIO] = bytes(data) if isinstance(data, (bytearray, memoryview)) else data
        resolved_fmt: OfficeFormat = fmt or _py_detect(src_data, filename_hint=filename_hint)  # type: ignore[assignment]
        pages_iter = self._iter_python_pages(src_data, resolved_fmt, filename_hint)
        out_buf = BytesIO()
        page_count = self._backend.render_pages(pages_iter, out_buf, max_image_px=self.options.max_image_px)
        pdf_raw = out_buf.getvalue()
        rss_now = self._gc_guard.check()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0

        if self.options.is_image:
            imgs = _render_pdf_bytes_to_images_python(
                pdf_raw,
                image_format=self.options.output_format,
                dpi=self.options.dpi,
                jpeg_quality=self.options.jpeg_quality,
            )
            return ConversionResult(
                input_name=filename_hint or f"memory.{resolved_fmt}",
                output_path=None,
                format=resolved_fmt,
                backend_used=self._backend.name,
                pages=page_count,
                pdf_size_bytes=sum(len(i) for i in imgs),
                elapsed_ms=elapsed_ms,
                worker_rss_mb=rss_now,
                images=imgs,
            )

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


# Process-worker singleton & Python 3.10 fallback task recycler
_PROC_CONVERTER: Optional[OfficeConverter] = None
_PROC_TASK_COUNT: int = 0


def _ensure_proc_converter(options: ConversionOptions, max_tasks_fallback: int) -> OfficeConverter:
    global _PROC_CONVERTER, _PROC_TASK_COUNT
    _PROC_TASK_COUNT += 1
    if (
        _PROC_CONVERTER is None
        or _PROC_CONVERTER.options != options
        or (not _SUPPORTS_MAX_TASKS_PER_CHILD and max_tasks_fallback > 0 and _PROC_TASK_COUNT > max_tasks_fallback)
    ):
        _PROC_CONVERTER = OfficeConverter(options)
        if not _SUPPORTS_MAX_TASKS_PER_CHILD and _PROC_TASK_COUNT > max_tasks_fallback:
            _PROC_TASK_COUNT = 1
            gc.collect()
    return _PROC_CONVERTER


def _process_worker_convert_file(
    input_path: str,
    output_path: Optional[str],
    options: ConversionOptions,
    max_tasks_fallback: int,
) -> ConversionResult:
    return _ensure_proc_converter(options, max_tasks_fallback).convert_file(input_path, output_path)


def _process_worker_convert_bytes(
    data: bytes,
    filename_hint: Optional[str],
    fmt: Optional[str],
    options: ConversionOptions,
    max_tasks_fallback: int,
) -> ConversionResult:
    return _ensure_proc_converter(options, max_tasks_fallback).convert_bytes(data, filename_hint=filename_hint, fmt=fmt)


class ConverterPool:
    """Bounded batch/server pool supporting `'thread'`, `'process'`, and `'auto'` modes across both engines."""

    def __init__(
        self,
        max_workers: Optional[int] = None,
        mode: PoolMode = "thread",
        max_inflight: Optional[int] = None,
        max_tasks_per_worker: int = 200,
        options: Optional[ConversionOptions] = None,
    ) -> None:
        self._requested_mode: PoolMode = mode
        self._requested_workers = max_workers
        self.max_tasks_per_worker = max_tasks_per_worker
        self.options = options or ConversionOptions()
        self._use_native = _will_use_native(self.options.backend)
        self._explicit_max_inflight = max_inflight

        cpus = max(1, os.cpu_count() or 2)
        self.mode: Literal["thread", "process"] = "thread" if mode == "auto" else mode
        self.max_workers: int = max_workers or (cpus if self._use_native else min(4, cpus))
        self._executor: Optional[Executor] = None
        self._converter: Optional[OfficeConverter] = None
        self._semaphore: Optional[threading.BoundedSemaphore] = None
        self._init_lock = threading.Lock()

        if mode != "auto":
            self._ensure_started(batch_size=None)

    def _ensure_started(self, batch_size: Optional[int]) -> None:
        if self._executor is not None:
            return
        with self._init_lock:
            if self._executor is not None:
                return
            resolved_mode, resolved_workers = resolve_pool_topology(
                self._requested_mode,
                self._requested_workers,
                batch_size=batch_size,
                use_native=self._use_native,
            )
            self.mode = resolved_mode
            self.max_workers = resolved_workers
            if self.options.is_image and self.options.image_threads == 0 and resolved_workers > 1:
                self.options = replace(self.options, image_threads=1)
            inflight_cap = self._explicit_max_inflight or max(2, resolved_workers * 2)
            self._semaphore = threading.BoundedSemaphore(inflight_cap)

            if resolved_mode == "process":
                _ensure_src_on_pythonpath()
                mp_ctx = multiprocessing.get_context("spawn")
                kwargs = {"max_tasks_per_child": self.max_tasks_per_worker} if _SUPPORTS_MAX_TASKS_PER_CHILD else {}
                self._executor = ProcessPoolExecutor(
                    max_workers=resolved_workers,
                    mp_context=mp_ctx,
                    **kwargs,
                )
            else:
                self._converter = OfficeConverter(self.options)
                self._executor = ThreadPoolExecutor(max_workers=resolved_workers, thread_name_prefix="officelite")

    def get_total_rss_mb(self) -> float:
        if self.mode == "process" and isinstance(self._executor, ProcessPoolExecutor):
            procs = getattr(self._executor, "_processes", None) or {}
            return get_process_tree_rss_mb(list(procs.keys()))
        return get_current_rss_mb()

    def submit_file(self, input_path: PathLike, output_path: Optional[PathLike] = None) -> "Future[ConversionResult]":
        self._ensure_started(batch_size=None)
        assert self._executor is not None and self._semaphore is not None

        in_s = str(input_path)
        out_s = str(output_path) if output_path is not None else None

        self._semaphore.acquire()
        try:
            if self.mode == "thread":
                assert self._converter is not None
                fut = self._executor.submit(self._converter.convert_file, in_s, out_s)
            else:
                fut = self._executor.submit(
                    _process_worker_convert_file,
                    in_s,
                    out_s,
                    self.options,
                    self.max_tasks_per_worker,
                )
        except Exception:
            self._semaphore.release()
            raise

        sem = self._semaphore
        fut.add_done_callback(lambda _f: sem.release())
        return fut

    def submit_bytes(
        self,
        data: bytes,
        filename_hint: Optional[str] = None,
        fmt: Optional[str] = None,
    ) -> "Future[ConversionResult]":
        self._ensure_started(batch_size=None)
        assert self._executor is not None and self._semaphore is not None

        self._semaphore.acquire()
        try:
            if self.mode == "thread":
                assert self._converter is not None
                fut = self._executor.submit(self._converter.convert_bytes, data, filename_hint, fmt)
            else:
                fut = self._executor.submit(
                    _process_worker_convert_bytes,
                    data,
                    filename_hint,
                    fmt,
                    self.options,
                    self.max_tasks_per_worker,
                )
        except Exception:
            self._semaphore.release()
            raise

        sem = self._semaphore
        fut.add_done_callback(lambda _f: sem.release())
        return fut

    def convert_batch(
        self,
        jobs: Sequence[Union[PathLike, tuple]],
        return_exceptions: bool = False,
    ) -> list:
        """Convert many files concurrently using an $O(\\text{max\\_inflight})$ sliding window."""
        n_jobs = len(jobs)
        if n_jobs == 0:
            return []
        self._ensure_started(batch_size=n_jobs)
        window = self._explicit_max_inflight or max(2, self.max_workers * 2)

        results: list[object] = [None] * n_jobs
        active: dict[Future[ConversionResult], int] = {}
        next_idx = 0

        try:
            while next_idx < n_jobs or active:
                while next_idx < n_jobs and len(active) < window:
                    item = jobs[next_idx]
                    if isinstance(item, tuple):
                        fut = self.submit_file(item[0], item[1])
                    else:
                        fut = self.submit_file(item, None)
                    active[fut] = next_idx
                    next_idx += 1

                if active:
                    done, _ = wait(active.keys(), return_when=FIRST_COMPLETED)
                    for d_fut in done:
                        slot = active.pop(d_fut)
                        try:
                            results[slot] = d_fut.result()
                        except Exception as exc:  # noqa: BLE001
                            if not return_exceptions:
                                raise
                            results[slot] = exc
        except Exception:
            for pending_f in active:
                pending_f.cancel()
            raise

        return results

    def close(self) -> None:
        if self._executor is not None:
            self._executor.shutdown(wait=True)

    def __enter__(self) -> "ConverterPool":
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()


class AsyncConverterPool:
    """Asyncio front-end for web servers (FastAPI / Starlette / aiohttp) with queue & timeout guards."""

    def __init__(
        self,
        max_workers: Optional[int] = None,
        max_queue_size: int = 32,
        options: Optional[ConversionOptions] = None,
        *,
        mode: Literal["thread", "process"] = "thread",
        queue_timeout_s: float = 30.0,
        conversion_timeout_s: float = 60.0,
    ) -> None:
        self.options = options or ConversionOptions()
        self.mode = mode
        use_native = _will_use_native(self.options.backend)
        cpus = max(1, os.cpu_count() or 2)
        self.max_workers = max(1, max_workers or (cpus if use_native else min(4, cpus)))
        self.queue_timeout_s = queue_timeout_s
        self.conversion_timeout_s = conversion_timeout_s
        self._max_queue_size = max(1, max_queue_size)
        self._sem: Optional[asyncio.Semaphore] = None

        if mode == "process":
            self._converter = None
            _ensure_src_on_pythonpath()
            mp_ctx = multiprocessing.get_context("spawn")
            kwargs = {"max_tasks_per_child": 200} if _SUPPORTS_MAX_TASKS_PER_CHILD else {}
            self._executor: Executor = ProcessPoolExecutor(
                max_workers=self.max_workers,
                mp_context=mp_ctx,
                **kwargs,
            )
        else:
            self._converter = OfficeConverter(self.options)
            self._executor = ThreadPoolExecutor(max_workers=self.max_workers, thread_name_prefix="officelite-async")

    def _semaphore(self) -> asyncio.Semaphore:
        if self._sem is None:
            self._sem = asyncio.Semaphore(self._max_queue_size)
        return self._sem

    async def _run_guarded(self, fn, *args) -> ConversionResult:
        sem = self._semaphore()
        try:
            await asyncio.wait_for(sem.acquire(), timeout=self.queue_timeout_s)
        except asyncio.TimeoutError as exc:
            raise QueueFullError("Server conversion queue is saturated; retry shortly.") from exc

        try:
            loop = asyncio.get_running_loop()
            fut = loop.run_in_executor(self._executor, fn, *args)
            try:
                return await asyncio.wait_for(fut, timeout=self.conversion_timeout_s)
            except asyncio.TimeoutError as exc:
                raise ConversionTimeoutError(
                    f"Document conversion exceeded {self.conversion_timeout_s:.1f}s timeout."
                ) from exc
        finally:
            sem.release()

    async def convert_bytes(
        self,
        data: bytes,
        filename_hint: Optional[str] = None,
        fmt: Optional[str] = None,
    ) -> ConversionResult:
        if self.mode == "process":
            return await self._run_guarded(
                _process_worker_convert_bytes,
                data,
                filename_hint,
                fmt,
                self.options,
                200,
            )
        assert self._converter is not None
        return await self._run_guarded(self._converter.convert_bytes, data, filename_hint, fmt)

    async def convert_file(self, input_path: PathLike, output_path: Optional[PathLike] = None) -> ConversionResult:
        if self.mode == "process":
            return await self._run_guarded(
                _process_worker_convert_file,
                str(input_path),
                str(output_path) if output_path is not None else None,
                self.options,
                200,
            )
        assert self._converter is not None
        return await self._run_guarded(self._converter.convert_file, input_path, output_path)

    async def convert_many(self, paths: Sequence[PathLike], output_dir: Optional[PathLike] = None) -> list:
        from collections import Counter

        out_root = Path(output_dir) if output_dir else None
        in_paths = [Path(p) for p in paths]
        stem_counts = Counter(p.stem for p in in_paths)
        tasks = []
        for in_p in in_paths:
            collides = stem_counts[in_p.stem] > 1
            name = f"{in_p.stem}_{in_p.suffix.lstrip('.').lower()}.pdf" if collides else f"{in_p.stem}.pdf"
            out_p = (out_root / name) if out_root else (in_p.with_name(name) if collides else None)
            tasks.append(self.convert_file(in_p, out_p))
        return list(await asyncio.gather(*tasks))

    def shutdown(self) -> None:
        self._executor.shutdown(wait=True)


__all__ = [
    "AsyncConverterPool",
    "BackendChoice",
    "ConversionError",
    "ConversionOptions",
    "ConversionResult",
    "ConversionTimeoutError",
    "ConverterPool",
    "LicensePolicy",
    "OfficeConverter",
    "OfficeFormat",
    "OfficeSecurityError",
    "PoolMode",
    "QueueFullError",
    "SecurityLimits",
    "UnsupportedOfficeFormatError",
    "detect_office_format",
    "get_current_rss_mb",
    "get_process_tree_rss_mb",
    "has_native_engine",
    "resolve_pool_topology",
    "sanitize_pdf_content_disposition",
    "validate_ooxml_archive",
]
