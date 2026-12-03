"""Generate the benchmark corpus: the three small sample documents plus realistic large ones.

Usage: python benchmarks/make_corpus.py <output-dir>
Needs the development dependencies (python-docx, openpyxl, python-pptx, Pillow).
"""
import sys, random
from io import BytesIO
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from tests.sample_docs import build_sample_docx, build_sample_pptx, build_sample_xlsx
from docx import Document
from docx.shared import Inches, Pt, RGBColor
import openpyxl
from openpyxl.styles import Alignment, Border, Font, PatternFill, Side
from PIL import Image, ImageDraw
from pptx import Presentation
from pptx.chart.data import CategoryChartData
from pptx.enum.chart import XL_CHART_TYPE
from pptx.enum.shapes import MSO_SHAPE
from pptx.util import Inches as PI, Pt as PP
from pptx.dml.color import RGBColor as PRGB

random.seed(7)
out = Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)
build_sample_docx(out / "small.docx"); build_sample_xlsx(out / "small.xlsx"); build_sample_pptx(out / "small.pptx")

JA = ["本システムは、文書変換処理の負荷を大幅に削減することを目的として設計されています。",
      "監査対象期間における統制の整備状況および運用状況について、以下のとおり評価を実施しました。",
      "Performance and CPU load were measured under identical conditions (4 vCPU, 16 GB RAM).",
      "括弧「テスト」や句読点、長い英単語 internationalization を含む文章の折り返しを確認します。",
      "リスク評価の結果、重要な不備は検出されませんでしたが、軽微な改善事項が３件認められました。"]

