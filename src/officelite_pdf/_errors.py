"""Unified exception hierarchy & dynamic Rust `_native` extension loader.

Allows `officelite_pdf` to run at peak speed with zero Python dependencies when the Rust
PyO3 extension (`officelite_pdf._native`) is compiled, while seamlessly falling back to the
zero-wrapper Pure-Python v0.2.0 streaming engine (`parsers/*` + `backends/*`) when `_native`
is absent or explicitly bypassed (`backend="python" | "reportlab" | "cairo"`).
"""

from __future__ import annotations

import sys
from types import ModuleType
from typing import Optional

try:
    from . import _native as _BOOT_NATIVE  # type: ignore[attr-defined]
except Exception:
    _BOOT_NATIVE = None  # type: ignore[assignment]


if _BOOT_NATIVE is not None:
    UnsupportedOfficeFormatError = _BOOT_NATIVE.UnsupportedOfficeFormatError
    ConversionError = _BOOT_NATIVE.ConversionError
else:

    class UnsupportedOfficeFormatError(ValueError):  # type: ignore[no-redef]
        """Input is not a supported `.docx` / `.xlsx` / `.pptx` OpenXML archive."""

    class ConversionError(RuntimeError):  # type: ignore[no-redef]
        """The document could not be converted."""


class OfficeSecurityError(UnsupportedOfficeFormatError):
    """Input archive violates ZIP-bomb, size, entry-count, or path-traversal security limits."""


class ConversionTimeoutError(TimeoutError):
    """Document conversion exceeded the configured execution timeout."""


class QueueFullError(RuntimeError):
    """In-flight + queued conversion requests exceeded bounded server capacity."""


def get_native_module() -> Optional[ModuleType]:
    """Return the compiled `officelite_pdf._native` module if currently available, else `None`.

    Respects runtime overrides such as `sys.modules["officelite_pdf._native"] = None` in tests.
    """
    key = "officelite_pdf._native"
    if key in sys.modules:
        mod = sys.modules[key]
        return mod if mod is not None else None
    return _BOOT_NATIVE


def has_native_engine() -> bool:
    """Return `True` if the compiled Rust `officelite_pdf._native` engine is available."""
    return get_native_module() is not None


__all__ = [
    "ConversionError",
    "ConversionTimeoutError",
    "OfficeSecurityError",
    "QueueFullError",
    "UnsupportedOfficeFormatError",
    "get_native_module",
    "has_native_engine",
]
