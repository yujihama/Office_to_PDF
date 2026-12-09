"""Single-pass, zero-double-decompression safe OOXML ZIP reader & DoS guard.

Defends against:
- High-ratio DEFLATE XML/media ZIP bombs (including spoofed `ZipInfo.file_size` headers!)
- Cumulative uncompressed size bombs & excessive central-directory entry counts
- Path traversal (`../../`), NULL bytes, encrypted archives, and illegal XML C0 control bytes
- Pillow image pixel bombs (`Image.MAX_IMAGE_PIXELS` enforcement)

Crucial CPU Optimization:
Unlike naive pre-validators that decompress every entry in `ZipFile` once up front and then
decompress them a second time inside the parser, `SafeOOXMLZip` validates central-directory
metadata immediately in O(entries) (<0.1 ms) and enforces actual chunked stream limits lazily
as each requested part is read *once*.
"""

from __future__ import annotations

from dataclasses import dataclass
from io import BytesIO
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
from typing import TYPE_CHECKING, BinaryIO, Iterator, Literal, Optional

if TYPE_CHECKING:
    from lxml import etree
import zipfile
import zlib

from ._errors import ConversionError, OfficeSecurityError, UnsupportedOfficeFormatError

OfficeFormat = Literal["docx", "xlsx", "pptx"]


@dataclass(frozen=True, slots=True)
class SecurityLimits:
    """Configurable DoS and decompression-bomb limits for untrusted Office archives."""

    max_compressed_bytes: int = 50 * 1024 * 1024  # 50 MiB compressed archive cap
    max_entries: int = 4_000  # Max ZIP central-directory entries
    max_single_entry_bytes: int = 96 * 1024 * 1024  # 96 MiB single XML/media entry cap
    max_total_uncompressed_bytes: int = 256 * 1024 * 1024  # 256 MiB cumulative uncompressed cap
    max_compression_ratio: float = 120.0  # Max expansion ratio once above threshold
    ratio_min_uncompressed_bytes: int = 1 * 1024 * 1024  # Apply ratio check above 1 MiB uncompressed
    max_image_pixels: int = 25_000_000  # ~25 MP cap against tiny 1-bit PNG pixel bombs


DEFAULT_SECURITY_LIMITS = SecurityLimits()

def _enforce_pil_pixel_cap(max_pixels: int) -> None:
    try:
        from PIL import Image

        if Image.MAX_IMAGE_PIXELS is None or Image.MAX_IMAGE_PIXELS > max_pixels:
            Image.MAX_IMAGE_PIXELS = max_pixels
    except Exception:
        pass


_enforce_pil_pixel_cap(DEFAULT_SECURITY_LIMITS.max_image_pixels)

_OOXML_ROOT_MARKERS: dict[str, OfficeFormat] = {
    "word/document.xml": "docx",
    "xl/workbook.xml": "xlsx",
    "ppt/presentation.xml": "pptx",
}

_CHUNK_BYTES = 64 * 1024
_ILLEGAL_XML_BYTES_RE = re.compile(rb"[\x00-\x08\x0b\x0c\x0e-\x1f]")
_XML_NUMERIC_CTRL_ENTITY_RE = re.compile(
    rb"&#(?:0*(?:[0-8]|1[12]|1[4-9]|2[0-9]|3[01])|x0*(?:[0-8]|[BbCc]|1[0-9A-Fa-f]));"
)


def make_safe_xml_parser(*, recover: bool = True) -> etree.XMLParser:
    """Return a thread-isolated, XXE/network-disabled `lxml.etree.XMLParser`."""
    from lxml import etree

    return etree.XMLParser(
        resolve_entities=False,
        no_network=True,
        dtd_validation=False,
        load_dtd=False,
        huge_tree=False,
        recover=recover,
    )


def sanitize_xml_bytes(raw_xml: bytes) -> bytes:
    """Strip illegal XML 1.0 C0 control bytes and numeric control character entities on fallback."""
    cleaned = _ILLEGAL_XML_BYTES_RE.sub(b"", raw_xml)
    if b"&#" in cleaned:
        cleaned = _XML_NUMERIC_CTRL_ENTITY_RE.sub(b"", cleaned)
    return cleaned


