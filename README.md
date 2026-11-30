# OfficeLite-PDF (`officelite-pdf`)

**LibreOffice（`soffice.bin --headless`）を起動せず、低メモリ・高速・高並行で Office ファイル（`.docx` / `.xlsx` / `.pptx`）をベクター PDF へ変換する軽量 Python ライブラリ & CLI**

## 開発背景・解決する課題

従来のサーバーサイド Office → PDF 変換では `libreoffice --headless --convert-to pdf` が広く使われていますが、実運用やバッチ・API サーバーでは以下の課題が発生します。

1. **メモリ消費が大きい**: 1 プロセスあたり約 215〜380 MiB の RSS を消費し、8 並行起動時には **約 1.6〜3.0 GiB** に達してコンテナの OOM Kill を招きやすい。
2. **コールドスタート負荷が高い**: 毎回 C++ オフィススイート全体と `javaldx` を初期化するため、1 ファイルあたり 1.1〜3.0 秒の起動オーバーヘッドが発生する。
3. **プロファイルロック競合**: `-env:UserInstallation` を一時ディレクトリに分離しないと並行実行時に終了コード 77 やハングアップを引き起こす。

`officelite-pdf` は **OpenXML（WordprocessingML / SpreadsheetML / PresentationML）の直接パース** と **ページ単位ストリーミング中間表現（`PageIR`）**、および **2 種類の超軽量ベクター PDF バックエンド（`Cairo` / `ReportLab`）** を組み合わせることで、サブプロセス起動ゼロ・インプロセスでの省メモリ並行変換を実現します。

## 実測ベンチマーク（LibreOffice Headless との比較）

同一 Linux VM 環境（Python 3.11、日本語フォント・表・図形・数式・グラフを含む `.docx` / `.xlsx` / `.pptx`）における実測値です（`benchmarks/benchmark_vs_libreoffice.py` で再現可能）。

### 1. 単一ファイル変換レイテンシ・メモリ使用量（RSS）

| 変換エンジン | DOCX 変換時間 | XLSX 変換時間 | PPTX (2p) 変換時間 | プロセス RSS | フォント方式 |
| :--- | ---: | ---: | ---: | ---: | :--- |
| **OfficeLite-PDF (`reportlab`)** | **38.3 ms** | **18.8 ms** | **18.8 ms** | **76.1 MiB** | PDF 標準 CIDFont (`HeiseiKakuGo-W5`) / 任意 TTF |
| **OfficeLite-PDF (`cairo`)** | **108.9 ms** | **36.9 ms** | **95.4 ms** | **131.2 MiB** | システム CJK フォント (`Noto Sans CJK JP` 等) 自動サブセット埋め込み |
| LibreOffice (`--headless`) | 1,204.7 ms | 1,128.5 ms | 1,249.3 ms | 216.0 MiB | フルオフィススイート読込 |

### 2. 8 ファイル同時並行変換（PPTX×3 + XLSX×3 + DOCX×2）

| 実行構成 | 総所要時間 (Wall Time) | スループット | 最大総メモリ (Peak Total RSS) | LibreOffice 比メモリ削減率 |
| :--- | ---: | ---: | ---: | ---: |
| **OfficeLite-PDF (`reportlab`, 8 threads)** | **193.4 ms** | **41.4 files/s** | **93.5 MiB** | **-94.4% 削減（約 27.2 倍高速）** |
| **OfficeLite-PDF (`cairo`, 8 threads)** | **750.2 ms** | **10.7 files/s** | **351.3 MiB** | **-78.9% 削減（約 7.0 倍高速）** |
| LibreOffice (`--headless`, 8 procs) | 5,270.3 ms | 1.5 files/s | 1,663.0 MiB | 基準 (100%) |

## アーキテクチャの特徴

- **OpenXML 直接パース & ページ単位ストリーミング (`PageIR`)**:
  - `.docx`: セクション余白、ヘッダー/フッター、見出し階層、インライン装飾、箇条書き・段落番号、セル結合・背景色付きテーブル（ページ跨ぎ時のヘッダー行自動反復）、埋め込み画像、日本語禁則処理に対応。
  - `.xlsx`: 表示シート自動抽出、**LibreOffice Calc 不要の軽量数式評価エンジン内蔵**（`SUM`, `AVERAGE`, `MIN`, `MAX`, `COUNT`, `COUNTA`, `IF`, `ROUND`, `ABS`, 四則演算に対応し、`openpyxl` 等で動的生成されたキャッシュ未計算ブックもそのまま描画可能）、セル結合、罫線（細線・太線・二重線・破線）、通貨・パーセント・日付書式、A4 自動横向き判定 & ページ幅フィット縮小に対応。
  - `.pptx`: スライドサイズ（16:9 / 4:3 等）、スライドマスター・レイアウト背景継承、DrawingML テーマカラー（`a:clrScheme`, `lumMod`, `lumOff`, `tint`）解決、角丸長方形・矢印・シェブロン・楕円・コネクタ線・グループ図形、Shrink-to-Fit テキスト枠、テーブル、トリミング画像、**ネイティブ棒グラフ・折れ線グラフ・円グラフのベクター描画**に対応。
