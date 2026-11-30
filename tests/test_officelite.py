"""Comprehensive test suite for `officelite_pdf`."""

from __future__ import annotations

import asyncio
from io import BytesIO
from pathlib import Path
import tempfile
import unittest

from docx import Document
from docx.shared import Inches as DocxInches, Pt as DocxPt, RGBColor as DocxRGB
import openpyxl
from openpyxl.styles import Alignment, Border, Font, PatternFill, Side
from PIL import Image, ImageDraw
from pptx import Presentation
from pptx.chart.data import CategoryChartData
from pptx.dml.color import RGBColor as PptxRGB
from pptx.enum.chart import XL_CHART_TYPE
from pptx.enum.shapes import MSO_SHAPE
from pptx.enum.text import PP_ALIGN
from pptx.util import Inches as PptxInches, Pt as PptxPt
from pypdf import PdfReader

from officelite_pdf import (
    AsyncConverterPool,
    ConversionOptions,
    ConverterPool,
    UnsupportedOfficeFormatError,
    convert,
    convert_bytes,
)
from officelite_pdf.cli import main as cli_main


def build_sample_docx(path: Path) -> None:
    doc = Document()
    sec = doc.sections[0]
    sec.header.paragraphs[0].text = "内部統制・AIガバナンス監査レポート (Confidential)"
    sec.footer.paragraphs[0].text = "OfficeLite-PDF Verification"

    doc.add_heading("生成AIエージェント統制および軽量PDF変換基盤の評価報告", level=0)
    p_intro = doc.add_paragraph()
    r1 = p_intro.add_run("本ドキュメントは、")
    r2 = p_intro.add_run("LibreOfficeを起動せずにOpenXMLから直接PDFを生成する軽量ライブラリ")
    r2.bold = True
    r2.font.color.rgb = DocxRGB(0x1D, 0x4E, 0xD8)
    p_intro.add_run("のレイアウト品質・日本語禁則処理（句読点や括弧「テスト」の折り返し）・表組描画を検証するためのサンプルです。")

    doc.add_heading("1. アーキテクチャ上の主要メリット", level=1)
    for item in [
        "プロセス起動オーバーヘッドゼロ：soffice.bin や javaldx のコールドスタートを完全に排除。",
        "圧倒的な省メモリ性：単一プロセス内のスレッドプールでフォントキャッシュを共有し、並行変換時のRSS急増を抑制。",
        "日本語・CJKネイティブ対応：Noto Sans CJK JP サブセット埋め込みおよび禁則折り返しを標準実装。",
    ]:
        doc.add_paragraph(item, style="List Bullet")

    doc.add_heading("2. 方式別リソース比較サマリ", level=1)
    tbl = doc.add_table(rows=4, cols=4)
    headers = ["変換エンジン", "1ワーカーあたりメモリ", "8並行時の総メモリ目安", "プロファイル競合"]
    rows_data = [
        ["LibreOffice (--headless)", "216 MiB", "1,663 MiB", "あり（一時Dir分離が必要）"],
        ["OfficeLite-PDF (Cairo)", "131 MiB (共有)", "351 MiB", "なし（インプロセス）"],
        ["OfficeLite-PDF (ReportLab)", "76 MiB (共有)", "93.5 MiB", "なし（純Pythonホイール）"],
    ]
    for c_i, h_txt in enumerate(headers):
        tbl.cell(0, c_i).text = h_txt
    for r_i, r_vals in enumerate(rows_data, start=1):
        for c_i, val in enumerate(r_vals):
            tbl.cell(r_i, c_i).text = val

    # Add a small inline diagram PNG
    img = Image.new("RGB", (480, 110), (241, 245, 249))
    drw = ImageDraw.Draw(img)
    drw.rounded_rectangle((12, 14, 468, 96), radius=10, outline=(37, 99, 235), width=3, fill=(255, 255, 255))
    drw.rectangle((26, 30, 140, 80), fill=(37, 99, 235))
    drw.rectangle((180, 30, 300, 80), fill=(13, 148, 136))
    drw.rectangle((340, 30, 454, 80), fill=(15, 23, 42))
    img_buf = BytesIO()
    img.save(img_buf, format="PNG")
    img_buf.seek(0)
    doc.add_heading("3. ストリーミングパイプライン構成図", level=2)
    doc.add_picture(img_buf, width=DocxInches(4.5))

    doc.save(str(path))


