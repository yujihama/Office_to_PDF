#!/usr/bin/env python3
"""List every Rust crate linked into the shipped artefacts together with its licence,
and fail if any crate is not available under MIT or Apache-2.0.

One documented exception is accepted: Unicode character data under the Unicode License v3
("Unicode-3.0"). It is a permissive licence with MIT-like terms (use, modify, distribute and
sell freely; keep the copyright and permission notice), used by virtually every program that
processes text. With `--strict` it is rejected as well.

Usage:  python3 tools/license_audit.py [--strict] [--write THIRD_PARTY_LICENSES.md]
Only the Python standard library and `cargo` are required.
"""
from __future__ import annotations

import json
import re
import subprocess
import sys

ALLOWED = {"MIT", "Apache-2.0"}
# Permissive data licence for Unicode tables (see module docstring).
DATA_EXCEPTIONS = {"Unicode-3.0"}


PYTHON_FALLBACK_NOTICE = """
## Optional Pure-Python Streaming Fallback & Font Governance

When installed with the compiled Rust native engine (`officelite_pdf._native`), `officelite-pdf` has
**zero runtime Python package dependencies** (`dependencies = []`).

When installing the optional Pure-Python streaming fallback extras (`pip install "officelite-pdf[python]"`
or `pip install "officelite-pdf[strict-permissive]"` for environments without a native wheel), the
following permissive third-party Python packages are used (with zero `python-docx`, `openpyxl`,
`python-pptx`, or `XlsxWriter` runtime dependencies):

| Package | Extra | Licence (SPDX) | Bundled Native Library & Commercial Redistribution Notes |
| :-- | :-- | :-- | :-- |
| `lxml` | `python`, `strict-permissive`, `cairo` | `BSD-3-Clause` | Bundles `libxml2` and `libxslt` (`MIT`). |
| `Pillow` | `python`, `strict-permissive`, `cairo` | `MIT-CMU` | Binary wheels bundle `libfreetype` (**FreeType License / FTL**), `libjpeg-turbo` (**IJG + BSD-3-Clause**), `libpng` (`Libpng`), `zlib` (`Zlib`), and `libwebp` (`BSD-3-Clause`). Include standard FreeType and Independent JPEG Group attributions when redistributing binary containers. |
| `reportlab` | `python`, `strict-permissive` | `BSD-3-Clause` | `[strict-permissive]` pins `reportlab>=4.4.2,<6.0`, which uses `charset-normalizer` (`MIT`) and eliminates legacy `chardet<7.0` (`LGPL-2.1`). |
| `charset-normalizer` | `python`, `strict-permissive` | `MIT` | Permissive Unicode encoding detection. |
| `pycairo` / `libcairo` | `cairo` (optional) | `LGPL-2.1-only OR MPL-1.1` | Optional vector backend; commercial distributors may elect **MPL-1.1** (Section 3.6 *Larger Works*), or disable Cairo at runtime via `license_policy="permissive_only"`. |
| `fastapi`, `uvicorn`, `python-multipart` | `server` (optional) | `MIT` / `BSD-3-Clause` / `Apache-2.0` | Optional REST microservice wrapper. |

### Font Embedding Governance (`OS/2.fsType`)

Both the Rust native engine (`crates/officelite-core/src/fonts.rs`) and the Pure-Python fallback
engine (`src/officelite_pdf/font_guard.py`) inspect binary OpenType/TrueType `OS/2.fsType` permission
flags before embedding fonts into PDFs, automatically rejecting `0x0002` (Restricted License Embedding),
`0x0100` (No subsetting), and `0x0200` (Bitmap embedding only), and prioritizing SIL Open Font License 1.1
(`Noto Sans/Serif CJK`) and IPA Font License v1.0 (`IPAexGothic` / `IPAexMincho`) fonts.
"""

UNICODE_LICENSE = """UNICODE LICENSE V3

COPYRIGHT AND PERMISSION NOTICE

Copyright © 1991-2024 Unicode, Inc.

NOTICE TO USER: Carefully read the following legal agreement. BY DOWNLOADING, INSTALLING,
COPYING OR OTHERWISE USING DATA FILES, AND/OR SOFTWARE, YOU UNEQUIVOCALLY ACCEPT, AND AGREE
TO BE BOUND BY, ALL OF THE TERMS AND CONDITIONS OF THIS AGREEMENT. IF YOU DO NOT AGREE, DO
NOT DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE THE DATA FILES OR SOFTWARE.

Permission is hereby granted, free of charge, to any person obtaining a copy of data files
and any associated documentation (the "Data Files") or software and any associated
documentation (the "Software") to deal in the Data Files or Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
and/or sell copies of the Data Files or Software, and to permit persons to whom the Data
Files or Software are furnished to do so, provided that either (a) this copyright and
permission notice appear with all copies of the Data Files or Software, or (b) this
copyright and permission notice appear in associated Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT OF THIRD PARTY RIGHTS.

IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS NOTICE BE LIABLE FOR ANY
CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL DAMAGES, OR ANY DAMAGES WHATSOEVER RESULTING
FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER
TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THE DATA
FILES OR SOFTWARE.

Except as contained in this notice, the name of a copyright holder shall not be used in
advertising or otherwise to promote the sale, use or other dealings in these Data Files or
Software without prior written authorization of the copyright holder.
"""


