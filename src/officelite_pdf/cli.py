"""`officelite-pdf` command installed with the Python package.

Supports both the Rust native engine (`--backend auto|native`) and the Pure-Python streaming
fallback engine (`--backend python|reportlab|cairo`), plus commercial font/license governance.
"""

from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import sys
import time

from . import __version__
from .pool import ConversionOptions, ConverterPool, get_current_rss_mb

SUPPORTED_EXTS = {
    ".docx",
    ".docm",
    ".dotx",
    ".dotm",
    ".xlsx",
    ".xlsm",
    ".xltx",
    ".xltm",
    ".pptx",
    ".pptm",
    ".potx",
    ".potm",
    ".ppsx",
    ".ppsm",
}


def _collect_jobs(inputs: list, output: str | None) -> list:
    paths = [Path(p) for p in inputs]
    if len(paths) == 1 and paths[0].is_file():
        out_p = None
        if output:
            cand = Path(output)
            out_p = (cand / f"{paths[0].stem}.pdf") if cand.is_dir() else cand
        return [(paths[0], out_p or paths[0].with_suffix(".pdf"))]

    out_dir = Path(output) if output else None
    discovered = []
    for p in paths:
        if p.is_dir():
            for child in sorted(p.rglob("*")):
                if child.is_file() and child.suffix.lower() in SUPPORTED_EXTS and not child.name.startswith("~$"):
                    rel = child.relative_to(p)
                    discovered.append(
                        (child, (out_dir / rel.with_suffix(".pdf")) if out_dir else child.with_suffix(".pdf"))
                    )
        elif p.is_file():
            discovered.append((p, (out_dir / f"{p.stem}.pdf") if out_dir else p.with_suffix(".pdf")))

    counts = Counter(dest for _, dest in discovered)
    jobs = []
    for src, dest in discovered:
        if counts[dest] > 1:
            dest = dest.with_name(f"{src.stem}_{src.suffix.lstrip('.').lower()}.pdf")
        jobs.append((src, dest))
    return jobs


def _options(args) -> ConversionOptions:
    return ConversionOptions(
        backend=args.backend,
        compress_level=args.compress,
        sheet_gridlines=None if args.gridlines is None else args.gridlines == "on",
        sheet_fit_width=args.fit_width,
        sheet_layout=args.sheet_layout,
        sheet_min_font=args.min_font,
        sheet_options=list(args.sheet),
        max_pages=args.max_pages,
        font_dirs=tuple(args.font_dir),
        language=args.lang,
        output_format=args.format,
        dpi=args.dpi,
        jpeg_quality=args.quality,
        max_image_px=args.max_image_px,
        strict_commercial_fonts=args.strict_commercial_fonts,
        license_policy=args.license_policy,
    )


