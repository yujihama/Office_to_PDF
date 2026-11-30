"""Reproducible Head-to-Head Benchmark: LibreOffice (`--headless`) vs `officelite-pdf`.

Runs each engine in a fresh OS process so VmRSS measurements have zero cross-backend
library contamination.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time

REPO_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT / "src"))
sys.path.insert(0, str(REPO_ROOT))

from tests.test_officelite import build_sample_docx, build_sample_pptx, build_sample_xlsx


def _sum_process_tree_rss_mb(pids: set[int]) -> float:
    total_kb = 0
    expanded = set(pids)
    try:
        for entry in os.scandir("/proc"):
            if not entry.name.isdigit():
                continue
            pid = int(entry.name)
            try:
                with open(f"/proc/{pid}/status", "r", encoding="utf-8") as fh:
                    ppid = 0
                    vm_rss = 0
                    for line in fh:
                        if line.startswith("PPid:"):
                            ppid = int(line.split()[1])
                        elif line.startswith("VmRSS:"):
                            vm_rss = int(line.split()[1])
                    if pid in expanded or ppid in expanded:
                        expanded.add(pid)
                        total_kb += vm_rss
            except Exception:
                continue
    except Exception:
        pass
    return total_kb / 1024.0


def _measure_officelite_in_fresh_process(backend: str, root: Path) -> dict:
    code = f"""
import json, time
from pathlib import Path
from officelite_pdf import OfficeConverter, ConverterPool, ConversionOptions

root = Path({str(root)!r})
docx_p, xlsx_p, pptx_p = root / "report.docx", root / "budget.xlsx", root / "briefing.pptx"
conv = OfficeConverter(ConversionOptions(backend={backend!r}))
conv.convert_file(docx_p, root / "warm.pdf")

single = {{}}
for fmt_name, src in (("docx", docx_p), ("xlsx", xlsx_p), ("pptx", pptx_p)):
    res = conv.convert_file(src, root / f"single_{{fmt_name}}.pdf")
    single[fmt_name] = {{"elapsed_ms": round(res.elapsed_ms, 2), "rss_mb": round(res.worker_rss_mb, 2), "pages": res.pages}}

batch_srcs = [pptx_p, xlsx_p, docx_p, pptx_p, xlsx_p, docx_p, pptx_p, xlsx_p]
jobs = [(s, root / f"b_{backend}_{{i}}.pdf") for i, s in enumerate(batch_srcs)]
t0 = time.perf_counter()
with ConverterPool(max_workers=8, mode="thread", options=ConversionOptions(backend={backend!r})) as pool:
    res_list = pool.convert_batch(jobs)
