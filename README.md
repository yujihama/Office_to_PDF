# OfficeLite-PDF

**Word・Excel・PowerPoint（`.docx` / `.xlsx` / `.pptx`）を PDF に変換する、LibreOffice の代わりになる軽量ツールです。**

- LibreOffice のインストールも起動も不要。1 個の実行ファイル（または Python パッケージ）だけで動きます。
- 変換の中核は Rust 製。CPU をほとんど使わず、1 ファイル数ミリ秒〜数十ミリ秒で終わります。
- 使っている部品はすべて **MIT または Apache-2.0** で利用でき、商用利用の妨げになるライセンス（GPL / LGPL など）は含みません。

> v0.1（Python 製）からの変更点と、作り直した理由は「[v0.1 から何が変わったか](#v01-から何が変わったか)」にまとめています。

---

## どれくらい速いのか（実測）

同じマシン（{{MACHINE}}）で、**毎回プロセスを新しく起動して 1 ファイルを変換する**という、LibreOffice の一般的な使われ方と同じ条件で測った結果です。
「CPU 時間」は実際に CPU を使った時間の合計で、サーバー費用や同居する他の処理への影響に直結する数字です。

{{BENCH_TABLE}}

再現方法：

```bash
cargo build --release
python benchmarks/benchmark_vs_libreoffice.py
```

### なぜ速いのか（仕組みを一言ずつ）

| 工夫 | 内容 |
| :-- | :-- |
| 起動が軽い | オフィスソフト一式を立ち上げる代わりに、必要なファイルだけを読んですぐ変換を始めます。 |
| 画像を作り直さない | JPEG はそのまま、PNG も圧縮されたまま PDF に入れます。画像を一度広げて圧縮し直す処理（CPU を最も使う部分）を避けています。 |
| 文字の配置計算は 1 回だけ | 1 文字ごとの幅を表引きで求め、折り返し計算の結果をそのまま描画に使います。 |
| フォント一覧を覚えておく | どのフォントがあるかの調査結果を保存し、2 回目以降の起動では読み直しません。 |
| 1 プロセスで全 CPU コアを使える | 複数ファイルは 1 つのプロセスの中で並行して変換します。ファイルごとに重いプロセスを増やす必要がありません。 |

---

## 使い方

### 1. コマンドとして使う

```bash
# ビルド（Rust が必要。出来上がるのは target/release/officelite-pdf の 1 ファイル）
cargo build --release

# 1 ファイルを変換（出力先を省略すると同じ場所に .pdf を作ります）
./target/release/officelite-pdf report.docx -o report.pdf

# フォルダの中身をまとめて変換（サブフォルダも対象。CPU コア数ぶん並行で処理）
./target/release/officelite-pdf ./input_docs -o ./pdf_outputs

# 結果を JSON で受け取る（他のプログラムから呼ぶとき用）
./target/release/officelite-pdf ./input_docs -o ./pdf_outputs --json
```

主なオプション：

| オプション | 意味 |
| :-- | :-- |
| `-o, --output` | 出力先（1 ファイルなら PDF のパス、複数ならフォルダ） |
| `-w, --workers N` | 同時に変換するファイル数（既定：CPU コア数） |
| `--compress 0-9` | PDF の圧縮の強さ。小さいほど CPU を使わず、ファイルは大きくなります（既定 3） |
| `--gridlines on/off` | Excel の枠線（目盛線）を強制的に出す／消す（既定：ブックの印刷設定どおり） |
| `--fit-width` | 横に長い表を 1 ページの幅に縮めて収める |
| `--max-pages N` | 先頭 N ページだけ変換（プレビュー用途） |
| `--font-dir DIR` | フォントを探すフォルダを追加 |
| `--list-fonts` | 利用できるフォントの一覧を表示 |

### 2. Python から使う

```bash
pip install maturin
maturin build --release        # target/wheels/ にホイール（.whl）ができます
pip install target/wheels/officelite_pdf-*.whl
```

インストール後は、他の Python ライブラリを一切必要としません。

```python
from officelite_pdf import convert, convert_bytes, ConverterPool, ConversionOptions

# ファイルを変換
result = convert("presentation.pptx", "presentation.pdf")
print(result.pages, "ページ /", round(result.elapsed_ms, 1), "ms")

# メモリ上のデータを直接変換（一時ファイルを作りません）
pdf_bytes = convert_bytes(open("report.docx", "rb").read())

# たくさんのファイルを並行して変換（変換中は Python の制約を受けず、全コアを使います）
with ConverterPool() as pool:
    results = pool.convert_batch([
        ("deck_01.pptx", "out/deck_01.pdf"),
        ("budget.xlsx", "out/budget.pdf"),
    ], return_exceptions=True)   # 1 件失敗しても残りは続行

# 設定を変える
opts = ConversionOptions(compress_level=1, sheet_fit_width=True, max_pages=3)
pdf_bytes = convert_bytes(data, options=opts)
```

v0.1 の API（`convert` / `convert_bytes` / `convert_batch` / `ConverterPool` / `AsyncConverterPool` / `OfficeConverter` / `ConversionOptions`）はそのまま使えます。
`backend="cairo"` などの指定は受け付けますが、エンジンは 1 種類だけになったため意味は持ちません。

### 3. Web サーバーに組み込む

`examples/fastapi_service.py` に、アップロードされたファイルを PDF にして返す最小構成の例があります。
`server.py` は、ブラウザからファイルを選んで変換結果と所要時間を確認できる動作確認用の画面です。

```bash
pip install fastapi uvicorn python-multipart
python server.py --port 8080
```

---

## ライセンスについて

- 本ツール自体：**MIT ライセンス**（`LICENSE`）
- 実行ファイル・Python 拡張に組み込まれる部品：`THIRD_PARTY_LICENSES.md` に全件を記載。**すべて MIT または Apache-2.0 で利用可能**です。
- この一覧は手作業ではなく、次のコマンドで機械的に作成・検査しています（MIT / Apache-2.0 で使えない部品が 1 つでも混ざると失敗します）。

  ```bash
  python3 tools/license_audit.py --write THIRD_PARTY_LICENSES.md
  ```

v0.1 との違い：

| | v0.1 | v0.2 |
| :-- | :-- | :-- |
| PDF 作成 | Cairo（**LGPL** / MPL）または ReportLab（BSD） | 自前の PDF 書き出し（MIT） |
| Office ファイルの読み取り | python-docx / openpyxl / python-pptx / lxml（MIT・BSD） | 自前の読み取り処理（MIT）＋ MIT/Apache の XML 部品 |
| 画像処理 | Pillow（HPND） | 自前（MIT） |
| 実行時に必要な Python ライブラリ | 6 個 | **0 個** |

### 圧縮ライブラリ（libdeflate）について

既定では、圧縮・展開に libdeflate（C 言語製、MIT ライセンス）を使います。純粋な Rust 実装より約 2 倍速いためです。
ビルド時に C コンパイラが必要になるので、C コンパイラなしでビルドしたい場合は次のようにしてください（速度は少し落ちますが機能は同じです）。

```bash
cargo build --release --no-default-features
```

### フォントについて（重要）

PDF には、文書で使われている文字の形（フォント）を埋め込みます。埋め込むのは**変換するマシンに入っているフォント**です。
フォントそのもののライセンスは本ツールとは別物なので、PDF への埋め込みが許可されているフォントを用意してください。
Noto / IPA / Liberation / Carlito など、主要な無償フォントは埋め込み可能です。

文書が指定するフォント（例：ＭＳ ゴシック、游明朝、Calibri）がマシンに無い場合は、自動的に近いフォントで代用します。

| 文書側のフォント | 代わりに使うフォント（上から順に探します） |
| :-- | :-- |
| ＭＳ ゴシック / メイリオ / 游ゴシック など | Noto Sans CJK JP → IPAex ゴシック → IPA ゴシック など |
| ＭＳ 明朝 / 游明朝 など | Noto Serif CJK JP → IPAex 明朝 → IPA 明朝 など |
| Calibri | Carlito（文字幅が同じ）→ Liberation Sans |
| Cambria | Caladea（文字幅が同じ）→ Liberation Serif |
| Arial / Times New Roman / Courier New | Liberation Sans / Serif / Mono（文字幅が同じ） |

見た目を元の文書に近づけたい場合は、同じフォントか、文字幅が同じ代替フォントを入れておくのが最も効果的です
（Debian / Ubuntu の例：`apt install fonts-noto-cjk fonts-liberation fonts-crosextra-carlito fonts-crosextra-caladea`）。

---

## 対応している内容と、していない内容

{{SUPPORT_MATRIX}}

共通の制限：

- 旧形式（`.doc` / `.xls` / `.ppt`）と、パスワード付きファイルは変換できません（エラーとしてお知らせします）。
- マクロは実行しません。
- EMF / WMF 形式の図は描けないため、同じ位置に灰色の枠を表示します。
- アラビア語・タイ語など、文字の形が前後関係で変わる言語の組版には対応していません。縦書きにも対応していません。
- Word のページ区切り位置は、Word / LibreOffice と数行ずれることがあります（行の折り返しはフォントに依存するため）。

**壊れたファイルを渡してもプロセスは落ちません。** 必ず「PDF を返す」か「分かりやすいエラーを返す」のどちらかになります（自動テストで、わざと壊したファイル 180 通りを確認しています）。

---

## v0.1 から何が変わったか

v0.1 の説明には「LibreOffice の 27 倍速い」とありましたが、これは **1〜2 ページの小さなファイルを、起動済みの状態で**測った数字でした。
実務で扱う大きさのファイルで、プロセスの起動も含めて測り直したところ、次のとおり **v0.1 は LibreOffice より遅い**ことが分かりました。

{{V01_TABLE}}

原因は Python で 1 セル・1 文字ずつ処理していたことと、画像を毎回作り直していたことです。小手先の調整では解決しないため、変換の中核を Rust で作り直しました。

| | v0.1 | v0.2 |
| :-- | :-- | :-- |
| 変換の中核 | Python | Rust（Python からも同じものを呼び出し） |
| 日本語フォント | ReportLab 側は PDF に埋め込まず、見る側の環境まかせ | 必ず埋め込み（どの環境でも同じ見た目・文字の検索やコピーも可能） |
| 画像 | すべて PNG に作り直し | JPEG / PNG は元のデータのまま埋め込み |
| 並行処理 | Python の制約で実質 1 コア | 1 プロセスで全コア |
| Excel | 独自の見出し帯や枠線を追加、横長なら勝手に横向き | ブックの印刷設定（用紙・余白・倍率・印刷範囲）に従う |
| Word | 見出しの大きさや色は決め打ち | 文書のスタイル定義に従う |
| 壊れたファイル | 例外の種類がまちまち | 必ず決まった 2 種類のエラーのどちらか |

---

## 中身の構成

```
crates/officelite-core/   変換エンジン本体（Rust）
  src/zip.rs              Office ファイル（ZIP）の読み取り
  src/docx/ xlsx/ pptx/   Word / Excel / PowerPoint それぞれの解釈
  src/numfmt.rs           Excel の表示形式（#,##0 や yyyy/mm/dd など）
  src/formula.rs          Excel の数式の計算（計算結果が保存されていないブック用）
  src/fonts.rs            フォント探し・代用フォントの決定
  src/text.rs             文字の配置（折り返し・禁則処理・揃え）
  src/image.rs            画像の埋め込み
  src/chart.rs            グラフの描画
  src/pdf.rs              PDF の書き出し
crates/officelite-cli/    コマンド（officelite-pdf）
crates/officelite-py/     Python 用の接続部分
src/officelite_pdf/       Python パッケージ（API・並行処理・コマンド）
tests/                    自動テスト
benchmarks/               LibreOffice との比較計測
tools/license_audit.py    ライセンスの自動検査
```

## テスト

```bash
cargo test --release -p officelite-core      # エンジン単体のテスト
maturin develop --release                     # Python から使える状態にする
python -m pytest tests                        # 変換結果・API・コマンドのテスト
```
