"""Production FastAPI microservice example for `officelite-pdf`.

Run with:
    uvicorn examples.fastapi_service:app --host 0.0.0.0 --port 8080 --workers 1

The conversion runs in the native engine with the GIL released, so one process uses all
CPU cores. `AsyncConverterPool` bounds the number of requests admitted at once
(back-pressure), and the font index is shared by all worker threads.
"""

from __future__ import annotations

from contextlib import asynccontextmanager
from pathlib import Path
from urllib.parse import quote

from fastapi import FastAPI, File, HTTPException, UploadFile
from fastapi.responses import Response

from officelite_pdf import (
    AsyncConverterPool,
    ConversionError,
    ConversionOptions,
    UnsupportedOfficeFormatError,
    get_current_rss_mb,
)

MAX_UPLOAD_BYTES = 50 * 1024 * 1024  # upload size guard
pool: AsyncConverterPool | None = None


@asynccontextmanager
async def lifespan(app: FastAPI):
    global pool
    pool = AsyncConverterPool(
        max_queue_size=32,  # requests beyond this wait in the event loop
        options=ConversionOptions(compress_level=3),
    )
    yield
    pool.shutdown()


app = FastAPI(title="OfficeLite-PDF Conversion API", version="0.2.0", lifespan=lifespan)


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
        raise HTTPException(status_code=413, detail="Uploaded file is too large.")

    try:
        res = await pool.convert_bytes(raw, filename_hint=file.filename or None)
    except UnsupportedOfficeFormatError as exc:
        raise HTTPException(status_code=415, detail=str(exc)) from exc
    except ConversionError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc

    stem = Path(file.filename or "document").stem
    return Response(
        content=res.pdf_bytes or b"",
        media_type="application/pdf",
        headers={
            # RFC 5987 encoding keeps non-ASCII (e.g. Japanese) file names valid in HTTP headers.
            "Content-Disposition": f"inline; filename*=UTF-8''{quote(stem)}.pdf",
            "X-OfficeLite-Pages": str(res.pages),
            "X-OfficeLite-Elapsed-Ms": f"{res.elapsed_ms:.1f}",
            "X-OfficeLite-Worker-RSS-MB": f"{res.worker_rss_mb:.1f}",
            "X-OfficeLite-Backend": res.backend_used,
        },
    )
