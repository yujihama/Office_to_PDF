"""Production FastAPI microservice example for `officelite-pdf` (Hybrid Rust + Python fallback).

Run with:
    uvicorn examples.fastapi_service:app --host 0.0.0.0 --port 8080 --workers 1

When compiled with the native Rust engine (`officelite_pdf._native`), conversions run with the GIL
released across all CPU cores inside one process. When `_native` is absent, it seamlessly falls back
to the Pure-Python streaming OOXML engine.
"""

from __future__ import annotations

from contextlib import asynccontextmanager

from fastapi import FastAPI, File, HTTPException, Query, Request, UploadFile
from fastapi.responses import Response

from officelite_pdf import (
    AsyncConverterPool,
    ConversionError,
    ConversionOptions,
    ConversionTimeoutError,
    FontLicenseError,
    OfficeSecurityError,
    QueueFullError,
    UnsupportedOfficeFormatError,
    __version__,
    get_current_rss_mb,
    has_native_engine,
    sanitize_pdf_content_disposition,
)

MAX_UPLOAD_BYTES = 50 * 1024 * 1024  # 50 MiB strict streaming guard
UPLOAD_CHUNK_BYTES = 64 * 1024
pool: AsyncConverterPool | None = None


@asynccontextmanager
async def lifespan(_app: FastAPI):
    global pool
    pool = AsyncConverterPool(
        max_queue_size=32,
        options=ConversionOptions(
            backend="auto",
            compress_level=3,
            max_image_px=1600,
            gc_threshold_rss_mb=256.0,
        ),
        queue_timeout_s=15.0,
        conversion_timeout_s=60.0,
    )
    yield
    pool.shutdown()


app = FastAPI(title="OfficeLite-PDF Conversion API", version=__version__, lifespan=lifespan)


@app.get("/health")
async def health():
    return {
        "status": "ok",
        "version": __version__,
        "native_engine": has_native_engine(),
        "rss_mb": round(get_current_rss_mb(), 2),
    }


@app.post("/v1/convert/pdf")
async def convert_office_upload(
    request: Request,
    file: UploadFile = File(...),
    disposition: str = Query("inline", pattern="^(inline|attachment)$"),
):
    assert pool is not None
    cl = request.headers.get("content-length")
    if cl and cl.isdigit() and int(cl) > MAX_UPLOAD_BYTES + 512 * 1024:
        raise HTTPException(status_code=413, detail="Uploaded file exceeds 50 MiB limit.")

    buf = bytearray()
    while True:
        chunk = await file.read(UPLOAD_CHUNK_BYTES)
        if not chunk:
            break
        buf.extend(chunk)
        if len(buf) > MAX_UPLOAD_BYTES:
            raise HTTPException(status_code=413, detail="Uploaded file exceeds 50 MiB limit.")
    if not buf:
        raise HTTPException(status_code=400, detail="Uploaded file is empty.")

    try:
        res = await pool.convert_bytes(bytes(buf), filename_hint=file.filename or None)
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

    _, cd_header = sanitize_pdf_content_disposition(file.filename, disposition=disposition)  # type: ignore[arg-type]
    return Response(
        content=res.pdf_bytes or b"",
        media_type="application/pdf",
        headers={
            "Content-Disposition": cd_header,
            "X-OfficeLite-Pages": str(res.pages),
            "X-OfficeLite-Elapsed-Ms": f"{res.elapsed_ms:.1f}",
            "X-OfficeLite-Worker-RSS-MB": f"{res.worker_rss_mb:.1f}",
            "X-OfficeLite-Backend": res.backend_used,
        },
    )
