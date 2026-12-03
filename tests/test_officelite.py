"""End-to-end tests of the `officelite_pdf` package (native engine through the Python API and CLIs).

Run with `python -m pytest tests` or `python -m unittest discover -s tests`.
"""

from __future__ import annotations

import asyncio
from contextlib import redirect_stdout
import io
from io import BytesIO
import json
import os
from pathlib import Path
import random
import re
import subprocess
import sys
import tempfile
import threading
import unittest
import zipfile

from docx import Document
from docx.shared import Inches as DocxInches
import openpyxl
from PIL import Image
from pptx import Presentation
from pptx.util import Inches as PptxInches
from pypdf import PdfReader

REPO_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT))

from officelite_pdf import (  # noqa: E402
    AsyncConverterPool,
    ConversionError,
    ConversionOptions,
    ConverterPool,
    OfficeConverter,
    UnsupportedOfficeFormatError,
    available_font_families,
    convert,
    convert_batch,
    convert_bytes,
    describe_sheets,
    detect_office_format,
)
from officelite_pdf.cli import main as cli_main  # noqa: E402
from tests.sample_docs import build_sample_docx, build_sample_pptx, build_sample_xlsx  # noqa: E402,F401

NATIVE_BIN = REPO_ROOT / "target" / "release" / "officelite-pdf"


def pdf_text(pdf: bytes | Path) -> str:
    """All text of a PDF with whitespace removed (layout-independent comparison)."""
    reader = PdfReader(BytesIO(pdf) if isinstance(pdf, bytes) else str(pdf))
    return re.sub(r"\s+", "", "".join(page.extract_text() or "" for page in reader.pages))


def _bidi_element():
    from docx.oxml import OxmlElement

    return OxmlElement("w:bidi")


