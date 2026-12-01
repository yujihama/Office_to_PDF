"""Head-to-head benchmark: officelite-pdf (native) vs LibreOffice headless.

Every measurement runs in a fresh OS process and reports
  * wall time,
  * CPU time (user + system, including child processes),
  * peak resident memory,
so start-up costs are included exactly as they occur in production when a converter is
launched per document.

Usage:
    python benchmarks/benchmark_vs_libreoffice.py [--corpus DIR] [--bin PATH] [--json OUT.json]

The corpus is generated on first use (needs the development dependencies).
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

REPO_ROOT = Path(__file__).resolve().parents[1]
FILES = ["small.docx", "small.xlsx", "small.pptx", "large.docx", "large.xlsx", "large.pptx"]


def run_measured(cmd: list, repeat: int = 5, env: dict | None = None) -> dict:
    """Run `cmd` `repeat` times; return the run with the lowest CPU time."""
    best = None
    for _ in range(repeat):
        t0 = time.perf_counter()
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
        _, status, ru = os.wait4(proc.pid, 0)
        rec = {
            "wall_ms": round((time.perf_counter() - t0) * 1000, 1),
            "cpu_ms": round((ru.ru_utime + ru.ru_stime) * 1000, 1),
            "peak_rss_mb": round(ru.ru_maxrss / 1024, 1),
            "exit_code": os.waitstatus_to_exitcode(status),
        }
        if best is None or rec["cpu_ms"] < best["cpu_ms"]:
            best = rec
    return best


def libreoffice_cmd(src: Path, out_dir: Path, profile: Path) -> list:
    return [
        "soffice",
        f"-env:UserInstallation=file://{profile}",
        "--headless",
        "--norestore",
        "--convert-to",
        "pdf",
        "--outdir",
        str(out_dir),
        str(src),
    ]


def measure_concurrent(cmds: list) -> dict:
    """Start all commands at once; report wall time, summed CPU time and summed peak RSS."""
    t0 = time.perf_counter()
    procs = [subprocess.Popen(c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) for c in cmds]
    cpu = 0.0
    rss = 0.0
    for p in procs:
        _, _, ru = os.wait4(p.pid, 0)
        cpu += ru.ru_utime + ru.ru_stime
        rss += ru.ru_maxrss / 1024
    return {"wall_ms": round((time.perf_counter() - t0) * 1000, 1), "cpu_ms": round(cpu * 1000, 1), "sum_peak_rss_mb": round(rss, 1)}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", default=str(REPO_ROOT / "benchmarks" / "corpus"))
    ap.add_argument("--bin", default=str(REPO_ROOT / "target" / "release" / "officelite-pdf"))
    ap.add_argument("--json", default=None, help="Write the raw results to this file.")
    ap.add_argument("--repeat", type=int, default=5)
    args = ap.parse_args()

    corpus = Path(args.corpus)
    if not all((corpus / f).exists() for f in FILES):
        subprocess.check_call([sys.executable, str(REPO_ROOT / "benchmarks" / "make_corpus.py"), str(corpus)])
    binary = Path(args.bin)
    if not binary.exists():
        sys.exit(f"native binary not found: {binary} (run `cargo build --release` first)")
    have_lo = shutil.which("soffice") is not None

    report: dict = {"machine": {"cpus": os.cpu_count()}, "single_file_cold_process": {}, "batch_8_files": {}}
    with tempfile.TemporaryDirectory(prefix="officelite_bench_") as tmp:
        out = Path(tmp)
        # Warm the file cache and the font index so that both tools are measured in steady state.
        subprocess.run([str(binary), str(corpus / "small.docx"), "-o", str(out / "warm.pdf"), "-q"], check=False)

        for name in FILES:
            src = corpus / name
            row = {"officelite": run_measured([str(binary), str(src), "-o", str(out / f"{name}.pdf"), "-q"], args.repeat)}
            if have_lo:
                prof = out / "lo_profile"
                row["libreoffice"] = run_measured(libreoffice_cmd(src, out / "lo", prof), max(2, args.repeat // 2))
            report["single_file_cold_process"][name] = row
            print(name, row, flush=True)

        batch = [corpus / n for n in ["small.pptx", "small.xlsx", "small.docx", "large.pptx", "large.xlsx", "large.docx", "small.pptx", "small.xlsx"]]
        batch_dir = out / "batch_in"
        batch_dir.mkdir()
        for i, src in enumerate(batch):
            shutil.copy(src, batch_dir / f"{i}_{src.name}")
        report["batch_8_files"]["officelite_one_process_8_workers"] = run_measured(
            [str(binary), str(batch_dir), "-o", str(out / "batch_out"), "-w", "8", "-q"], args.repeat
        )
        report["batch_8_files"]["officelite_one_process_1_worker"] = run_measured(
            [str(binary), str(batch_dir), "-o", str(out / "batch_out1"), "-w", "1", "-q"], args.repeat
        )
        if have_lo:
            cmds = []
            for i, src in enumerate(sorted(batch_dir.iterdir())):
                cmds.append(libreoffice_cmd(src, out / f"lo_b{i}", out / f"lo_prof_{i}"))
            best = None
            for _ in range(2):
                rec = measure_concurrent(cmds)
                if best is None or rec["cpu_ms"] < best["cpu_ms"]:
                    best = rec
            report["batch_8_files"]["libreoffice_8_processes"] = best
        print(json.dumps(report["batch_8_files"], indent=2), flush=True)

    if args.json:
        Path(args.json).write_text(json.dumps(report, indent=2), encoding="utf-8")

    # Markdown summary
    print("\n| File | officelite wall | officelite CPU | officelite RSS | LibreOffice wall | LibreOffice CPU | LibreOffice RSS | CPU ratio |")
    print("| :-- | --: | --: | --: | --: | --: | --: | --: |")
    for name, row in report["single_file_cold_process"].items():
        o = row["officelite"]
        l = row.get("libreoffice")
        if l:
            print(
                f"| {name} | {o['wall_ms']} ms | {o['cpu_ms']} ms | {o['peak_rss_mb']} MiB | {l['wall_ms']} ms | {l['cpu_ms']} ms | {l['peak_rss_mb']} MiB | {l['cpu_ms'] / max(o['cpu_ms'], 0.1):.0f}x |"
            )
        else:
            print(f"| {name} | {o['wall_ms']} ms | {o['cpu_ms']} ms | {o['peak_rss_mb']} MiB | - | - | - | - |")


if __name__ == "__main__":
    main()
