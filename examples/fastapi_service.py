"""Production FastAPI microservice example for `officelite-pdf`.

Run with:
    uvicorn examples.fastapi_service:app --host 0.0.0.0 --port 8080 --workers 1

Because `AsyncConverterPool` shares a single font catalog across worker threads and
bounds concurrent in-flight conversions via an asyncio Semaphore, a single 256MB
container can safely handle high-concurrency `.docx`, `.xlsx`, and `.pptx` requests
without LibreOffice OOM kills or profile lock collisions.
"""

from __future__ import annotations

from contextlib import asynccontextmanager
from pathlib import Path

from fastapi import FastAPI, File, HTTPException, UploadFile
from fastapi.responses import Response

from officelite_pdf import (
    AsyncConverterPool,
    ConversionOptions,
    UnsupportedOfficeFormatError,
    get_current_rss_mb,
)

MAX_UPLOAD_BYTES = 25 * 1024 * 1024  # 25 MiB guard
pool: AsyncConverterPool | None = None


@asynccontextmanager
async def lifespan(app: FastAPI):
    global pool
    pool = AsyncConverterPool(
        max_workers=6,
        max_queue_size=32,
        options=ConversionOptions(backend="auto", max_image_px=1600, gc_threshold_rss_mb=220.0),
    )
    yield
    pool.shutdown()


app = FastAPI(title="OfficeLite-PDF Conversion API", version="0.1.0", lifespan=lifespan)


@app.get("/health")
async def health():
    return {
        "status": "ok",
        "rss_mb": round(get_current_rss_mb(), 2),
    }


@app.post("/v1/convert/pdf")
async def convert_office_upload(file: UploadFile = File(...)):
    assert pool is not None
    raw = await file.read()
    if len(raw) > MAX_UPLOAD_BYTES:
        raise HTTPException(status_code=413, detail="Uploaded file exceeds 25 MiB limit.")

    try:
        res = await pool.convert_bytes(raw, filename_hint=file.filename or "upload.docx")
    except UnsupportedOfficeFormatError as exc:
        raise HTTPException(status_code=415, detail=str(exc)) from exc

    stem = Path(file.filename or "document").stem
    return Response(
        content=res.pdf_bytes or b"",
        media_type="application/pdf",
        headers={
            "Content-Disposition": f'inline; filename="{stem}.pdf"',
            "X-OfficeLite-Pages": str(res.pages),
            "X-OfficeLite-Elapsed-Ms": f"{res.elapsed_ms:.1f}",
            "X-OfficeLite-Worker-RSS-MB": f"{res.worker_rss_mb:.1f}",
            "X-OfficeLite-Backend": res.backend_used,
        },
    )
