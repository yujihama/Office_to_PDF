"""CLI entrypoint: `officelite-pdf`."""

from __future__ import annotations

import argparse
from collections import Counter
import json
from pathlib import Path
import sys
import time

from .pool import ConversionOptions, ConverterPool, get_current_rss_mb

SUPPORTED_EXTS = {".docx", ".docm", ".dotx", ".xlsx", ".xlsm", ".xltx", ".pptx", ".pptm", ".potx"}


def _collect_jobs(inputs: list[str], output: str | None) -> list[tuple[Path, Path | None]]:
    paths = [Path(p) for p in inputs]
    if len(paths) == 1 and paths[0].is_file():
        out_p: Path | None = None
        if output:
            cand = Path(output)
            out_p = (cand / f"{paths[0].stem}.pdf") if (cand.exists() and cand.is_dir()) else cand
        return [(paths[0], out_p)]

    out_dir = Path(output) if output else None
    if out_dir:
        out_dir.mkdir(parents=True, exist_ok=True)

    discovered: list[tuple[Path, Path]] = []
    for p in paths:
        if p.is_dir():
            for child in sorted(p.rglob("*")):
                if child.is_file() and child.suffix.lower() in SUPPORTED_EXTS and not child.name.startswith("~$"):
                    rel = child.relative_to(p)
                    dest = (out_dir / rel.with_suffix(".pdf")) if out_dir else child.with_suffix(".pdf")
                    discovered.append((child, dest))
        elif p.is_file() and p.suffix.lower() in SUPPORTED_EXTS:
            dest = (out_dir / f"{p.stem}.pdf") if out_dir else p.with_suffix(".pdf")
            discovered.append((p, dest))

    # Disambiguate colliding output paths (e.g. `report.docx` + `report.xlsx` -> `report_docx.pdf`, `report_xlsx.pdf`)
    dest_counts = Counter(dest for _, dest in discovered)
    jobs: list[tuple[Path, Path | None]] = []
    for src, dest in discovered:
        if dest_counts[dest] > 1:
            ext_tag = src.suffix.lstrip(".").lower()
            dest = dest.with_name(f"{src.stem}_{ext_tag}.pdf")
        dest.parent.mkdir(parents=True, exist_ok=True)
        jobs.append((src, dest))
    return jobs


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="officelite-pdf",
        description="Lightweight, low-memory concurrent Office (.docx/.xlsx/.pptx) to PDF converter.",
    )
    parser.add_argument("inputs", nargs="+", help="Input Office file(s) or directory.")
    parser.add_argument("-o", "--output", help="Output PDF path (single input) or output directory (batch).")
    parser.add_argument("-w", "--workers", type=int, default=4, help="Concurrent worker count (default: 4).")
    parser.add_argument(
        "--mode",
        choices=["thread", "process"],
        default="thread",
        help="Concurrency mode: 'thread' (lowest shared RAM) or 'process' (isolated workers).",
    )
    parser.add_argument(
        "--backend",
        choices=["auto", "cairo", "reportlab"],
        default="auto",
        help="PDF rendering backend (default: auto).",
    )
    parser.add_argument("--max-image-px", type=int, default=1600, help="Downsample embedded images larger than N px.")
    parser.add_argument("--json", action="store_true", help="Print conversion telemetry as JSON.")

    args = parser.parse_args(argv)
    jobs = _collect_jobs(args.inputs, args.output)
    if not jobs:
        print("Error: No supported Office files (.docx, .xlsx, .pptx) found.", file=sys.stderr)
        return 1

    t0 = time.perf_counter()
    opts = ConversionOptions(backend=args.backend, max_image_px=args.max_image_px)
    with ConverterPool(max_workers=args.workers, mode=args.mode, options=opts) as pool:
        results = pool.convert_batch(jobs)
    wall_ms = (time.perf_counter() - t0) * 1000.0
    peak_rss = max((r.worker_rss_mb for r in results), default=get_current_rss_mb())

    if args.json:
        payload = {
            "files_converted": len(results),
            "wall_time_ms": round(wall_ms, 2),
            "peak_rss_mb": round(peak_rss, 2),
            "results": [
                {
                    "input": r.input_name,
                    "output": r.output_path,
                    "format": r.format,
                    "backend": r.backend_used,
                    "pages": r.pages,
                    "pdf_size_bytes": r.pdf_size_bytes,
                    "elapsed_ms": round(r.elapsed_ms, 2),
                }
                for r in results
            ],
        }
        print(json.dumps(payload, ensure_ascii=False, indent=2))
    else:
        for r in results:
            print(
                f"[OK] {r.input_name} -> {r.output_path} "
                f"({r.pages}p, {r.pdf_size_bytes / 1024:.1f} KiB, {r.elapsed_ms:.1f} ms, backend={r.backend_used})"
            )
        print(
            f"Summary: {len(results)} file(s) in {wall_ms:.1f} ms | Peak RSS: {peak_rss:.1f} MiB"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
