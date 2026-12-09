"""Standalone Hardened Application Server (`server.py`) for `officelite-pdf`.

Key production & security fixes:
- Zero runtime dependency on `tests/` or `python-docx`/`openpyxl`/`python-pptx` (self-contained minimal
  OpenXML sample builders for `/api/batch-test`).
- Self-contained CSS UI without `cdn.tailwindcss.com` Play CDN commercial restriction.
- Streaming 64 KiB upload chunk cap (`HTTP 413` before reading unbounded GBs into RAM).
- Routes ALL backends (`auto`, `cairo`, `reportlab`, plus `permissive_only` / `strict_commercial_fonts`)
  through bounded `AsyncConverterPool` instances so the asyncio event loop is NEVER blocked.
- RFC 6266 / RFC 5987 UTF-8 `Content-Disposition` headers (`監査報告書_2026.docx` never triggers HTTP 500).
"""

from __future__ import annotations

import argparse
import asyncio
from contextlib import asynccontextmanager
from io import BytesIO
from pathlib import Path
import sys
import tempfile
import time
import zipfile

REPO_DIR = Path(__file__).resolve().parent
if (REPO_DIR / "src").is_dir():
    sys.path.insert(0, str(REPO_DIR / "src"))

from fastapi import FastAPI, File, HTTPException, Query, Request, UploadFile
from fastapi.responses import HTMLResponse, Response
import uvicorn

from officelite_pdf import (
    ConversionError,
    has_native_engine,
    AsyncConverterPool,
    ConversionOptions,
    ConversionTimeoutError,
    ConverterPool,
    FontLicenseError,
    OfficeSecurityError,
    QueueFullError,
    UnsupportedOfficeFormatError,
    __version__,
    get_current_rss_mb,
    sanitize_pdf_content_disposition,
)

MAX_UPLOAD_BYTES = 50 * 1024 * 1024  # 50 MiB strict streaming guard
UPLOAD_CHUNK_BYTES = 64 * 1024

_POOLS: dict[tuple[str, bool], AsyncConverterPool] = {}
_POOL_INIT_LOCK = asyncio.Lock()


async def _get_pool(backend: str, strict_commercial_fonts: bool) -> AsyncConverterPool:
    key = (backend, strict_commercial_fonts)
    pool = _POOLS.get(key)
    if pool is not None:
        return pool
    async with _POOL_INIT_LOCK:
        pool = _POOLS.get(key)
        if pool is None:
            lic_policy = "permissive_only" if backend == "reportlab" else "allow_mpl_lgpl"
            pool = AsyncConverterPool(
                max_workers=min(6, max(2, __import__("os").cpu_count() or 2)),
                max_queue_size=32,
                options=ConversionOptions(
                    backend=backend,  # type: ignore[arg-type]
                    max_image_px=1600,
                    gc_threshold_rss_mb=256.0,
                    strict_commercial_fonts=strict_commercial_fonts,
                    license_policy=lic_policy,  # type: ignore[arg-type]
                ),
            )
            _POOLS[key] = pool
        return pool


@asynccontextmanager
async def lifespan(_app: FastAPI):
    await _get_pool("auto", False)
    yield
    for p in list(_POOLS.values()):
        p.shutdown()
    _POOLS.clear()


app = FastAPI(title="OfficeLite-PDF Conversion Server", version=__version__, lifespan=lifespan)


async def _read_upload_bounded(request: Request, file: UploadFile, max_bytes: int = MAX_UPLOAD_BYTES) -> bytes:
    cl = request.headers.get("content-length")
    if cl and cl.isdigit() and int(cl) > max_bytes + 512 * 1024:
        raise HTTPException(status_code=413, detail=f"Payload exceeds {max_bytes // (1024 * 1024)} MiB limit.")
    buf = bytearray()
    while True:
        chunk = await file.read(UPLOAD_CHUNK_BYTES)
        if not chunk:
            break
        buf.extend(chunk)
        if len(buf) > max_bytes:
            raise HTTPException(status_code=413, detail=f"File exceeds {max_bytes // (1024 * 1024)} MiB limit.")
    if not buf:
        raise HTTPException(status_code=400, detail="Uploaded file is empty.")
    return bytes(buf)


