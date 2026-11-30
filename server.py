"""Standalone Test Application Server (`server.py`) for `officelite-pdf`.

Serves both an interactive browser Web UI (`GET /`) and live REST API endpoints:
- `GET  /health`           : Process RSS memory & available backends
- `POST /api/convert`      : Upload `.docx` / `.xlsx` / `.pptx` -> receive converted PDF + telemetry headers
- `POST /api/batch-test`   : Run an in-process N-worker concurrent conversion test on real sample files

Usage:
    python3 server.py --host 0.0.0.0 --port 8080
"""

from __future__ import annotations

import argparse
from pathlib import Path
import sys
import tempfile
import time

REPO_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(REPO_DIR / "src"))
sys.path.insert(0, str(REPO_DIR))

from fastapi import FastAPI, File, HTTPException, Query, UploadFile
from fastapi.responses import HTMLResponse, Response
import uvicorn

from officelite_pdf import (
    AsyncConverterPool,
    ConversionOptions,
    ConverterPool,
    UnsupportedOfficeFormatError,
    get_current_rss_mb,
)
from tests.test_officelite import build_sample_docx, build_sample_pptx, build_sample_xlsx

app = FastAPI(title="OfficeLite-PDF Test Application", version="0.1.0")
POOL = AsyncConverterPool(max_workers=6, max_queue_size=32)

LOCAL_UI_HTML = """<!DOCTYPE html>
<html lang="ja">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>OfficeLite-PDF ローカル検証サーバー</title>
  <script src="https://cdn.tailwindcss.com"></script>
</head>
<body class="bg-slate-50 text-slate-900 min-h-screen p-6">
  <div class="max-w-5xl mx-auto space-y-6">
    <div class="bg-slate-900 text-white rounded-2xl p-6 flex flex-wrap items-center justify-between gap-4">
      <div>
        <h1 class="text-xl font-bold">OfficeLite-PDF ローカル変換テストサーバー</h1>
        <p class="text-xs text-slate-300 mt-1">Python インプロセス変換エンジン直結 (.docx / .xlsx / .pptx → PDF)</p>
      </div>
      <div id="health-pill" class="text-xs bg-slate-800 px-3.5 py-2 rounded-xl border border-slate-700">RSS計測中...</div>
    </div>

    <div class="grid grid-cols-1 md:grid-cols-2 gap-6">
      <div class="bg-white rounded-2xl border border-slate-200 p-5 shadow-sm space-y-4">
        <h2 class="text-sm font-bold">ファイルをアップロードしてPDF変換</h2>
        <input id="upload-file" type="file" accept=".docx,.xlsx,.pptx" class="block w-full text-xs text-slate-600 file:mr-3 file:py-2 file:px-4 file:rounded-lg file:border-0 file:bg-blue-50 file:text-blue-700 file:font-semibold" />
        <div class="flex items-center gap-3">
          <select id="backend-sel" class="rounded-lg border border-slate-300 px-3 py-2 text-xs font-medium">
            <option value="auto">backend: auto</option>
            <option value="reportlab">backend: reportlab (MIT/BSD・超省メモリ)</option>
            <option value="cairo">backend: cairo (CJKフォント埋込)</option>
          </select>
          <button id="convert-btn" class="px-4 py-2 rounded-lg bg-blue-600 hover:bg-blue-700 text-white text-xs font-semibold">PDFへ変換</button>
        </div>
        <div id="result-meta" class="text-xs text-slate-600 bg-slate-50 rounded-lg p-3 hidden"></div>
      </div>

      <div class="bg-white rounded-2xl border border-slate-200 p-5 shadow-sm space-y-4">
        <h2 class="text-sm font-bold">8ファイル同時並行ストレステスト実行</h2>
        <p class="text-xs text-slate-600">サーバー上でサンプル DOCX / XLSX / PPTX 計8件を同時変換し、実測時間とピークRSSを計測します。</p>
        <div class="flex items-center gap-3">
          <select id="bench-backend" class="rounded-lg border border-slate-300 px-3 py-2 text-xs font-medium">
            <option value="reportlab">reportlab (8スレッド)</option>
            <option value="cairo">cairo (8スレッド)</option>
          </select>
          <button id="bench-btn" class="px-4 py-2 rounded-lg bg-emerald-600 hover:bg-emerald-700 text-white text-xs font-semibold">並行テスト実行</button>
        </div>
        <pre id="bench-out" class="text-xs bg-slate-900 text-slate-100 rounded-lg p-3 overflow-x-auto min-h-[76px]">待機中...</pre>
      </div>
    </div>

    <div id="pdf-frame-wrap" class="hidden bg-white rounded-2xl border border-slate-200 p-4 shadow-sm">
      <h3 class="text-sm font-bold mb-2">生成PDFプレビュー</h3>
      <iframe id="pdf-iframe" class="w-full h-[600px] rounded border border-slate-200"></iframe>
    </div>
  </div>

  <script>
    async function refreshHealth() {
      const r = await fetch('/health');
      const d = await r.json();
      document.getElementById('health-pill').textContent = 'Server Status: OK | Process RSS: ' + d.rss_mb + ' MiB';
    }
    document.getElementById('convert-btn').addEventListener('click', async () => {
      const f = document.getElementById('upload-file').files[0];
      if (!f) return;
      const backend = document.getElementById('backend-sel').value;
      const fd = new FormData();
      fd.append('file', f);
      const res = await fetch('/api/convert?backend=' + encodeURIComponent(backend), { method: 'POST', body: fd });
      if (!res.ok) {
        document.getElementById('result-meta').textContent = '変換エラー: ' + (await res.text());
        document.getElementById('result-meta').classList.remove('hidden');
        return;
      }
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const meta = document.getElementById('result-meta');
      meta.textContent = `完了: ${res.headers.get('X-OfficeLite-Pages')}ページ | 所要時間: ${res.headers.get('X-OfficeLite-Elapsed-Ms')} ms | ワーカーRSS: ${res.headers.get('X-OfficeLite-Worker-RSS-MB')} MiB | Backend: ${res.headers.get('X-OfficeLite-Backend')}`;
      meta.classList.remove('hidden');
      document.getElementById('pdf-iframe').src = url;
      document.getElementById('pdf-frame-wrap').classList.remove('hidden');
      refreshHealth();
    });
    document.getElementById('bench-btn').addEventListener('click', async () => {
      const backend = document.getElementById('bench-backend').value;
      document.getElementById('bench-out').textContent = '実行中...';
      const r = await fetch('/api/batch-test?backend=' + encodeURIComponent(backend) + '&workers=8', { method: 'POST' });
      document.getElementById('bench-out').textContent = JSON.stringify(await r.json(), null, 2);
      refreshHealth();
    });
    refreshHealth();
  </script>
</body>
</html>
"""