def build_sample_xlsx(path: Path) -> None:
    wb = openpyxl.Workbook()
    ws = wb.active
    ws.title = "部門別予算実績サマリ"

    ws.merge_cells("A1:F1")
    ws["A1"] = "2026年度 第3四半期 部門別クラウド・AI基盤コスト管理表"
    ws["A1"].font = Font(size=14, bold=True, color="FFFFFF")
    ws["A1"].fill = PatternFill("solid", fgColor="0F172A")
    ws["A1"].alignment = Alignment(horizontal="center", vertical="center")
    ws.row_dimensions[1].height = 28

    headers = ["部門名", "年間予算 (円)", "Q3累計実績 (円)", "予算消化率", "残予算 (円)", "ステータス判定"]
    thin = Side(style="thin", color="CBD5E1")
    med_bottom = Side(style="medium", color="1E293B")

    for col_idx, h in enumerate(headers, start=1):
        cell = ws.cell(row=2, column=col_idx, value=h)
        cell.font = Font(size=10, bold=True, color="1E293B")
        cell.fill = PatternFill("solid", fgColor="E2E8F0")
        cell.alignment = Alignment(horizontal="center", vertical="center")
        cell.border = Border(top=thin, bottom=med_bottom, left=thin, right=thin)
    ws.row_dimensions[2].height = 22

    depts = [
        ("内部監査AI推進室", 24000000, 16800000),
        ("データ基盤エンジニアリング部", 45000000, 39600000),
        ("セキュリティ統制部", 18000000, 11700000),
        ("コーポレートIT部門", 32000000, 22400000),
    ]

    for idx, (d_name, budget, actual) in enumerate(depts, start=3):
        ws.cell(row=idx, column=1, value=d_name)
        c_b = ws.cell(row=idx, column=2, value=budget)
        c_a = ws.cell(row=idx, column=3, value=actual)
        c_rate = ws.cell(row=idx, column=4, value=f"=C{idx}/B{idx}")
        c_rem = ws.cell(row=idx, column=5, value=f"=B{idx}-C{idx}")
        c_st = ws.cell(row=idx, column=6, value=f'=IF(D{idx}>0.85,"要注意","適正")')

        c_b.number_format = "¥#,##0"
        c_a.number_format = "¥#,##0"
        c_rate.number_format = "0.0%"
        c_rem.number_format = "¥#,##0"
        c_st.alignment = Alignment(horizontal="center")
        for col_i in range(1, 7):
            ws.cell(row=idx, column=col_i).border = Border(top=thin, bottom=thin, left=thin, right=thin)
        ws.row_dimensions[idx].height = 20

    # Summary total row using uncached formulas!
    tot_r = 7
    ws.cell(row=tot_r, column=1, value="合計 / 平均").font = Font(bold=True)
    ws.cell(row=tot_r, column=2, value="=SUM(B3:B6)").number_format = "¥#,##0"
    ws.cell(row=tot_r, column=3, value="=SUM(C3:C6)").number_format = "¥#,##0"
    ws.cell(row=tot_r, column=4, value="=C7/B7").number_format = "0.0%"
    ws.cell(row=tot_r, column=5, value="=SUM(E3:E6)").number_format = "¥#,##0"
    ws.cell(row=tot_r, column=6, value='=IF(D7>0.85,"超過警戒","計画内")').alignment = Alignment(horizontal="center")

    double_bottom = Side(style="double", color="0F172A")
    for col_i in range(1, 7):
        cell = ws.cell(row=tot_r, column=col_i)
        cell.font = Font(size=10, bold=True, color="0F172A")
        cell.fill = PatternFill("solid", fgColor="F8FAFC")
        cell.border = Border(top=med_bottom, bottom=double_bottom, left=thin, right=thin)
    ws.row_dimensions[tot_r].height = 22

    widths = [28, 18, 18, 14, 18, 16]
    for i, w in enumerate(widths, start=1):
        ws.column_dimensions[openpyxl.utils.get_column_letter(i)].width = w

    wb.save(str(path))