def photo(w, h, seed, fmt):
    rnd = random.Random(seed)
    im = Image.new("RGB", (w, h))
    px = im.load()
    for y in range(h):
        for x in range(w):
            px[x, y] = ((x * 255 // w + seed * 40) % 256, (y * 255 // h) % 256, ((x + y) * 3 + seed * 17) % 256)
    d = ImageDraw.Draw(im)
    for _ in range(40):
        x0, y0 = rnd.randrange(w), rnd.randrange(h)
        d.ellipse((x0, y0, x0 + rnd.randrange(20, 200), y0 + rnd.randrange(20, 200)), fill=tuple(rnd.randrange(256) for _ in range(3)))
    b = BytesIO(); im.save(b, format=fmt, quality=85); return b.getvalue()

jpgs = [photo(1600, 1000, i, "JPEG") for i in range(4)]
pngs = [photo(900, 600, i + 10, "PNG") for i in range(2)]

# ---- large docx
doc = Document()
doc.sections[0].header.paragraphs[0].text = "ベンチマーク用 大規模文書"
doc.sections[0].footer.paragraphs[0].text = "Benchmark corpus"
doc.add_heading("大規模Word文書 ベンチマーク", level=0)
for ch in range(1, 21):
    doc.add_heading(f"{ch}. 第{ch}章 評価結果の詳細", level=1)
    for s in range(1, 4):
        doc.add_heading(f"{ch}.{s} 小項目", level=2)
        for k in range(4):
            p = doc.add_paragraph()
            for j in range(4):
                r = p.add_run(random.choice(JA))
                if j == 1: r.bold = True
                if j == 2: r.font.color.rgb = RGBColor(0x1D, 0x4E, 0xD8)
                if j == 3: r.italic = True
        for b in range(3):
            doc.add_paragraph(random.choice(JA), style="List Bullet")
    t = doc.add_table(rows=9, cols=5)
    t.style = "Table Grid"
    for i, row in enumerate(t.rows):
        for j, c in enumerate(row.cells):
            c.text = f"見出し{j+1}" if i == 0 else (f"項目 {ch}-{i}" if j == 0 else f"{random.randrange(1000, 9999999):,}")
    if ch % 4 == 0:
        doc.add_picture(BytesIO(jpgs[ch % 4]), width=Inches(5.5))
    if ch % 5 == 0:
        doc.add_picture(BytesIO(pngs[ch % 2]), width=Inches(4.0))
doc.save(out / "large.docx")

# ---- large xlsx
wb = openpyxl.Workbook()
thin = Side(style="thin", color="94A3B8")
for si in range(4):
    ws = wb.active if si == 0 else wb.create_sheet()
    ws.title = f"明細{si+1}"
    heads = ["日付", "部門", "勘定科目", "摘要", "数量", "単価", "金額", "税額", "合計", "達成率", "担当", "備考"]
    for c, h in enumerate(heads, 1):
        cell = ws.cell(row=1, column=c, value=h)
        cell.font = Font(bold=True, color="FFFFFF"); cell.fill = PatternFill("solid", fgColor="1E3A8A")
        cell.alignment = Alignment(horizontal="center"); cell.border = Border(top=thin, bottom=thin, left=thin, right=thin)
    import datetime as dt
    for r in range(2, 1502):
        ws.cell(row=r, column=1, value=dt.date(2026, 1, 1) + dt.timedelta(days=r % 300)).number_format = "yyyy-mm-dd"
        ws.cell(row=r, column=2, value=random.choice(["営業部", "開発部", "管理部", "監査室"]))
        ws.cell(row=r, column=3, value=random.choice(["旅費交通費", "消耗品費", "外注費", "通信費"]))
        ws.cell(row=r, column=4, value=random.choice(JA)[:18])
        ws.cell(row=r, column=5, value=random.randrange(1, 200))
        ws.cell(row=r, column=6, value=random.randrange(100, 90000)).number_format = "#,##0"
        ws.cell(row=r, column=7, value=f"=E{r}*F{r}").number_format = "#,##0"
        ws.cell(row=r, column=8, value=f"=ROUND(G{r}*0.1,0)").number_format = "#,##0"
        ws.cell(row=r, column=9, value=f"=G{r}+H{r}").number_format = "¥#,##0"
        ws.cell(row=r, column=10, value=random.random()).number_format = "0.0%"
        ws.cell(row=r, column=11, value=random.choice(["佐藤", "鈴木", "高橋", "田中"]))
        ws.cell(row=r, column=12, value="要確認" if r % 17 == 0 else None)
        if r % 2 == 0:
            for c in range(1, 13):
                ws.cell(row=r, column=c).fill = PatternFill("solid", fgColor="F1F5F9")
        for c in range(1, 13):
            ws.cell(row=r, column=c).border = Border(top=thin, bottom=thin, left=thin, right=thin)
    ws.cell(row=1502, column=6, value="合計")
    ws.cell(row=1502, column=7, value="=SUM(G2:G1501)").number_format = "#,##0"
    for col, w in zip("ABCDEFGHIJKL", [12, 10, 14, 34, 8, 10, 13, 10, 14, 9, 8, 10]):
        ws.column_dimensions[col].width = w
wb.save(out / "large.xlsx")

# ---- large pptx
prs = Presentation()
prs.slide_width = PI(13.333); prs.slide_height = PI(7.5)
for i in range(40):
    s = prs.slides.add_slide(prs.slide_layouts[5])
    s.shapes.title.text = f"スライド {i+1}: 四半期レビュー"
    kind = i % 4
    if kind == 0:
        tb = s.shapes.add_textbox(PI(0.7), PI(1.6), PI(12), PI(5)); tf = tb.text_frame; tf.word_wrap = True
        for k in range(7):
            p = tf.add_paragraph() if k else tf.paragraphs[0]
            p.text = random.choice(JA); p.font.size = PP(20)
    elif kind == 1:
        s.shapes.add_picture(BytesIO(jpgs[i % 4]), PI(0.7), PI(1.6), width=PI(7.5))
        for k in range(3):
            sh = s.shapes.add_shape(MSO_SHAPE.ROUNDED_RECTANGLE, PI(8.6), PI(1.6 + k * 1.8), PI(4), PI(1.5))
            sh.fill.solid(); sh.fill.fore_color.rgb = PRGB(0x25, 0x63, 0xEB)
            sh.text_frame.text = random.choice(JA)[:24]
    elif kind == 2:
        cd = CategoryChartData(); cd.categories = ["Q1", "Q2", "Q3", "Q4"]
        cd.add_series("売上", [random.randrange(50, 200) for _ in range(4)]); cd.add_series("利益", [random.randrange(10, 80) for _ in range(4)])
        s.shapes.add_chart(XL_CHART_TYPE.COLUMN_CLUSTERED, PI(0.7), PI(1.6), PI(6), PI(5), cd)
        cd2 = CategoryChartData(); cd2.categories = ["A", "B", "C"]; cd2.add_series("構成比", [0.5, 0.3, 0.2])
        s.shapes.add_chart(XL_CHART_TYPE.PIE, PI(7), PI(1.6), PI(5.5), PI(5), cd2)
    else:
        t = s.shapes.add_table(8, 6, PI(0.7), PI(1.6), PI(12), PI(5)).table
        for r in range(8):
            for c in range(6):
                t.cell(r, c).text = f"列{c+1}" if r == 0 else (random.choice(JA)[:10] if c == 0 else f"{random.randrange(100, 99999):,}")
        s.shapes.add_picture(BytesIO(pngs[i % 2]), PI(10.5), PI(0.2), width=PI(2.2))
prs.save(out / "large.pptx")
print("ok")