def main(argv: list | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="officelite-pdf",
        description="Fast Office (.docx/.xlsx/.pptx) to PDF & image converter (Rust native + Pure-Python fallback).",
    )
    parser.add_argument("inputs", nargs="+", help="Office file(s) and/or directories (searched recursively).")
    parser.add_argument("-o", "--output", help="Output PDF (single input) or output directory (several inputs).")
    parser.add_argument("-w", "--workers", type=int, default=None, help="Files converted in parallel (default: auto).")
    parser.add_argument(
        "--mode",
        choices=["auto", "thread", "process"],
        default="auto",
        help="auto (default: thread for native Rust, adaptive for Python), thread, or process.",
    )
    parser.add_argument(
        "-b",
        "--backend",
        choices=["auto", "native", "python", "reportlab", "cairo"],
        default="auto",
        help="Engine selection: auto (native Rust if compiled, else Python fallback), native, python, reportlab, or cairo.",
    )
    parser.add_argument("--compress", type=int, default=3, help="PDF compression level 0-9 (default 3).")
    parser.add_argument("--gridlines", choices=["on", "off"], default=None, help="Force spreadsheet gridlines on/off.")
    parser.add_argument("--fit-width", action="store_true", help="Shrink wide spreadsheets to one page width.")
    parser.add_argument(
        "--sheet-layout",
        default="print",
        choices=["print", "auto", "one-page", "content", "rows", "columns", "flow"],
        help="Spreadsheet page layout: print (default), auto, one-page, content, rows, columns, or flow.",
    )
    parser.add_argument(
        "--sheet",
        action="append",
        default=[],
        metavar="RULE",
        help='Settings for one sheet (repeatable), e.g. "List:layout=rows,repeat-rows=1:2", "#3:layout=flow", "Memo:skip".',
    )
    parser.add_argument("--min-font", type=float, default=7.0, help="auto layout: smallest typical text size in points (default 7).")
    parser.add_argument("--max-pages", type=int, default=0, help="Stop after N pages per document.")
    parser.add_argument("--font-dir", action="append", default=[], help="Additional font directory or TTF/TTC path (repeatable).")
    parser.add_argument(
        "-f",
        "--format",
        default="pdf",
        choices=["pdf", "png", "jpeg", "jpg"],
        help="Output format; images are written one per page as <name>-1.png, ...",
    )
    parser.add_argument("--dpi", type=float, default=150.0, help="Image resolution (default 150).")
    parser.add_argument("--quality", type=int, default=90, help="JPEG quality 1-100 (default 90).")
    parser.add_argument("--lang", default=None, help="Glyph style for CJK characters: ja, zh-CN, zh-TW, ko (default: detect).")
    parser.add_argument("--max-image-px", type=int, default=1600, help="Max image dimension in px for Python fallback backends.")
    parser.add_argument(
        "--strict-commercial-fonts",
        action="store_true",
        help="Reject Preview & Print (0x0004) and OS-bundled proprietary fonts during conversion.",
    )
    parser.add_argument(
        "--license-policy",
        choices=["allow_mpl_lgpl", "permissive_only"],
        default="allow_mpl_lgpl",
        help="Runtime dependency license guard (permissive_only disables MPL/LGPL cairo backend).",
    )
    parser.add_argument("--json", action="store_true", help="Print results as JSON.")
    parser.add_argument("-q", "--quiet", action="store_true", help="Only print errors.")
    parser.add_argument("-V", "--version", action="version", version=f"officelite-pdf {__version__}")

    args = parser.parse_args(argv)
    jobs = _collect_jobs(args.inputs, args.output)
    if not jobs:
        print("error: no .docx / .xlsx / .pptx files found", file=sys.stderr)
        return 1

    try:
        opts = _options(args)
    except (ValueError, PermissionError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2

    workers = max(1, min(args.workers or (os.cpu_count() or 1), len(jobs)))
    t0 = time.perf_counter()
    with ConverterPool(max_workers=workers, mode=args.mode, options=opts) as pool:
        results = pool.convert_batch(jobs, return_exceptions=True)
        peak_rss = pool.get_total_rss_mb()
    wall_ms = (time.perf_counter() - t0) * 1000.0
    failed = sum(1 for r in results if isinstance(r, Exception))

    if args.json:
        items = []
        for (src, dest), r in zip(jobs, results):
            if isinstance(r, Exception):
                items.append({"input": str(src), "output": str(dest), "ok": False, "error": str(r)})
            else:
                items.append(
                    {
                        "input": str(src),
                        "output": r.output_path,
                        "ok": True,
                        "format": r.format,
                        "backend": r.backend_used,
                        "pages": r.pages,
                        "pdf_size_bytes": r.pdf_size_bytes,
                        "files": list(r.output_paths) or [r.output_path],
                        "elapsed_ms": round(r.elapsed_ms, 2),
                    }
                )
        payload = {
            "files": len(jobs),
            "files_converted": len(jobs) - failed,
            "failed": failed,
            "workers": workers,
            "wall_time_ms": round(wall_ms, 2),
            "peak_rss_mb": round(max(peak_rss, get_current_rss_mb()), 2),
            "results": items,
        }
        print(json.dumps(payload, ensure_ascii=False, indent=2))
    else:
        for (src, dest), r in zip(jobs, results):
            if isinstance(r, Exception):
                print(f"[FAIL] {src}: {r}", file=sys.stderr)
            elif not args.quiet:
                print(
                    f"[OK] {src} -> {r.output_path} [{r.backend_used}] "
                    f"({r.pages} p, {r.pdf_size_bytes / 1024:.1f} KiB, {r.elapsed_ms:.1f} ms)"
                )
        if not args.quiet and len(jobs) > 1:
            print(f"{len(jobs)} file(s), {failed} failed, {wall_ms:.1f} ms total, {workers} worker(s)")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