def make_jpeg(width: int = 320, height: int = 200) -> bytes:
    img = Image.new("RGB", (width, height))
    px = img.load()
    for y in range(height):
        for x in range(width):
            px[x, y] = (x * 255 // width, y * 255 // height, (x + y) % 256)
    buf = BytesIO()
    img.save(buf, format="JPEG", quality=80)
    return buf.getvalue()


class OfficeLiteTestSuite(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmpdir = tempfile.TemporaryDirectory()
        cls.root = Path(cls.tmpdir.name)
        cls.docx_path = cls.root / "sample.docx"
        cls.xlsx_path = cls.root / "sample.xlsx"
        cls.pptx_path = cls.root / "sample.pptx"
        build_sample_docx(cls.docx_path)
        build_sample_xlsx(cls.xlsx_path)
        build_sample_pptx(cls.pptx_path)

    @classmethod
    def tearDownClass(cls) -> None:
        cls.tmpdir.cleanup()

    # ------------------------------------------------------------------ basic conversion

    def test_each_format_converts_to_a_valid_pdf(self) -> None:
        for src, fmt, min_pages in ((self.docx_path, "docx", 1), (self.xlsx_path, "xlsx", 1), (self.pptx_path, "pptx", 2)):
            out_pdf = self.root / f"{src.stem}_{fmt}.pdf"
            res = convert(src, out_pdf)
            self.assertEqual(res.format, fmt)
            self.assertEqual(res.backend_used, "native")
            self.assertGreaterEqual(res.pages, min_pages)
            self.assertEqual(out_pdf.stat().st_size, res.pdf_size_bytes)
            reader = PdfReader(str(out_pdf))
            self.assertEqual(len(reader.pages), res.pages)
            # No temporary files are left behind next to the output.
            self.assertEqual([p.name for p in self.root.glob("*.tmp*")], [])

    def test_default_output_path_is_next_to_the_input(self) -> None:
        src = self.root / "copy_for_default.docx"
        src.write_bytes(self.docx_path.read_bytes())
        res = convert(src)
        self.assertEqual(Path(res.output_path), src.with_suffix(".pdf"))
        self.assertTrue(src.with_suffix(".pdf").exists())

    def test_text_content_is_preserved_and_searchable(self) -> None:
        docx_text = pdf_text(convert_bytes(self.docx_path.read_bytes()))
        for needle in ("生成AIエージェント統制", "アーキテクチャ上の主要メリット", "LibreOffice(--headless)", "プロファイル競合", "1,663MiB"):
            self.assertIn(needle, docx_text)

        pptx_text = pdf_text(convert_bytes(self.pptx_path.read_bytes()))
        for needle in ("OfficeLite-PDFアーキテクチャ概要", "メモリ削減率(8並行)", "-93%", "インプロセス直接変換", "8Workers"):
            self.assertIn(needle, pptx_text)

    def test_spreadsheet_formulas_and_number_formats(self) -> None:
        # The sample workbook is written by openpyxl and therefore has NO cached formula results:
        # the engine has to evaluate SUM / IF / arithmetic itself and apply the number formats.
        text = pdf_text(convert_bytes(self.xlsx_path.read_bytes()))
        for needle in ("部門別クラウド・AI基盤コスト管理表", "内部監査AI推進室", "¥24,000,000", "70.0%", "88.0%", "¥7,200,000", "要注意", "適正", "¥119,000,000", "¥90,500,000", "76.1%", "計画内"):
            self.assertIn(needle, text)

    def test_fonts_are_embedded_subsets(self) -> None:
        for src in (self.docx_path, self.xlsx_path, self.pptx_path):
            reader = PdfReader(BytesIO(convert_bytes(src.read_bytes())))
            fonts = {}
            for page in reader.pages:
                res = page["/Resources"]
                for name, ref in (res.get("/Font") or {}).items():
                    fonts[name] = ref.get_object()
            self.assertTrue(fonts, f"{src.name}: no fonts found")
            for name, font in fonts.items():
                desc = font["/DescendantFonts"][0].get_object()["/FontDescriptor"].get_object()
                self.assertTrue("/FontFile2" in desc or "/FontFile3" in desc, f"{src.name}: font {name} is not embedded")
                self.assertRegex(str(font["/BaseFont"]), r"^/[A-Z]{6}\+", "embedded fonts must be subsets")
                self.assertIn("/ToUnicode", font)

    def test_slides_keep_their_exact_size(self) -> None:
        reader = PdfReader(BytesIO(convert_bytes(self.pptx_path.read_bytes())))
        self.assertEqual(len(reader.pages), 2)
        for page in reader.pages:
            self.assertAlmostEqual(float(page.mediabox.width), 13.333 * 72, delta=0.5)
            self.assertAlmostEqual(float(page.mediabox.height), 7.5 * 72, delta=0.5)

    def test_output_is_deterministic(self) -> None:
        for src in (self.docx_path, self.xlsx_path, self.pptx_path):
            raw = src.read_bytes()
            self.assertEqual(convert_bytes(raw), convert_bytes(raw), f"{src.name}: output differs between runs")

    # ------------------------------------------------------------------ inputs

    def test_in_memory_inputs_without_file_name(self) -> None:
        raw = self.xlsx_path.read_bytes()
        for data in (raw, bytearray(raw), memoryview(raw), BytesIO(raw)):
            pdf = convert_bytes(data)
            self.assertTrue(pdf.startswith(b"%PDF-"))
            self.assertGreaterEqual(len(PdfReader(BytesIO(pdf)).pages), 1)

    def test_format_is_detected_from_content_not_from_the_name(self) -> None:
        self.assertEqual(detect_office_format(self.docx_path), "docx")
        self.assertEqual(detect_office_format(self.xlsx_path.read_bytes()), "xlsx")
        # A PowerPoint file with a misleading name is still converted as a presentation.
        res = OfficeConverter().convert_bytes(self.pptx_path.read_bytes(), filename_hint="wrong_extension.docx")
        self.assertEqual(res.format, "pptx")
        self.assertEqual(res.pages, 2)

    def test_invalid_inputs_raise_clear_errors(self) -> None:
        with self.assertRaises(UnsupportedOfficeFormatError):
            convert_bytes(b"not a zip file", filename_hint="broken.bin")
        with self.assertRaises(UnsupportedOfficeFormatError):
            convert_bytes(b"")
        with self.assertRaises(UnsupportedOfficeFormatError):
            # OLE2 header = legacy .doc/.xls/.ppt or an encrypted file
            convert_bytes(bytes.fromhex("D0CF11E0A1B11AE1") + b"\0" * 600, filename_hint="old.doc")
        # A ZIP that is not an Office document.
        buf = BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("hello.txt", "hi")
        with self.assertRaises(UnsupportedOfficeFormatError):
            convert_bytes(buf.getvalue())
        with self.assertRaises(OSError):
            convert(self.root / "does_not_exist.docx", self.root / "x.pdf")
        self.assertFalse((self.root / "x.pdf").exists())

    def test_damaged_documents_never_crash(self) -> None:
        """Truncated / bit-flipped files must give a PDF or one of our exceptions - nothing else."""
        rnd = random.Random(1234)
        for src in (self.docx_path, self.xlsx_path, self.pptx_path):
            raw = src.read_bytes()
            for i in range(60):
                data = bytearray(raw)
                if i % 3 == 0:
                    data = data[: rnd.randrange(1, len(data))]
                else:
                    for _ in range(rnd.randrange(1, 40)):
                        data[rnd.randrange(len(data))] = rnd.randrange(256)
                try:
                    pdf = convert_bytes(bytes(data), filename_hint=src.name)
                    self.assertTrue(pdf.startswith(b"%PDF-"))
                except (UnsupportedOfficeFormatError, ConversionError):
                    pass

    # ------------------------------------------------------------------ languages

    def test_multilingual_document(self) -> None:
        families = " ".join(available_font_families())
        needed = {"arabic": "مرحبا", "hebrew": "שלום", "cjk": "中文报告", "dejavu": "Привет"}
        doc = Document()
        doc.add_paragraph("English text and Привет мир.")
        p = doc.add_paragraph("مرحبا يا عالم")
        p._p.get_or_add_pPr().append(_bidi_element())
        doc.add_paragraph("שלום עולם")
        doc.add_paragraph("这是中文报告。")
        buf = BytesIO()
        doc.save(buf)
        pdf = convert_bytes(buf.getvalue())
        text = pdf_text(pdf)
        for family, word in needed.items():
            if family in families:
                self.assertIn(word.replace(" ", ""), text, f"{word!r} missing (fonts: {family})")
        reader = PdfReader(BytesIO(pdf))
        embedded = " ".join(str(f["/BaseFont"]) for f in (ref.get_object() for ref in reader.pages[0]["/Resources"]["/Font"].values()))
        if "noto sans arabic" in families:
            self.assertIn("Arabic", embedded)
        if "noto sans cjk sc" in families:
            # Han-only text without kana is Chinese: the Simplified Chinese glyph style is used.
            self.assertIn("CJKsc", embedded)

    def test_language_option_selects_glyph_style(self) -> None:
        if "noto sans cjk sc" not in " ".join(available_font_families()):
            self.skipTest("Noto CJK fonts not installed")
        doc = Document()
        doc.add_paragraph("骨直角")
        buf = BytesIO()
        doc.save(buf)
        def fonts_for(lang):
            pdf = convert_bytes(buf.getvalue(), options=ConversionOptions(language=lang))
            reader = PdfReader(BytesIO(pdf))
            return " ".join(str(f.get_object()["/BaseFont"]) for f in reader.pages[0]["/Resources"]["/Font"].values())
        self.assertIn("CJKjp", fonts_for("ja-JP"))
        self.assertIn("CJKsc", fonts_for("zh-CN"))
        self.assertIn("CJKtc", fonts_for("zh-TW"))
        self.assertIn("CJKkr", fonts_for("ko"))

    # ------------------------------------------------------------------ image output

    def test_png_and_jpeg_output(self) -> None:
        from officelite_pdf import convert_to_images

        out_base = self.root / "img_out" / "deck"
        paths = convert_to_images(self.pptx_path, out_base, dpi=72)
        self.assertEqual([Path(p).name for p in paths], ["deck-1.png", "deck-2.png"])
        with Image.open(paths[0]) as im:
            self.assertEqual(im.format, "PNG")
            # 13.333 x 7.5 inch slide at 72 dpi
            self.assertEqual(im.size, (960, 540))
        jpgs = convert_to_images(self.docx_path.read_bytes(), image_format="jpeg", dpi=50)
        self.assertEqual(len(jpgs), 1)
        with Image.open(BytesIO(jpgs[0])) as im:
            self.assertEqual(im.format, "JPEG")
            self.assertEqual(im.size, (round(8.5 * 50), round(11 * 50)))

    def test_image_output_matches_pdf_rendering(self) -> None:
        import pypdfium2 as pdfium
        from PIL import ImageChops, ImageStat

        for src in (self.docx_path, self.xlsx_path, self.pptx_path):
            raw = src.read_bytes()
            pdf = pdfium.PdfDocument(convert_bytes(raw))
            images = convert_bytes(raw, options=ConversionOptions(output_format="png", dpi=60))
            self.assertIsInstance(images, list)
            self.assertEqual(len(images), len(pdf))
            for i, png in enumerate(images):
                ours = Image.open(BytesIO(png)).convert("RGB")
                ref = pdf[i].render(scale=60 / 72).to_pil().convert("RGB").resize(ours.size)
                diff = sum(ImageStat.Stat(ImageChops.difference(ours, ref)).mean) / 3
                self.assertLess(diff, 6.0, f"{src.name} page {i + 1} differs from the PDF rendering ({diff:.2f})")

    def test_image_output_errors_leave_no_files(self) -> None:
        bad = self.root / "bad_img.docx"
        bad.write_bytes(b"garbage")
        out_dir = self.root / "img_bad"
        with self.assertRaises(UnsupportedOfficeFormatError):
            OfficeConverter(ConversionOptions(output_format="png")).convert_file(bad, out_dir / "x")
        self.assertFalse(out_dir.exists() and any(out_dir.iterdir()))
        with self.assertRaises(ValueError):
            ConversionOptions(output_format="gif")

    # ------------------------------------------------------------------ images

    def test_jpeg_images_are_embedded_without_reencoding(self) -> None:
        jpeg = make_jpeg()
        doc = Document()
        doc.add_paragraph("photo below")
        doc.add_picture(BytesIO(jpeg), width=DocxInches(3))
        buf = BytesIO()
        doc.save(buf)
        pdf = convert_bytes(buf.getvalue())
        self.assertIn(jpeg, pdf, "the original JPEG stream must appear byte-for-byte in the PDF")
        self.assertIn(b"/DCTDecode", pdf)

    def test_repeated_image_is_stored_once(self) -> None:
        jpeg = make_jpeg(200, 120)
        prs = Presentation()
        for _ in range(5):
            slide = prs.slides.add_slide(prs.slide_layouts[6])
            slide.shapes.add_picture(BytesIO(jpeg), PptxInches(1), PptxInches(1), width=PptxInches(3))
        buf = BytesIO()
        prs.save(buf)
        pdf = convert_bytes(buf.getvalue())
        self.assertEqual(len(PdfReader(BytesIO(pdf)).pages), 5)
        self.assertEqual(pdf.count(jpeg), 1, "a logo used on every slide must be embedded only once")

    # ------------------------------------------------------------------ options

    def test_max_pages_limits_the_output(self) -> None:
        opts = ConversionOptions(max_pages=1)
        pdf = convert_bytes(self.pptx_path.read_bytes(), options=opts)
        self.assertEqual(len(PdfReader(BytesIO(pdf)).pages), 1)

    def test_compress_level_trades_size_for_cpu(self) -> None:
        raw = self.docx_path.read_bytes()
        stored = convert_bytes(raw, options=ConversionOptions(compress_level=0))
        packed = convert_bytes(raw, options=ConversionOptions(compress_level=9))
        self.assertLess(len(packed), len(stored))
        self.assertEqual(pdf_text(stored), pdf_text(packed))

    def test_sheet_fit_width_reduces_page_count_of_wide_sheets(self) -> None:
        wb = openpyxl.Workbook()
        ws = wb.active
        for r in range(1, 6):
            for c in range(1, 31):
                ws.cell(row=r, column=c, value=f"R{r}C{c}")
        buf = BytesIO()
        wb.save(buf)
        normal = len(PdfReader(BytesIO(convert_bytes(buf.getvalue()))).pages)
        fitted = len(PdfReader(BytesIO(convert_bytes(buf.getvalue(), options=ConversionOptions(sheet_fit_width=True)))).pages)
        self.assertGreater(normal, 1, "30 default-width columns do not fit on one A4 page")
        self.assertEqual(fitted, 1)

    def test_sheet_layouts(self) -> None:
        # A bold header and 12 sections of 25 rows separated by blank rows.
        wb = openpyxl.Workbook()
        ws = wb.active
        ws.append([f"Head{c}" for c in range(6)])
        for cell in ws[1]:
            cell.font = openpyxl.styles.Font(bold=True)
        r = 2
        for block in range(12):
            for i in range(25):
                for c in range(6):
                    ws.cell(row=r, column=c + 1, value=f"S{block + 1}-{i}-{c}")
                r += 1
            r += 1
        buf = BytesIO()
        wb.save(buf)
        raw = buf.getvalue()
        pages = lambda layout: PdfReader(BytesIO(convert_bytes(raw, options=ConversionOptions(sheet_layout=layout)))).pages
        auto = pages("auto")
        self.assertGreater(len(auto), 1, "too long for one readable page")
        for page in auto:
            text = page.extract_text()
            self.assertIn("Head0", text, "the header row is repeated on every page")
            # Pages end at the blank rows between sections, never inside one.
            last = [ln for ln in text.splitlines() if ln.strip()][-1]
            self.assertIn("-24-", last, f"page ends inside a section: {last!r}")
        self.assertEqual(len(pages("one-page")), 1)
        content = pages("content")
        self.assertEqual(len(content), 1)
        self.assertGreater(float(content[0].mediabox.height), 841.89, "content page is taller than A4")
        with self.assertRaises(ValueError):
            ConversionOptions(sheet_layout="nope")

    def test_sheet_options_and_description(self) -> None:
        wb = openpyxl.Workbook()
        ws = wb.active
        ws.title = "一覧"
        ws.append([f"Head{c}" for c in range(6)])
        for i in range(300):
            ws.append([f"R{i}-{c}" for c in range(6)])
        memo = wb.create_sheet("メモ")
        memo["A1"] = "internal"
        buf = BytesIO()
        wb.save(buf)
        raw = buf.getvalue()
        opts = ConversionOptions(sheet_options={"一覧": {"layout": "rows", "repeat_rows": "1:1"}, "メモ": {"skip": True}})
        sheets = describe_sheets(raw, options=opts)
        self.assertEqual([s["name"] for s in sheets], ["一覧", "メモ"])
        self.assertEqual(sheets[0]["pattern"], "rows")
        self.assertEqual(sheets[0]["repeat_rows"], "1:1")
        self.assertEqual(sheets[1]["pattern"], "skipped")
        ranges = [p["range"] for p in sheets[0]["pages"]]
        self.assertTrue(ranges[0].startswith("A1:F"), ranges)
        pdf = PdfReader(BytesIO(convert_bytes(raw, options=opts)))
        self.assertEqual(len(pdf.pages), len(ranges), "the description matches the output")
        self.assertNotIn("internal", "".join(p.extract_text() for p in pdf.pages))
        for page in pdf.pages:
            self.assertIn("Head0", page.extract_text())
        # Rule strings work too; mistakes are reported clearly.
        self.assertEqual(describe_sheets(raw, options=ConversionOptions(sheet_options=["#2:skip"]))[1]["pattern"], "skipped")
        with self.assertRaises(ValueError):
            ConversionOptions(sheet_options={"一覧": {"layout": "zigzag"}})
        with self.assertRaises(ValueError):
            ConversionOptions(sheet_options={"一覧": {"colour": "red"}})

    def test_font_listing(self) -> None:
        fams = available_font_families()
        self.assertIsInstance(fams, list)
        self.assertTrue(fams, "no fonts found on this machine")

    # ------------------------------------------------------------------ concurrency

    def test_thread_and_process_pools(self) -> None:
        jobs = [
            (self.docx_path, self.root / "pool_1.pdf"),
            (self.xlsx_path, self.root / "pool_2.pdf"),
            (self.pptx_path, self.root / "pool_3.pdf"),
            (self.pptx_path, self.root / "pool_4.pdf"),
        ]
        with ConverterPool(max_workers=4, mode="thread") as t_pool:
            res_t = t_pool.convert_batch(jobs)
        self.assertEqual([r.format for r in res_t], ["docx", "xlsx", "pptx", "pptx"])
        self.assertTrue(all(Path(r.output_path).stat().st_size == r.pdf_size_bytes for r in res_t))

        jobs_proc = [(src, self.root / f"proc_{i}.pdf") for i, (src, _) in enumerate(jobs)]
        with ConverterPool(max_workers=2, mode="process") as p_pool:
            res_p = p_pool.convert_batch(jobs_proc)
        self.assertEqual(len(res_p), 4)
        # Thread and process mode give byte-identical files.
        for (_, a), (_, b) in zip(jobs, jobs_proc):
            self.assertEqual(a.read_bytes(), b.read_bytes())

    def test_batch_reports_failures_per_file(self) -> None:
        bad = self.root / "bad.docx"
        bad.write_bytes(b"garbage")
        results = convert_batch([(self.docx_path, self.root / "ok.pdf"), (bad, self.root / "bad.pdf")], return_exceptions=True)
        self.assertEqual(results[0].format, "docx")
        self.assertIsInstance(results[1], UnsupportedOfficeFormatError)
        with self.assertRaises(UnsupportedOfficeFormatError):
            convert_batch([(bad, self.root / "bad.pdf")])

    def test_many_threads_give_identical_results(self) -> None:
        raw = {p.name: p.read_bytes() for p in (self.docx_path, self.xlsx_path, self.pptx_path)}
        expected = {name: convert_bytes(data) for name, data in raw.items()}
        errors: list = []

        def worker() -> None:
            try:
                for _ in range(5):
                    for name, data in raw.items():
                        if convert_bytes(data) != expected[name]:
                            errors.append(f"mismatch for {name}")
            except Exception as exc:  # noqa: BLE001
                errors.append(repr(exc))

        threads = [threading.Thread(target=worker) for _ in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertEqual(errors, [])

    def test_async_converter_pool(self) -> None:
        async def _run():
            apool = AsyncConverterPool(max_workers=3)
            try:
                res = await apool.convert_bytes(self.pptx_path.read_bytes(), filename_hint="deck.pptx")
                self.assertEqual(res.pages, 2)
                self.assertIsNotNone(res.pdf_bytes)
                many = await apool.convert_many([self.docx_path, self.xlsx_path], output_dir=self.root / "async_out")
                self.assertEqual([r.format for r in many], ["docx", "xlsx"])
            finally:
                apool.shutdown()

        asyncio.run(_run())

    # ------------------------------------------------------------------ command line

    def test_python_cli_batch_json(self) -> None:
        out_dir = self.root / "cli_out"
        text = io.StringIO()
        with redirect_stdout(text):
            rc = cli_main([str(self.docx_path), str(self.xlsx_path), "-o", str(out_dir), "-w", "2", "--json"])
        self.assertEqual(rc, 0)
        payload = json.loads(text.getvalue())
        self.assertEqual(payload["files"], 2)
        self.assertEqual(payload["failed"], 0)
        # sample.docx and sample.xlsx share a stem: the outputs must not overwrite each other.
        self.assertTrue((out_dir / "sample_docx.pdf").exists())
        self.assertTrue((out_dir / "sample_xlsx.pdf").exists())

    @unittest.skipUnless(NATIVE_BIN.exists(), "native binary not built (cargo build --release)")
    def test_native_cli(self) -> None:
        in_dir = self.root / "native_in"
        (in_dir / "sub").mkdir(parents=True)
        (in_dir / "a.docx").write_bytes(self.docx_path.read_bytes())
        (in_dir / "sub" / "b.pptx").write_bytes(self.pptx_path.read_bytes())
        (in_dir / "~$lock.docx").write_bytes(b"office lock file, must be ignored")
        (in_dir / "notes.txt").write_text("ignored")
        out_dir = self.root / "native_out"
        proc = subprocess.run([str(NATIVE_BIN), str(in_dir), "-o", str(out_dir), "--json"], capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        payload = json.loads(proc.stdout)
        self.assertEqual(payload["files"], 2)
        self.assertEqual(len(PdfReader(str(out_dir / "a.pdf")).pages), payload["results"][0]["pages"])
        self.assertEqual(len(PdfReader(str(out_dir / "sub" / "b.pdf")).pages), 2)
        # The standalone binary and the Python package share one engine: same bytes.
        self.assertEqual((out_dir / "a.pdf").read_bytes(), convert_bytes(self.docx_path.read_bytes()))

        bad = self.root / "bad_native.docx"
        bad.write_bytes(b"garbage")
        proc = subprocess.run([str(NATIVE_BIN), str(bad), "-o", str(self.root / "bad_native.pdf")], capture_output=True, text=True)
        self.assertEqual(proc.returncode, 1)
        self.assertIn("FAIL", proc.stderr)
        self.assertFalse((self.root / "bad_native.pdf").exists())


if __name__ == "__main__":
    unittest.main()