wall_ms = (time.perf_counter() - t0) * 1000.0
peak_rss = max(r.worker_rss_mb for r in res_list)
print(json.dumps({{
    "single": single,
    "concurrent_8": {{
        "wall_time_ms": round(wall_ms, 2),
        "throughput_files_per_sec": round(len(batch_srcs) / (wall_ms / 1000.0), 2),
        "peak_total_rss_mb": round(peak_rss, 2),
    }}
}}))
"""
    env = {**os.environ, "PYTHONPATH": f"{REPO_ROOT / 'src'}:{REPO_ROOT}"}
    out = subprocess.check_output([sys.executable, "-c", code], env=env).decode("utf-8")
    return json.loads(out.strip().splitlines()[-1])


def run_libreoffice_single(input_path: Path, out_dir: Path) -> tuple[float, float]:
    with tempfile.TemporaryDirectory(prefix="lo_prof_") as prof_dir:
        env = {**os.environ, "HOME": "/tmp", "TMPDIR": "/tmp"}
        cmd = [
            "libreoffice",
            f"-env:UserInstallation=file://{prof_dir}",
            "--headless", "--nologo", "--nodefault", "--nofirststartwizard", "--norestore",
            "--convert-to", "pdf", "--outdir", str(out_dir), str(input_path),
        ]
        t0 = time.perf_counter()
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
        peak_rss = 0.0
        while proc.poll() is None:
            peak_rss = max(peak_rss, _sum_process_tree_rss_mb({proc.pid}))
            time.sleep(0.015)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return elapsed_ms, peak_rss


def run_libreoffice_concurrent_8(inputs: list[Path], out_dir: Path) -> tuple[float, float]:
    active_pids: set[int] = set()
    lock = threading.Lock()
    stop_flag = False
    peak_total_rss = 0.0

    def sampler() -> None:
        nonlocal peak_total_rss
        while not stop_flag:
            with lock:
                snap = set(active_pids)
            if snap:
                peak_total_rss = max(peak_total_rss, _sum_process_tree_rss_mb(snap))
            time.sleep(0.02)

    mon = threading.Thread(target=sampler, daemon=True)
    mon.start()

    def _worker(idx: int, src: Path) -> None:
        sub_out = out_dir / f"lo_batch_{idx}"
        sub_out.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=f"lo_p{idx}_") as prof_dir:
            env = {**os.environ, "HOME": "/tmp", "TMPDIR": "/tmp"}
            cmd = [
                "libreoffice",
                f"-env:UserInstallation=file://{prof_dir}",
                "--headless", "--nologo", "--nodefault", "--nofirststartwizard", "--norestore",
                "--convert-to", "pdf", "--outdir", str(sub_out), str(src),
            ]
            p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
            with lock:
                active_pids.add(p.pid)
            try:
                p.wait(timeout=45)
            finally:
                with lock:
                    active_pids.discard(p.pid)

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=len(inputs)) as ex:
        futs = [ex.submit(_worker, i, p) for i, p in enumerate(inputs)]
        for f in futs:
            f.result()
    wall_ms = (time.perf_counter() - t0) * 1000.0
    stop_flag = True
    mon.join(timeout=1.0)
    return wall_ms, peak_total_rss


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="officelite_bench_") as tmp:
        root = Path(tmp)
        docx_p, xlsx_p, pptx_p = root / "report.docx", root / "budget.xlsx", root / "briefing.pptx"
        build_sample_docx(docx_p)
        build_sample_xlsx(xlsx_p)
        build_sample_pptx(pptx_p)

        cairo_res = _measure_officelite_in_fresh_process("cairo", root)
        rl_res = _measure_officelite_in_fresh_process("reportlab", root)

        report: dict = {
            "single_file": {
                "officelite_cairo": cairo_res["single"],
                "officelite_reportlab": rl_res["single"],
            },
            "concurrent_8_files": {
                "officelite_cairo_8threads": cairo_res["concurrent_8"],
                "officelite_reportlab_8threads": rl_res["concurrent_8"],
            },
        }

        if shutil.which("libreoffice"):
            lo_single = {}
            lo_out = root / "lo_single"
            lo_out.mkdir()
            for fmt_name, src in (("docx", docx_p), ("xlsx", xlsx_p), ("pptx", pptx_p)):
                ms, rss = run_libreoffice_single(src, lo_out)
                lo_single[fmt_name] = {"elapsed_ms": round(ms, 2), "rss_mb": round(rss, 2)}
            report["single_file"]["libreoffice_headless"] = lo_single

            batch_srcs = [pptx_p, xlsx_p, docx_p, pptx_p, xlsx_p, docx_p, pptx_p, xlsx_p]
            lo_wall, lo_peak = run_libreoffice_concurrent_8(batch_srcs, root / "lo_batch")
            report["concurrent_8_files"]["libreoffice_8procs"] = {
                "wall_time_ms": round(lo_wall, 2),
                "throughput_files_per_sec": round(len(batch_srcs) / (lo_wall / 1000.0), 2),
                "peak_total_rss_mb": round(lo_peak, 2),
            }

        print(json.dumps(report, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