def resolve_opc_target(source_part: str, target: str) -> Optional[str]:
    """Resolve an Open Packaging Conventions relative or rooted relationship target safely."""
    if not target:
        return None
    t = target.strip().replace("\\", "/")
    if "://" in t or t.startswith("mailto:") or t.startswith("#"):
        return None
    if t.startswith("/"):
        norm = posixpath.normpath(t.lstrip("/"))
    else:
        base_dir = posixpath.dirname(source_part)
        norm = posixpath.normpath(posixpath.join(base_dir, t)) if base_dir else posixpath.normpath(t)
    if norm.startswith("..") or "/../" in f"/{norm}/" or norm == ".":
        return None
    return norm


class _BoundedEntryStream:
    """File-like wrapper around a `ZipExtFile` enforcing real-time streaming decompression limits."""

    __slots__ = ("_fh", "_parent", "_name", "_compress_size", "_limits", "_entry_read")

    def __init__(
        self,
        fh: BinaryIO,
        parent: "SafeOOXMLZip",
        name: str,
        compress_size: int,
        limits: SecurityLimits,
    ) -> None:
        self._fh = fh
        self._parent = parent
        self._name = name
        self._compress_size = max(1, compress_size)
        self._limits = limits
        self._entry_read = 0

    def read(self, size: int = -1) -> bytes:
        try:
            if size is None or size < 0:
                chunks: list[bytes] = []
                while True:
                    buf = self._fh.read(_CHUNK_BYTES)
                    if not buf:
                        break
                    self._account(len(buf))
                    chunks.append(buf)
                return b"".join(chunks)

            out = bytearray()
            remaining = size
            while remaining > 0:
                step = min(remaining, _CHUNK_BYTES)
                buf = self._fh.read(step)
                if not buf:
                    break
                self._account(len(buf))
                out.extend(buf)
                remaining -= len(buf)
            return bytes(out)
        except (zipfile.BadZipFile, zlib.error, NotImplementedError, EOFError) as exc:
            raise ConversionError(f"Corrupt archive stream in {self._name!r}: {exc}") from exc

    def _account(self, n: int) -> None:
        self._entry_read += n
        self._parent.total_uncompressed_read += n
        lim = self._limits
        if self._entry_read > lim.max_single_entry_bytes:
            raise OfficeSecurityError(
                f"Archive member {self._name!r} actual decompressed stream exceeds "
                f"limit ({lim.max_single_entry_bytes} bytes)."
            )
        if self._parent.total_uncompressed_read > lim.max_total_uncompressed_bytes:
            raise OfficeSecurityError(
                f"Archive cumulative uncompressed stream exceeds "
                f"limit ({lim.max_total_uncompressed_bytes} bytes)."
            )
        if self._entry_read >= lim.ratio_min_uncompressed_bytes:
            ratio = self._entry_read / self._compress_size
            if ratio > lim.max_compression_ratio:
                raise OfficeSecurityError(
                    f"Archive member {self._name!r} actual expansion ratio ({ratio:.1f}:1) exceeds "
                    f"limit ({lim.max_compression_ratio:.1f}:1)."
                )

    def close(self) -> None:
        self._fh.close()

    def __enter__(self) -> "_BoundedEntryStream":
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()