- **用途に応じて選べる 2 つのバックエンド**:
  - `backend="cairo"`（`pycairo` 利用可能時の自動デフォルト）: Fontconfig 経由で `Noto Sans CJK JP` 等の `.ttc` / `.otf` / `.ttf` を自動検出しサブセット埋め込み。配布用 PDF の視覚忠実度を重視する場合に最適。
  - `backend="reportlab"`（システム C ライブラリ不要の純 Python ホイール）: 8 並行でも **100 MiB 未満**の超省メモリ動作。サーバーレス環境（AWS Lambda / Cloud Run の最小メモリ構成）や AI パイプラインの高速プレビュー・構造検証に最適。
- **並行制御・メモリ保護 (`ConverterPool` / `AsyncConverterPool`)**:
  - スレッドプールモード（`mode="thread"`）では単一プロセス内でフォントカタログを共有し、セマフォによる同時実行数制御と RSS 閾値超過時の自動 GC を実行。
  - プロセスプールモード（`mode="process"`）では `max_tasks_per_worker` による定期ワーカー再起動をサポート。

## インストール方法

```bash
# 基本インストール（純 Python ホイール構成・ReportLab バックエンド標準対応）
pip install .

# Cairo 高品位ベクターバックエンド（Noto Sans CJK JP 等の .ttc/.otf 埋め込み）を使う場合
pip install ".[cairo]"

# FastAPI マイクロサービスとして起動する場合
pip install ".[cairo,server]"
```

## 使い方

### 1. Python API（単一ファイル / インメモリ Bytes 変換）

```python
from officelite_pdf import convert, convert_bytes

# ファイルから PDF へ変換（バックエンド自動選択）
result = convert("presentation.pptx", "presentation.pdf")
print(f"Pages: {result.pages}, Time: {result.elapsed_ms:.1f}ms, RSS: {result.worker_rss_mb:.1f}MiB")

# 超省メモリ・最速モード（ReportLab CIDFont バックエンド指定）
convert("budget.xlsx", "budget.pdf", backend="reportlab")

# 一時ファイルを作らずメモリ上の bytes から直接 PDF bytes を取得
with open("report.docx", "rb") as f:
    pdf_bytes = convert_bytes(f.read(), filename_hint="report.docx")
```

### 2. 高並行バッチ変換 (`ConverterPool` / `AsyncConverterPool`)

```python
from officelite_pdf import ConverterPool, ConversionOptions

# 8 スレッド並行でも単一プロセスのフォントキャッシュを共有し省メモリで一括変換
opts = ConversionOptions(backend="auto", max_image_px=1600, gc_threshold_rss_mb=256.0)
with ConverterPool(max_workers=8, mode="thread", options=opts) as pool:
    results = pool.convert_batch([
        ("deck_01.pptx", "out/deck_01.pdf"),
        ("budget.xlsx", "out/budget.pdf"),
        ("audit.docx", "out/audit.pdf"),
    ])
```

### 3. CLI コマンド (`officelite-pdf`)

```bash
# 単一ファイル変換
officelite-pdf input.pptx -o output.pdf

# ディレクトリ内の全 Office ファイルを 8 スレッドで一括 PDF 化（JSON 統計出力）
officelite-pdf ./input_docs -o ./pdf_outputs -w 8 --backend reportlab --json
```

### 4. FastAPI マイクロサービス起動例

`examples/fastapi_service.py` に、アップロード上限・非同期セマフォによるバックプレッシャー制御・`/health` メモリ監視を備えた API サーバー実装を同梱しています。

```bash
uvicorn examples.fastapi_service:app --host 0.0.0.0 --port 8080 --workers 1
```

## ディレクトリ構成

- `src/officelite_pdf/ir.py` — フォーマット非依存・ページ単位ストリーミング中間表現 (`PageIR`)
- `src/officelite_pdf/ooxml_utils.py` — OpenXML テーマ色解決・単位変換・日本語禁則折り返し処理
- `src/officelite_pdf/formula_eval.py` — キャッシュ未計算 `.xlsx` 向けの軽量 Excel 数式評価エンジン
- `src/officelite_pdf/parsers/` — `docx_parser.py`, `xlsx_parser.py`, `pptx_parser.py`
- `src/officelite_pdf/backends/` — `cairo_backend.py` (`pycairo`), `reportlab_backend.py` (`reportlab`)
- `src/officelite_pdf/pool.py` — `OfficeConverter`, `ConverterPool`, `AsyncConverterPool`
- `src/officelite_pdf/cli.py` — `officelite-pdf` コマンドラインツール
- `examples/fastapi_service.py` — FastAPI 変換サーバー実装例
- `tests/test_officelite.py` — 自動テストスイート（`python3 -m unittest discover -s tests -v`）
- `benchmarks/benchmark_vs_libreoffice.py` — LibreOffice Headless とのメモリ・速度比較ベンチマーク

## 制限事項・設計上のトレードオフ

- 対応形式は OpenXML 形式（`.docx`, `.xlsx`, `.pptx` 等）です。旧バイナリ形式（`.doc`, `.xls`, `.ppt`）やマクロ実行、複雑な SmartArt・3D エフェクト・縦書き組版は対象外としています。
- Word 文書のページ割りは本エンジンの行折り返し計算に基づくため、Word / LibreOffice の厳密な組版エンジンとは改ページ位置が数行前後する場合があります（スライド単位の `.pptx` やシート単位の `.xlsx` はページ境界を維持します）。