def normal_deps(meta: dict, roots: list[str]) -> set[str]:
    """Package ids linked into the final artefacts: reachable from `roots` through normal
    (non-dev, non-build) dependencies, not descending into procedural-macro crates
    (those only run inside the compiler and are not part of the output)."""
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    proc_macros = {p["id"] for p in meta["packages"] if any("proc-macro" in t["kind"] for t in p["targets"])}
    seen: set[str] = set()
    stack = list(roots)
    while stack:
        pid = stack.pop()
        if pid in seen or pid in proc_macros:
            continue
        seen.add(pid)
        for dep in nodes[pid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                stack.append(dep["pkg"])
    return seen


def offers_allowed(expr: str, allowed: set | None = None) -> bool:
    """True if the SPDX expression can be satisfied using only MIT / Apache-2.0.

    Handles AND / OR / parentheses (and the legacy "MIT/Apache-2.0" spelling)."""
    tokens = re.findall(r"\(|\)|[^\s()]+", expr.replace("/", " OR "))
    pos = 0

    def parse_or() -> bool:
        nonlocal pos
        ok = parse_and()
        while pos < len(tokens) and tokens[pos].upper() == "OR":
            pos += 1
            ok = parse_and() or ok
        return ok

    def parse_and() -> bool:
        nonlocal pos
        ok = parse_atom()
        while pos < len(tokens) and tokens[pos].upper() == "AND":
            pos += 1
            ok = parse_atom() and ok
        return ok

    def parse_atom() -> bool:
        nonlocal pos
        if pos >= len(tokens):
            return False
        tok = tokens[pos]
        pos += 1
        if tok == "(":
            ok = parse_or()
            pos += 1  # ")"
            return ok
        return tok in (allowed if allowed is not None else ALLOWED)

    return parse_or() and pos >= len(tokens)


def main() -> int:
    meta = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1", "--locked"], text=True))
    pkgs = {p["id"]: p for p in meta["packages"]}
    members = set(meta["workspace_members"])
    used = normal_deps(meta, list(members)) - members
    strict = "--strict" in sys.argv
    rows, bad, exceptions = [], [], []
    for pid in sorted(used, key=lambda i: pkgs[i]["name"]):
        p = pkgs[pid]
        lic = p.get("license") or "UNKNOWN"
        rows.append((p["name"], p["version"], lic, p.get("repository") or ""))
        if offers_allowed(lic):
            continue
        if not strict and offers_allowed(lic, ALLOWED | DATA_EXCEPTIONS):
            exceptions.append((p["name"], lic))
            continue
        bad.append((p["name"], lic))
    lines = [
        "# Third-party licences",
        "",
        "Generated by `python3 tools/license_audit.py --write THIRD_PARTY_LICENSES.md`.",
        "",
        "These are all Rust crates compiled into the `officelite-pdf` binary and the Python extension",
        "(build-time-only and test-only crates are not shipped and therefore not listed).",
        "Every crate is usable under the MIT licence or the Apache License 2.0.",
        "",
        "| Crate | Version | Licence (SPDX) | Source |",
        "| :-- | :-- | :-- | :-- |",
    ]
    lines += [f"| {n} | {v} | {l} | {r} |" for n, v, l, r in rows]
    if exceptions:
        lines += [
            "",
            "## Unicode character data",
            "",
            "The following crates are MIT / Apache-2.0 licensed code that additionally contains",
            "tables generated from the Unicode Character Database, which is covered by the",
            "Unicode License v3 (`Unicode-3.0`). That licence permits commercial use, modification,",
            "distribution and sale without restriction; its only condition is that the copyright and",
            "permission notice below accompanies copies (the same obligation as the MIT licence).",
            "",
        ]
        lines += [f"- {n} (`{l}`)" for n, l in exceptions]
        lines += ["", "```text", UNICODE_LICENSE.rstrip(), "```"]
    lines += ["", PYTHON_FALLBACK_NOTICE.strip()]
    text = "\n".join(lines) + "\n"
    if "--write" in sys.argv:
        path = sys.argv[sys.argv.index("--write") + 1]
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(text)
    else:
        print(text)
    if bad:
        print("NOT MIT/Apache-2.0 compatible:", bad, file=sys.stderr)
        return 1
    note = f" ({len(exceptions)} with Unicode data under Unicode-3.0)" if exceptions else ""
    print(f"OK: {len(rows)} crates, all available under MIT or Apache-2.0{note}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
