"""Backend selector with commercial `license_policy` & `strict_commercial_fonts` governance."""

from __future__ import annotations

from typing import Literal, Optional

from .base import PDFRendererBackend

BackendChoice = Literal["auto", "native", "python", "cairo", "reportlab"]
LicensePolicy = Literal["allow_mpl_lgpl", "permissive_only"]


def create_backend(
    choice: BackendChoice = "auto",
    custom_ttf_path: Optional[str] = None,
    *,
    strict_commercial_fonts: bool = False,
    license_policy: LicensePolicy = "allow_mpl_lgpl",
) -> PDFRendererBackend:
    """Create a Pure-Python PDF rendering backend honoring license & font governance policies.

    - `choice="python"` behaves like `"auto"` within the Pure-Python engine.
    - When `license_policy="permissive_only"`, `choice` in `("auto", "python")` strictly selects
      pure-MIT/BSD `ReportLabBackend` (avoiding `pycairo` / `libcairo` MPL-1.1 / LGPL-2.1),
      and `choice="cairo"` raises a `PermissionError`.
    - When `custom_ttf_path` is explicitly supplied with `choice` in `("auto", "python")`,
      `ReportLabBackend` uses that verified TTF directly unless `choice="cairo"` is requested.
    """
    eff_choice = "auto" if choice in ("auto", "python") else choice
    if license_policy == "permissive_only":
        if eff_choice == "cairo":
            raise PermissionError(
                "Backend 'cairo' (pycairo / libcairo: MPL-1.1 OR LGPL-2.1) is disabled under "
                "license_policy='permissive_only'. Use backend='reportlab', 'native', or 'auto'."
            )
        from .reportlab_backend import ReportLabBackend

        return ReportLabBackend(
            custom_ttf_path=custom_ttf_path,
            strict_commercial_fonts=strict_commercial_fonts,
        )

    if eff_choice in ("auto", "cairo") and not (eff_choice == "auto" and custom_ttf_path):
        try:
            from .cairo_backend import CairoBackend

            return CairoBackend(strict_commercial_fonts=strict_commercial_fonts)
        except Exception:
            if eff_choice == "cairo":
                raise

    from .reportlab_backend import ReportLabBackend

    return ReportLabBackend(
        custom_ttf_path=custom_ttf_path,
        strict_commercial_fonts=strict_commercial_fonts,
    )


__all__ = ["BackendChoice", "LicensePolicy", "PDFRendererBackend", "create_backend"]