def build_sample_pptx(path: Path) -> None:
    prs = Presentation()
    prs.slide_width = PptxInches(13.333)
    prs.slide_height = PptxInches(7.5)
    blank_layout = prs.slide_layouts[6]

    # Slide 1: Dark Executive Title Slide
    s1 = prs.slides.add_slide(blank_layout)
    bg1 = s1.background.fill
    bg1.solid()
    bg1.fore_color.rgb = PptxRGB(0x0F, 0x17, 0x2A)

    accent_bar = s1.shapes.add_shape(MSO_SHAPE.RECTANGLE, PptxInches(0.8), PptxInches(2.1), PptxInches(0.12), PptxInches(2.4))
    accent_bar.fill.solid()
    accent_bar.fill.fore_color.rgb = PptxRGB(0x38, 0xBD, 0xF8)
    accent_bar.line.fill.background()

    tb1 = s1.shapes.add_textbox(PptxInches(1.15), PptxInches(2.05), PptxInches(10.8), PptxInches(1.6))
    p1 = tb1.text_frame.paragraphs[0]
    p1.text = "OfficeLite-PDF アーキテクチャ概要"
    p1.font.size = PptxPt(36)
    p1.font.bold = True
    p1.font.color.rgb = PptxRGB(0xFF, 0xFF, 0xFF)

    p2 = tb1.text_frame.add_paragraph()
    p2.text = "LibreOffice不要・省メモリ・高並行処理を実現する次世代OpenXML→PDF変換エンジン"
    p2.font.size = PptxPt(18)
    p2.font.color.rgb = PptxRGB(0x94, 0xA3, 0xB8)
    p2.space_before = PptxPt(14)

    # Slide 2: KPI Cards + Native Bar Chart + Summary Table
    s2 = prs.slides.add_slide(blank_layout)
    hdr = s2.shapes.add_textbox(PptxInches(0.6), PptxInches(0.4), PptxInches(12.0), PptxInches(0.8))
    hp = hdr.text_frame.paragraphs[0]
    hp.text = "並行起動時のメモリ消費量を90%以上削減しつつ高速ベクター変換を実現"
    hp.font.size = PptxPt(22)
    hp.font.bold = True
    hp.font.color.rgb = PptxRGB(0x0F, 0x17, 0x2A)

    kpis = [
        ("メモリ削減率 (8並行)", "-93%", "LibreOffice 2.4GB → 約90MB", PptxRGB(0x25, 0x63, 0xEB)),
        ("平均変換レイテンシ", "35 ms", "コールドスタート待機ゼロ", PptxRGB(0x0D, 0x94, 0x88)),
        ("対応フォーマット", "3 形式", "DOCX / XLSX / PPTX ネイティブ", PptxRGB(0x7C, 0x3A, 0xED)),
    ]
    for idx, (label, metric, sub, col) in enumerate(kpis):
        left = PptxInches(0.6 + idx * 4.15)
        card = s2.shapes.add_shape(MSO_SHAPE.ROUNDED_RECTANGLE, left, PptxInches(1.35), PptxInches(3.85), PptxInches(1.65))
        card.fill.solid()
        card.fill.fore_color.rgb = PptxRGB(0xF8, 0xFA, 0xFC)
        card.line.color.rgb = PptxRGB(0xCB, 0xD5, 0xE1)

        tf = card.text_frame
        tf.word_wrap = True
        cp0 = tf.paragraphs[0]
        cp0.text = label
        cp0.alignment = PP_ALIGN.LEFT
        cp0.font.size = PptxPt(12)
        cp0.font.color.rgb = PptxRGB(0x47, 0x55, 0x69)

        cp1 = tf.add_paragraph()
        cp1.text = metric
        cp1.font.size = PptxPt(28)
        cp1.font.bold = True
        cp1.font.color.rgb = col

        cp2 = tf.add_paragraph()
        cp2.text = sub
        cp2.font.size = PptxPt(10.5)
        cp2.font.color.rgb = PptxRGB(0x64, 0x74, 0x8B)

    # Left: Native Column Chart
    c_data = CategoryChartData()
    c_data.categories = ["1 Worker", "4 Workers", "8 Workers"]
    c_data.add_series("LibreOffice (MB)", (310, 1180, 2320))
    c_data.add_series("OfficeLite-PDF (MB)", (78, 86, 94))
    chart_frame = s2.shapes.add_chart(
        XL_CHART_TYPE.COLUMN_CLUSTERED,
        PptxInches(0.6),
        PptxInches(3.35),
        PptxInches(6.1),
        PptxInches(3.6),
        c_data,
    )
    chart_frame.chart.has_title = True
    chart_frame.chart.chart_title.text_frame.text = "並行ワーカー数別の総メモリ使用量比較 (MB)"

    # Right: Comparison Table
    t_shape = s2.shapes.add_table(4, 3, PptxInches(7.0), PptxInches(3.35), PptxInches(5.7), PptxInches(3.2))
    tbl = t_shape.table
    t_rows = [
        ["評価項目", "LibreOffice", "OfficeLite-PDF"],
        ["起動方式", "外部C++プロセス起動", "インプロセス直接変換"],
        ["ロック競合", "プロファイル競合あり", "スレッドセーフ共有"],
        ["数式・図形", "フルスイート読込", "軽量評価＋ベクター描画"],
    ]
    for r_i, r_vals in enumerate(t_rows):
        for c_i, v in enumerate(r_vals):
            cell = tbl.cell(r_i, c_i)
            cell.text = v
            p = cell.text_frame.paragraphs[0]
            p.font.size = PptxPt(11)
            if r_i == 0:
                cell.fill.solid()
                cell.fill.fore_color.rgb = PptxRGB(0x1E, 0x29, 0x3B)
                p.font.bold = True
                p.font.color.rgb = PptxRGB(0xFF, 0xFF, 0xFF)

    prs.save(str(path))