def _write_minimal_ooxml_samples(root: Path) -> tuple[Path, Path, Path]:
    """Self-contained zero-dependency OpenXML sample builder (requires no `tests/` or wrapper packages)."""
    d_p, x_p, p_p = root / "sample.docx", root / "sample.xlsx", root / "sample.pptx"

    with zipfile.ZipFile(d_p, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(
            "[Content_Types].xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            '<Default Extension="xml" ContentType="application/xml"/>'
            '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
            "</Types>",
        )
        zf.writestr(
            "_rels/.rels",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>'
            "</Relationships>",
        )
        zf.writestr(
            "word/document.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
            "<w:body><w:p><w:r><w:t>OfficeLite-PDF 商用・高並行変換ベンチマーク検証 (DOCX)</w:t></w:r></w:p></w:body>"
            "</w:document>",
        )

    with zipfile.ZipFile(x_p, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(
            "[Content_Types].xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            '<Default Extension="xml" ContentType="application/xml"/>'
            '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
            '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
            "</Types>",
        )
        zf.writestr(
            "_rels/.rels",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>'
            "</Relationships>",
        )
        zf.writestr(
            "xl/workbook.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
            'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
            '<sheets><sheet name="集計" sheetId="1" r:id="rId1"/></sheets></workbook>',
        )
        zf.writestr(
            "xl/_rels/workbook.xml.rels",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>'
            "</Relationships>",
        )
        zf.writestr(
            "xl/worksheets/sheet1.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
            "<sheetData>"
            '<row r="1"><c r="A1" t="inlineStr"><is><t>売上</t></is></c><c r="B1"><v>12500</v></c></row>'
            '<row r="2"><c r="A2" t="inlineStr"><is><t>合計</t></is></c><c r="B2"><f>SUM(B1:B1)*1.1</f></c></row>'
            "</sheetData></worksheet>",
        )

    with zipfile.ZipFile(p_p, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(
            "[Content_Types].xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            '<Default Extension="xml" ContentType="application/xml"/>'
            '<Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>'
            '<Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>'
            "</Types>",
        )
        zf.writestr(
            "_rels/.rels",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>'
            "</Relationships>",
        )
        zf.writestr(
            "ppt/presentation.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" '
            'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
            '<p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst>'
            '<p:sldSz cx="12192000" cy="6858000"/></p:presentation>',
        )
        zf.writestr(
            "ppt/_rels/presentation.xml.rels",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>'
            "</Relationships>",
        )
        zf.writestr(
            "ppt/slides/slide1.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" '
            'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">'
            "<p:cSld><p:spTree><p:sp>"
            '<p:spPr><a:xfrm><a:off x="914400" y="914400"/><a:ext cx="9144000" cy="1828800"/></a:xfrm></p:spPr>'
            "<p:txBody><a:bodyPr/><a:p><a:r><a:t>OfficeLite-PDF スライド高速変換検証</a:t></a:r></a:p></p:txBody>"
            "</p:sp></p:spTree></p:cSld></p:sld>",
        )
    return d_p, x_p, p_p


LOCAL_UI_HTML = """<!DOCTYPE html>
<html lang="ja">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>OfficeLite-PDF ローカル検証サーバー</title>
  <style>
    :root { font-family: system-ui, -apple-system, sans-serif; color: #0f172a; background: #f8fafc; }
    body { margin: 0; padding: 24px; }
    .wrap { max-width: 1024px; margin: 0 auto; display: flex; flex-direction: column; gap: 20px; }
    .hero { background: #0f172a; color: #fff; border-radius: 16px; padding: 22px 24px; display: flex; flex-wrap: wrap; justify-content: space-between; align-items: center; gap: 12px; }
    .hero h1 { margin: 0; font-size: 1.2rem; }
    .hero p { margin: 4px 0 0; font-size: 0.78rem; color: #cbd5e1; }
    .pill { font-size: 0.78rem; background: #1e293b; padding: 8px 14px; border-radius: 10px; border: 1px solid #334155; }
    .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(320px, 1fr)); gap: 20px; }
    .card { background: #fff; border: 1px solid #e2e8f0; border-radius: 16px; padding: 20px; box-shadow: 0 1px 2px rgba(15,23,42,0.04); display: flex; flex-direction: column; gap: 14px; }
    .card h2 { margin: 0; font-size: 0.95rem; }
    .row { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; }
    select, input[type="file"] { font-size: 0.8rem; padding: 7px 10px; border: 1px solid #cbd5e1; border-radius: 8px; background: #fff; }
    button { font-size: 0.8rem; font-weight: 600; color: #fff; border: 0; border-radius: 8px; padding: 9px 16px; cursor: pointer; }
    .btn-primary { background: #2563eb; }
    .btn-emerald { background: #059669; }
    pre, .meta { font-size: 0.78rem; border-radius: 10px; padding: 12px; margin: 0; overflow-x: auto; }
    .meta { background: #f1f5f9; color: #334155; }
    pre { background: #0f172a; color: #f8fafc; min-height: 72px; }
    .hidden { display: none; }
    iframe { width: 100%; height: 600px; border: 1px solid #e2e8f0; border-radius: 8px; }
  </style>
</head>
<body>
  <div class="wrap">
    <div class="hero">
      <div>
        <h1>OfficeLite-PDF ローカル変換テストサーバー (v0.2.0)</h1>
        <p>Rust ネイティブコア既定 + ゼロラッパー Pure-Python ストリーミング自動フォールバック &amp; OS/2 fsType 監査</p>
      </div>
      <div id="health-pill" class="pill">RSS計測中...</div>
    </div>
    <div class="grid">
      <div class="card">
        <h2>ファイルをアップロードしてPDF変換</h2>
        <input id="upload-file" type="file" accept=".docx,.xlsx,.pptx" />
        <div class="row">
          <select id="backend-sel">
            <option value="auto">backend: auto (Rust native既定 / Python自動フォールバック)</option>
            <option value="native">backend: native (Rustコア強制)</option>
            <option value="python">backend: python (Pure-Python自動選択)</option>
            <option value="reportlab">backend: reportlab (純MIT/BSD・超省メモリ)</option>
            <option value="cairo">backend: cairo (CJKサブセット埋込)</option>
          </select>
          <label style="font-size:0.76rem;display:flex;align-items:center;gap:4px;">
            <input id="strict-fonts" type="checkbox" /> 商用フォント厳格モード
          </label>
          <button id="convert-btn" class="btn-primary">PDFへ変換</button>
        </div>
        <div id="result-meta" class="meta hidden"></div>
      </div>
      <div class="card">
        <h2>8ファイル同時並行ストレステスト実行</h2>
        <div class="row">
          <select id="bench-backend">
            <option value="auto">auto (native既定)</option>
            <option value="reportlab">reportlab</option>
            <option value="cairo">cairo</option>
          </select>
          <button id="bench-btn" class="btn-emerald">並行テスト実行</button>
        </div>
        <pre id="bench-out">待機中...</pre>
      </div>
    </div>
    <div id="pdf-frame-wrap" class="card hidden">
      <h2>生成PDFプレビュー</h2>
      <iframe id="pdf-iframe"></iframe>
    </div>
  </div>
  <script>
    async function refreshHealth() {
      const r = await fetch('/health');
      const d = await r.json();
      document.getElementById('health-pill').textContent = 'Status: OK | Process RSS: ' + d.rss_mb + ' MiB';
    }
    document.getElementById('convert-btn').addEventListener('click', async () => {
      const f = document.getElementById('upload-file').files[0];
      if (!f) return;
      const backend = document.getElementById('backend-sel').value;
      const strict = document.getElementById('strict-fonts').checked;
      const fd = new FormData();
      fd.append('file', f);
      const q = new URLSearchParams({ backend, strict_commercial_fonts: String(strict) });
      const res = await fetch('/api/convert?' + q.toString(), { method: 'POST', body: fd });
      const meta = document.getElementById('result-meta');
      if (!res.ok) {
        meta.textContent = '変換エラー (' + res.status + '): ' + (await res.text());
        meta.classList.remove('hidden');
        return;
      }
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      meta.textContent = `完了: ${res.headers.get('X-OfficeLite-Pages')}p | ${res.headers.get('X-OfficeLite-Elapsed-Ms')} ms | RSS: ${res.headers.get('X-OfficeLite-Worker-RSS-MB')} MiB | Backend: ${res.headers.get('X-OfficeLite-Backend')}`;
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
    return {"status": "ok", "version": __version__, "native_engine": has_native_engine(), "rss_mb": round(get_current_rss_mb(), 2)}


@app.post("/api/convert")
async def api_convert(
    request: Request,
    file: UploadFile = File(...),
    backend: str = Query("auto", pattern="^(auto|native|python|cairo|reportlab)$"),
    strict_commercial_fonts: bool = Query(False),
):
    raw = await _read_upload_bounded(request, file, MAX_UPLOAD_BYTES)
    pool = await _get_pool(backend, strict_commercial_fonts)
    try:
        res = await pool.convert_bytes(raw, filename_hint=file.filename or "upload.docx")
    except OfficeSecurityError as exc:
        raise HTTPException(status_code=413, detail=str(exc)) from exc
    except UnsupportedOfficeFormatError as exc:
        raise HTTPException(status_code=415, detail=str(exc)) from exc
    except FontLicenseError as exc:
        raise HTTPException(status_code=403, detail=str(exc)) from exc
    except ConversionError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc
    except QueueFullError as exc:
        raise HTTPException(status_code=503, detail=str(exc)) from exc
    except ConversionTimeoutError as exc:
        raise HTTPException(status_code=504, detail=str(exc)) from exc

    _, cd_header = sanitize_pdf_content_disposition(file.filename, disposition="inline")
    return Response(
        content=res.pdf_bytes or b"",
        media_type="application/pdf",
        headers={
            "Content-Disposition": cd_header,
            "X-OfficeLite-Pages": str(res.pages),
            "X-OfficeLite-Elapsed-Ms": f"{res.elapsed_ms:.2f}",
            "X-OfficeLite-Worker-RSS-MB": f"{res.worker_rss_mb:.2f}",
            "X-OfficeLite-Backend": res.backend_used,
        },
    )


def _run_batch_benchmark_sync(backend: str, workers: int) -> dict:
    with tempfile.TemporaryDirectory(prefix="ol_batch_") as tmp:
        root = Path(tmp)
        try:
            from tests.sample_docs import build_sample_docx, build_sample_pptx, build_sample_xlsx

            d_p, x_p, p_p = root / "a.docx", root / "b.xlsx", root / "c.pptx"
            build_sample_docx(d_p)
            build_sample_xlsx(x_p)
            build_sample_pptx(p_p)
        except Exception:
            d_p, x_p, p_p = _write_minimal_ooxml_samples(root)

        srcs = [p_p, x_p, d_p, p_p, x_p, d_p, p_p, x_p]
        jobs = [(s, root / f"out_{i}.pdf") for i, s in enumerate(srcs)]
        t0 = time.perf_counter()
        opts = ConversionOptions(backend=backend)  # type: ignore[arg-type]
        with ConverterPool(max_workers=workers, mode="auto", options=opts) as pool:
            results = pool.convert_batch(jobs)
            tree_rss = pool.get_total_rss_mb()
        wall_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "files_converted": len(results),
            "workers": workers,
            "backend": results[0].backend_used,
            "wall_time_ms": round(wall_ms, 2),
            "throughput_files_per_sec": round(len(results) / max(1e-6, wall_ms / 1000.0), 2),
            "peak_rss_mb": round(max(tree_rss, max(r.worker_rss_mb for r in results)), 2),
        }


@app.post("/api/batch-test")
async def api_batch_test(
    backend: str = Query("auto", pattern="^(auto|native|python|cairo|reportlab)$"),
    workers: int = Query(8, ge=1, le=64),
):
    return await asyncio.to_thread(_run_batch_benchmark_sync, backend, workers)


def main() -> None:
    parser = argparse.ArgumentParser(description="Run OfficeLite-PDF Test Web Application")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8080)
    args = parser.parse_args()
    uvicorn.run(app, host=args.host, port=args.port)


if __name__ == "__main__":
    main()
