"""Backend selector with automatic `CairoBackend` -> `ReportLabBackend` fallback."""

from __future__ import annotations

from typing import Literal, Optional

from .base import PDFRendererBackend

BackendChoice = Literal["auto", "cairo", "reportlab"]


def create_backend(choice: BackendChoice = "auto", custom_ttf_path: Optional[str] = None) -> PDFRendererBackend:
    if choice in ("auto", "cairo"):
        try:
            from .cairo_backend import CairoBackend

            return CairoBackend()
        except Exception:
            if choice == "cairo":
                raise
    from .reportlab_backend import ReportLabBackend

    return ReportLabBackend(custom_ttf_path=custom_ttf_path)


__all__ = ["BackendChoice", "PDFRendererBackend", "create_backend"]