class OfficeLiteTestSuite(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmpdir = tempfile.TemporaryDirectory()
        root = Path(cls.tmpdir.name)
        cls.docx_path = root / "sample.docx"
        cls.xlsx_path = root / "sample.xlsx"
        cls.pptx_path = root / "sample.pptx"
        build_sample_docx(cls.docx_path)
        build_sample_xlsx(cls.xlsx_path)
        build_sample_pptx(cls.pptx_path)

    @classmethod
    def tearDownClass(cls) -> None:
        cls.tmpdir.cleanup()

    def test_docx_xlsx_pptx_cairo_and_reportlab(self) -> None:
        for backend in ("cairo", "reportlab"):
            for src, min_pages in ((self.docx_path, 1), (self.xlsx_path, 1), (self.pptx_path, 2)):
                out_pdf = Path(self.tmpdir.name) / f"{src.stem}_{backend}.pdf"
                res = convert(src, out_pdf, backend=backend)
                self.assertEqual(res.backend_used, backend)
                self.assertGreaterEqual(res.pages, min_pages)
                self.assertTrue(out_pdf.exists())
                self.assertGreater(out_pdf.stat().st_size, 1500)
                reader = PdfReader(str(out_pdf))
                self.assertEqual(len(reader.pages), res.pages)

    def test_in_memory_bytes_conversion_without_extension(self) -> None:
        raw = self.xlsx_path.read_bytes()
        pdf_bytes = convert_bytes(raw)
        self.assertTrue(pdf_bytes.startswith(b"%PDF-"))
        reader = PdfReader(BytesIO(pdf_bytes))
        self.assertGreaterEqual(len(reader.pages), 1)

    def test_concurrent_thread_and_process_pools(self) -> None:
        jobs = [
            (self.docx_path, Path(self.tmpdir.name) / "pool_1.pdf"),
            (self.xlsx_path, Path(self.tmpdir.name) / "pool_2.pdf"),
            (self.pptx_path, Path(self.tmpdir.name) / "pool_3.pdf"),
            (self.pptx_path, Path(self.tmpdir.name) / "pool_4.pdf"),
        ]
        with ConverterPool(max_workers=4, mode="thread") as t_pool:
            res_t = t_pool.convert_batch(jobs)
            self.assertEqual(len(res_t), 4)
            self.assertTrue(all(r.pdf_size_bytes > 1500 for r in res_t))

        jobs_proc = [(src, Path(self.tmpdir.name) / f"proc_{i}.pdf") for i, (src, _) in enumerate(jobs)]
        with ConverterPool(max_workers=2, mode="process") as p_pool:
            res_p = p_pool.convert_batch(jobs_proc)
            self.assertEqual(len(res_p), 4)

    def test_async_converter_pool(self) -> None:
        async def _run():
            apool = AsyncConverterPool(max_workers=3)
            try:
                res = await apool.convert_bytes(self.pptx_path.read_bytes(), filename_hint="deck.pptx")
                self.assertEqual(res.pages, 2)
                self.assertIsNotNone(res.pdf_bytes)
            finally:
                apool.shutdown()

        asyncio.run(_run())

    def test_cli_batch_json(self) -> None:
        out_dir = Path(self.tmpdir.name) / "cli_out"
        rc = cli_main([str(self.docx_path), str(self.xlsx_path), "-o", str(out_dir), "-w", "2", "--json"])
        self.assertEqual(rc, 0)
        self.assertTrue((out_dir / "sample_docx.pdf").exists())
        self.assertTrue((out_dir / "sample_xlsx.pdf").exists())

    def test_invalid_file_raises(self) -> None:
        with self.assertRaises(UnsupportedOfficeFormatError):
            convert_bytes(b"not a zip file", filename_hint="broken.bin")


if __name__ == "__main__":
    unittest.main()