@app.get("/", response_class=HTMLResponse)
async def index():
    return LOCAL_UI_HTML


@app.get("/health")
async def health():
    return {"status": "ok", "rss_mb": round(get_current_rss_mb(), 2)}


@app.post("/api/convert")
async def api_convert(
    file: UploadFile = File(...),
    backend: str = Query("auto", pattern="^(auto|cairo|reportlab)$"),
):
    raw = await file.read()
    if len(raw) > 25 * 1024 * 1024:
        raise HTTPException(status_code=413, detail="File exceeds 25 MiB limit.")
    try:
        if backend == "auto":
            res = await POOL.convert_bytes(raw, filename_hint=file.filename or "upload.docx")
        else:
            from officelite_pdf import OfficeConverter

            conv = OfficeConverter(ConversionOptions(backend=backend))  # type: ignore[arg-type]
            res = conv.convert_bytes(raw, filename_hint=file.filename or "upload.docx")
    except UnsupportedOfficeFormatError as exc:
        raise HTTPException(status_code=415, detail=str(exc)) from exc

    stem = Path(file.filename or "document").stem
    return Response(
        content=res.pdf_bytes or b"",
        media_type="application/pdf",
        headers={
            "Content-Disposition": f'inline; filename="{stem}.pdf"',
            "X-OfficeLite-Pages": str(res.pages),
            "X-OfficeLite-Elapsed-Ms": f"{res.elapsed_ms:.2f}",
            "X-OfficeLite-Worker-RSS-MB": f"{res.worker_rss_mb:.2f}",
            "X-OfficeLite-Backend": res.backend_used,
        },
    )


@app.post("/api/batch-test")
async def api_batch_test(
    backend: str = Query("reportlab", pattern="^(auto|cairo|reportlab)$"),
    workers: int = Query(8, ge=1, le=16),
):
    with tempfile.TemporaryDirectory(prefix="ol_batch_") as tmp:
        root = Path(tmp)
        d_p, x_p, p_p = root / "a.docx", root / "b.xlsx", root / "c.pptx"
        build_sample_docx(d_p)
        build_sample_xlsx(x_p)
        build_sample_pptx(p_p)
        srcs = [p_p, x_p, d_p, p_p, x_p, d_p, p_p, x_p]
        jobs = [(s, root / f"out_{i}.pdf") for i, s in enumerate(srcs)]
        t0 = time.perf_counter()
        with ConverterPool(max_workers=workers, mode="thread", options=ConversionOptions(backend=backend)) as pool:  # type: ignore[arg-type]
            results = pool.convert_batch(jobs)
        wall_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "files_converted": len(results),
            "workers": workers,
            "backend": results[0].backend_used,
            "wall_time_ms": round(wall_ms, 2),
            "throughput_files_per_sec": round(len(results) / (wall_ms / 1000.0), 2),
            "peak_rss_mb": round(max(r.worker_rss_mb for r in results), 2),
        }


def main() -> None:
    parser = argparse.ArgumentParser(description="Run OfficeLite-PDF Test Web Application")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8080)
    args = parser.parse_args()
    uvicorn.run(app, host=args.host, port=args.port)


if __name__ == "__main__":
    main()