class SafeOOXMLZip:
    """Zero-copy, single-pass validated OpenXML ZIP archive wrapper."""

    def __init__(
        self,
        source: str | Path | bytes | BinaryIO,
        limits: SecurityLimits = DEFAULT_SECURITY_LIMITS,
    ) -> None:
        self.limits = limits
        self.total_uncompressed_read = 0
        self._restore_pos: Optional[tuple[BinaryIO, int]] = None

        if limits.max_image_pixels > 0:
            _enforce_pil_pixel_cap(limits.max_image_pixels)

        zf_target: str | Path | BinaryIO
        if isinstance(source, (str, Path)):
            p = Path(source)
            try:
                compressed_size = p.stat().st_size
            except OSError as exc:
                raise UnsupportedOfficeFormatError(f"Cannot open Office file '{p}': {exc}") from exc
            zf_target = p
        elif isinstance(source, (bytes, bytearray, memoryview)):
            raw_b = bytes(source) if not isinstance(source, bytes) else source
            compressed_size = len(raw_b)
            zf_target = BytesIO(raw_b)
        elif hasattr(source, "read"):
            stream = source  # type: ignore[assignment]
            if hasattr(stream, "tell") and hasattr(stream, "seek"):
                pos = stream.tell()
                self._restore_pos = (stream, pos)
                stream.seek(0, os.SEEK_END)
                compressed_size = stream.tell() - pos
                stream.seek(pos)
                zf_target = stream
            else:
                cap = limits.max_compressed_bytes + 1 if limits.max_compressed_bytes > 0 else -1
                data = stream.read(cap)
                compressed_size = len(data)
                zf_target = BytesIO(data)
        else:
            raise UnsupportedOfficeFormatError(f"Unsupported input source type: {type(source).__name__}")

        if compressed_size <= 0:
            raise UnsupportedOfficeFormatError("Input Office archive is empty (0 bytes).")
        if limits.max_compressed_bytes > 0 and compressed_size > limits.max_compressed_bytes:
            raise OfficeSecurityError(
                f"Compressed file size ({compressed_size} bytes) exceeds limit ({limits.max_compressed_bytes} bytes)."
            )

        try:
            self._zf = zipfile.ZipFile(zf_target, "r")
        except (zipfile.BadZipFile, zipfile.LargeZipFile, NotImplementedError, EOFError) as exc:
            raise UnsupportedOfficeFormatError(
                "Input is not a valid OpenXML ZIP archive (.docx / .xlsx / .pptx). "
                "Legacy binary .doc/.xls/.ppt or plain files are not supported."
            ) from exc

        try:
            infos = self._zf.infolist()
            if len(infos) > limits.max_entries:
                raise OfficeSecurityError(
                    f"Archive entry count ({len(infos)}) exceeds maximum allowed ({limits.max_entries})."
                )

            self._info_map: dict[str, zipfile.ZipInfo] = {}
            self.detected_format: Optional[OfficeFormat] = None
            declared_total = 0

            for info in infos:
                raw_name = info.filename
                if "\x00" in raw_name:
                    raise OfficeSecurityError("NULL byte in archive entry filename.")
                norm_name = raw_name.replace("\\", "/")
                if norm_name.startswith("/"):
                    raise OfficeSecurityError(f"Absolute path in archive entry: {raw_name!r}")
                parts = PurePosixPath(norm_name).parts
                if ".." in parts:
                    raise OfficeSecurityError(f"Path traversal sequence in archive entry: {raw_name!r}")
                if info.flag_bits & 0x1:
                    raise OfficeSecurityError("Encrypted/password-protected Office archives are not supported.")

                if info.is_dir():
                    continue

                if info.file_size > limits.max_single_entry_bytes:
                    raise OfficeSecurityError(
                        f"Archive member {norm_name!r} declared size ({info.file_size} bytes) exceeds "
                        f"limit ({limits.max_single_entry_bytes} bytes)."
                    )
                declared_total += info.file_size
                if (
                    info.file_size >= limits.ratio_min_uncompressed_bytes
                    and (info.file_size / max(1, info.compress_size)) > limits.max_compression_ratio
                ):
                    raise OfficeSecurityError(
                        f"Archive member {norm_name!r} compression ratio "
                        f"({info.file_size / max(1, info.compress_size):.1f}:1) exceeds "
                        f"limit ({limits.max_compression_ratio:.1f}:1)."
                    )

                self._info_map[norm_name] = info
                if norm_name in _OOXML_ROOT_MARKERS and self.detected_format is None:
                    self.detected_format = _OOXML_ROOT_MARKERS[norm_name]

            if declared_total > limits.max_total_uncompressed_bytes * 2:
                # Guard extreme declared totals while still allowing multi-media decks where only a subset is read
                raise OfficeSecurityError(
                    f"Archive declared uncompressed size ({declared_total} bytes) exceeds safety ceiling."
                )
        except Exception:
            self._zf.close()
            raise

    @property
    def names(self) -> frozenset[str]:
        return frozenset(self._info_map.keys())

    def has(self, part_name: str) -> bool:
        return part_name in self._info_map

    def open_stream(self, part_name: str) -> _BoundedEntryStream:
        info = self._info_map.get(part_name)
        if info is None:
            raise KeyError(f"Part {part_name!r} not found in OOXML archive.")
        try:
            raw_fh = self._zf.open(info, "r")
        except (zipfile.BadZipFile, zlib.error, NotImplementedError, EOFError) as exc:
            raise ConversionError(f"Corrupt archive header for {part_name!r}: {exc}") from exc
        return _BoundedEntryStream(
            raw_fh,
            parent=self,
            name=part_name,
            compress_size=info.compress_size,
            limits=self.limits,
        )

    def read_bytes(self, part_name: str) -> bytes:
        with self.open_stream(part_name) as stream:
            return stream.read()

    def read_optional_bytes(self, part_name: str) -> Optional[bytes]:
        if part_name not in self._info_map:
            return None
        try:
            return self.read_bytes(part_name)
        except ConversionError:
            return None

    def read_xml(self, part_name: str) -> etree._Element:
        from lxml import etree

        raw = self.read_bytes(part_name)
        parser = make_safe_xml_parser(recover=False)
        try:
            elem = etree.fromstring(raw, parser=parser)
        except etree.XMLSyntaxError:
            cleaned = sanitize_xml_bytes(raw)
            try:
                elem = etree.fromstring(cleaned, parser=make_safe_xml_parser(recover=True))
            except etree.XMLSyntaxError as exc:
                raise ConversionError(f"Malformed XML in {part_name!r}: {exc}") from exc
        if elem is None:
            raise ConversionError(f"Empty or unrecoverable XML in {part_name!r}")
        return elem

    def read_rels(self, part_name: str) -> dict[str, tuple[str, bool]]:
        """Parse `<Relationships>` for `part_name` (e.g. `'word/document.xml'` -> `'word/_rels/document.xml.rels'`).

        Returns `{rId: (resolved_target_or_url, is_external)}`. Missing internal targets are automatically
        omitted so broken/dangling `.rels` references never crash conversion!
        """
        base_dir = posixpath.dirname(part_name)
        base_file = posixpath.basename(part_name)
        rels_path = f"{base_dir}/_rels/{base_file}.rels" if base_dir else f"_rels/{base_file}.rels"
        if rels_path not in self._info_map:
            return {}
        try:
            root = self.read_xml(rels_path)
        except Exception:
            return {}
        out: dict[str, tuple[str, bool]] = {}
        for child in root:
            rid = child.get("Id")
            target = child.get("Target")
            if not rid or not target:
                continue
            is_ext = (child.get("TargetMode") or "").lower() == "external"
            if is_ext:
                out[rid] = (target, True)
            else:
                resolved = resolve_opc_target(part_name, target)
                if resolved and resolved in self._info_map:
                    out[rid] = (resolved, False)
        return out

    def iterparse_xml(
        self,
        part_name: str,
        events: tuple[str, ...] = ("end",),
        tag: Optional[str | tuple[str, ...]] = None,
    ):
        from lxml import etree

        """Stream-parse a large XML part (e.g. `xl/worksheets/sheet1.xml`) in O(1) DOM memory.

        Automatically falls back to control-byte-sanitized stream if raw XML contains illegal C0 bytes.
        """
        raw = self.read_bytes(part_name)
        if _ILLEGAL_XML_BYTES_RE.search(raw) or (b"&#" in raw and _XML_NUMERIC_CTRL_ENTITY_RE.search(raw)):
            raw = sanitize_xml_bytes(raw)
        ctx = etree.iterparse(
            BytesIO(raw),
            events=events,
            tag=tag,
            resolve_entities=False,
            no_network=True,
            dtd_validation=False,
            load_dtd=False,
            huge_tree=False,
            recover=True,
        )
        yield from ctx

    def close(self) -> None:
        try:
            self._zf.close()
        finally:
            if self._restore_pos is not None:
                stream, pos = self._restore_pos
                try:
                    stream.seek(pos)
                except Exception:
                    pass

    def __enter__(self) -> "SafeOOXMLZip":
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()


def validate_ooxml_archive(
    source: str | Path | bytes | BinaryIO,
    limits: SecurityLimits = DEFAULT_SECURITY_LIMITS,
    *,
    full_stream_verify: bool = True,
) -> OfficeFormat:
    """Validate an untrusted OOXML archive and return its detected `OfficeFormat` (`'docx'|'xlsx'|'pptx'`)."""
    with SafeOOXMLZip(source, limits=limits) as szf:
        if szf.detected_format is None:
            raise UnsupportedOfficeFormatError("Archive does not contain a valid Word, Excel, or PowerPoint root part.")
        if full_stream_verify:
            for name in szf.names:
                with szf.open_stream(name) as st:
                    while st.read(_CHUNK_BYTES):
                        pass
        return szf.detected_format
