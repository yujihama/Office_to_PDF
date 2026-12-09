# OfficeLite-PDF

**Word・Excel・PowerPoint（`.docx` / `.xlsx` / `.pptx`）を PDF に変換する、LibreOffice の代わりになる軽量ツールです。PDF の代わりに、ページごとの画像（PNG / JPEG）として出力することもできます。**

- LibreOffice のインストールも起動も不要。1 個の実行ファイル（または Python パッケージ）だけで動きます。
- 変換の中核は Rust 製。CPU をほとんど使わず、1 ファイル数ミリ秒〜数十ミリ秒で終わります。
- **日本語だけでなく、世界の主要な言語に対応**しています（英語・欧州各語・ロシア語・ギリシャ語・ベトナム語・中国語（簡体/繁体）・韓国語・アラビア語・ペルシャ語・ヘブライ語・ヒンディー語などインドの各文字・タイ語・クメール語・ジョージア語・アルメニア語・エチオピア文字など）。
- 使っている部品はすべて **MIT または Apache-2.0** で利用でき、商用利用の妨げになるライセンス（GPL / LGPL など）は含みません。

> v0.1（Python 製）からの変更点と、作り直した理由は「[v0.1 から何が変わったか](#v01-から何が変わったか)」にまとめています。

---

## どれくらい速いのか（実測）

同じマシン（Intel Xeon 2.3 GHz・4 コア・メモリ 16 GB・Linux、LibreOffice 24.2）で、**毎回プロセスを新しく起動して 1 ファイルを変換する**という、LibreOffice の一般的な使われ方と同じ条件で測った結果です。
「CPU 時間」は実際に CPU を使った時間の合計で、サーバー費用や同居する他の処理への影響に直結する数字です。

| ファイル | 本ツール 所要時間 | 本ツール CPU 時間 | 本ツール メモリ | LibreOffice 所要時間 | LibreOffice CPU 時間 | LibreOffice メモリ | CPU 時間の差 |
| :-- | --: | --: | --: | --: | --: | --: | --: |
| Word 1 ページ（表・画像・日本語） | 11 ms | 11 ms | 20 MiB | 436 ms | 417 ms | 192 MiB | **38 分の 1** |
| Excel 1 シート（数式・罫線） | 7 ms | 6 ms | 15 MiB | 234 ms | 222 ms | 159 MiB | **36 分の 1** |
| PowerPoint 2 枚（図形・グラフ・表） | 8 ms | 8 ms | 15 MiB | 484 ms | 480 ms | 199 MiB | **63 分の 1** |
| Word 約 55 ページ（表・写真入り） | 28 ms | 26 ms | 23 MiB | 3,152 ms | 3,129 ms | 237 MiB | **119 分の 1** |
| Excel 4 シート × 1,500 行（264 ページ分） | 130 ms | 128 ms | 16 MiB | 1,641 ms | 1,785 ms | 224 MiB | **14 分の 1** |
| PowerPoint 40 枚（写真・グラフ・表） | 13 ms | 12 ms | 15 MiB | 1,911 ms | 2,072 ms | 292 MiB | **173 分の 1** |

8 ファイルをまとめて変換した場合：

| 方式 | 所要時間 | CPU 時間の合計 | メモリの合計 |
| :-- | --: | --: | --: |
| 本ツール（1 プロセスで並行変換） | 147 ms | 191 ms | 45 MiB |
| LibreOffice（8 プロセスを同時起動） | 3,207 ms | 8,350 ms | 1,660 MiB |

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
| 必要なときだけ重い処理 | 文字の形が前後で変わる言語（アラビア語・ヒンディー語など）の処理は、その文字を含む段落だけで行います。日本語や英語だけの文書は軽い処理のまま進みます。 |

---

## 多言語対応

### 対応している文字

| 種類 | 言語の例 | 対応内容 |
| :-- | :-- | :-- |
| ラテン・キリル・ギリシャ文字 | 英語、フランス語、ドイツ語、ベトナム語、ロシア語、ギリシャ語 | アクセント記号付きの文字、合成文字を含めて表示 |
| 日本語・中国語・韓国語 | 日本語、簡体字中国語、繁体字中国語、韓国語 | 日本語の禁則処理（句読点や閉じ括弧を行頭に置かない等）、韓国語は単語単位の折り返し。**漢字の字形を言語に合わせて切り替え**（例：「骨」「直」は日本と中国で形が違う） |
| 右から左に書く文字 | アラビア語、ペルシャ語、ウルドゥー語、ヘブライ語 | 文字のつながり（語頭・語中・語尾の形）、合字、右寄せ・右から左の並び。文中の英数字は左から右のまま（国際規格 Unicode の双方向テキスト規則に準拠） |
| 文字が組み合わさって形が変わる文字 | ヒンディー語などインドの各文字（デーヴァナーガリー、ベンガル、タミル、テルグ等）、タイ語、ラオ語、クメール語、ミャンマー語、チベット語 | 結合文字・母音記号の配置、声調記号の位置 |
| その他 | ジョージア語、アルメニア語、エチオピア文字、記号（→ ✓ ★ ① ∑ € ₹ ₩ など） | 対応するフォントを自動で選択 |

### フォントの選び方

1. 文書が指定するフォント（無い場合は同等のフォントで代用）
2. 文書が指定していない文字、または指定フォントに無い文字は、**文字の種類ごとに用意した優先リストから、マシンにあるフォントを自動で選択**（例：アラビア語 → Noto Sans Arabic、タイ語 → Noto Sans Thai）
3. Word の「複雑な文字用フォント」（アラビア語などに別のフォント・大きさ・太字を指定する仕組み）にも対応

自動で補ったフォントは、文書が指定したフォントより行の高さが大きいことがあるため（例：Noto Sans Arabic は文字サイズの約 2.1 倍）、行間が不自然に広がらないよう上限を設けています。

### 漢字の字形（日本・中国・台湾・韓国）の判定

次の順に判断します。`--lang`（Python では `ConversionOptions(language=...)`）で明示することもできます。

1. 本文にひらがな・カタカナがあれば日本語、ハングルがあれば韓国語
2. 文書に記録された言語設定（Word の既定の東アジア言語、PowerPoint の既定言語）
3. 漢字だけの文章は中国語とみなし、簡体字・繁体字に特有の字の数で簡体／繁体を判断

### PDF からの文字の取り出し

コピーや検索で正しい順序の文字が取れるよう、文字と字形の対応表を必ず埋め込みます。
Chrome などで使われる pdfium、Linux の多くのビューアで使われる poppler の両方で、上記の 12 言語の文章が正しい順序で取り出せることを確認しています。

### 多言語に関する制限

- 縦書きには対応していません（PowerPoint の縦書きテキストは 90 度回転で近似します）。
- タイ語・ラオ語・クメール語は単語の区切りに空白を使わないため、行の折り返しは空白の位置、収まらない場合は文字のまとまりの境目で行います（辞書を使った単語単位の折り返しはしません）。
- アラビア語の両端揃えは単語間の空白を広げる方式です（文字を横に伸ばす「カシーダ」は使いません）。
- 絵文字はカラーではなく、単色の記号フォントがあればそれで表示します。
- 表示には、その言語の文字を含むフォントがマシンに入っている必要があります（Debian / Ubuntu の例：`apt install fonts-noto-core fonts-noto-cjk`）。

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
| `--sheet-layout 指定` | Excel のページの割り付け方（既定 print。下の「Excel のページ割り」を参照） |
| `--min-font PT` | 自動系の割り付けで、縮小しても文字がこの大きさ（ポイント）を下回らないようにする（既定 7） |
| `--sheet "シート:設定"` | シートごとの設定（何度でも指定可）。下の「シートごとの設定」を参照 |
| `--sheet-rules FILE` | シートごとの設定をファイルから読む（1 行に 1 つ） |
| `--describe` | 変換せずに、各シートがどう切られるか（シート名・切り方・各ページのセル範囲）を JSON で表示 |
| `--max-pages N` | 先頭 N ページだけ変換（プレビュー用途） |
| `--font-dir DIR` | フォントを探すフォルダを追加 |
| `--lang ja/zh-CN/zh-TW/ko` | 漢字の字形を指定（既定：文書から自動判定） |
| `-f, --format pdf/png/jpeg` | 出力形式（既定 pdf）。画像はページごとに `名前-1.png`、`名前-2.png` … と出力 |
| `--dpi N` | 画像の解像度（既定 150。72 で「1 ポイント = 1 ピクセル」） |
| `--quality 1-100` | JPEG の画質（既定 90） |
| `--list-fonts` | 利用できるフォントの一覧を表示 |

### Excel のページ割り（`--sheet-layout`）

Excel は「印刷するとどうなるか」がブックの印刷設定しだいで、設定されていない表やフロー図は細切れになりがちです。
AI に読ませる・画面に表示するといった用途向けに、割り付け方を選べます。

| 指定 | 動き | 向いている用途 |
| :-- | :-- | :-- |
| `print`（既定） | ブックの印刷設定どおり（Excel で印刷したときと同じ） | 紙に印刷する、既存の結果と合わせる |
| `auto` | 文字が読める大きさ（既定 7pt 以上）を保てるなら 1 枚に収める。無理なら区切りのよい所で分割する | AI への入力、画面での閲覧 |
| `one-page` | 文字が小さくなっても必ず 1 シート 1 枚に収める | 全体像のサムネイル |
| `content` | 縮小せず、中身の大きさそのままのページにする（とても大きいときだけ分割） | 大きなフロー図を拡大して見る、画像化 |
| `rows` | **縦長の表**向け。列はすべて 1 ページの幅に収め、行だけで分割。見出し行を毎ページに付ける | 明細・一覧・ログ |
| `columns` | **横長の表**向け。行はすべて 1 ページの高さに収め、列だけで分割。左端の列を毎ページに付ける | 工程表・ガントチャート・カレンダー |
| `flow` | **フロー図**向け。読める大きさのタイルに分け、隣のページと少し（既定 10%）重ねる。図形のすき間で切り、帯ごとに図形のある所だけを出力。端に箱が 1〜2 個だけの細いページが残るときは、同じページ数のまま幅をそろえて切り直す | フロー図・業務図・組織図 |

`auto` の分割の仕方：

- 用紙は A4 を優先し、A4 だと縦横どちらにも割らなければならないときだけ A3 を使います。向きも自動で選びます。
- 列が用紙の幅に収まるなら行だけで分割し、横方向に割れないようにします。
- 切れ目は「空白の行」「見出しの直前」「表の終わり」を優先し、結合セルや図形の真ん中、文章の途中はなるべく避けます。
- 見出しの行（印刷タイトル、ウィンドウ枠の固定、なければ先頭の見出し行）を各ページに繰り返します。
- 背景の帯のような図形だけが載ったページは出力しません。
- 図形が多く、セルの文字が少ないシートはフロー図と判断して `flow` の切り方にします。

### シートごとの設定（`--sheet`）

1 つのブックに「縦長の一覧」「横長の工程表」「フロー図」が混ざっていることはよくあります。シートごとに切り方や範囲を指定できます。

```bash
./target/release/officelite-pdf book.xlsx -o book.pdf --sheet-layout auto \
  --sheet "一覧:layout=rows,repeat-rows=1:2" \
  --sheet "工程表:layout=columns,repeat-cols=A:C" \
  --sheet "#3:layout=flow,overlap=15%" \
  --sheet "集計:range=A1:K60,layout=one-page" \
  --sheet "作業用:skip"
```

- シートの指定：シート名、`#2`（左から 2 番目のタブ。非表示のシートも数える）、`*`（すべてのシート）。
- 設定：
  - `layout`：上の表の切り方
  - `range`：出力する範囲。`A1:K60`、`A:K`（列全体）、`3:50`（行全体）
  - `repeat-rows`：毎ページ繰り返す行（`1:2`）。`none` で繰り返さない
  - `repeat-cols`：毎ページ繰り返す列（`A:B`）。`none` で繰り返さない
  - `overlap`：隣のページとの重なり（`10%`）
  - `min-font`：文字の最小サイズ
  - `skip`：出力しない
- 当てはまる設定が複数あるときは、後に書いたものが優先されます（`*` で全体を決め、個別のシートで上書きできます）。
- Excel のシート名には `:` が使えないため、最初の `:` までがシート名です。

### どのページにどのセルが載っているか（`--describe`）

AI に画像を読ませるときに「この画像は〇〇シートの A41:F80」と添えられるよう、各ページのセル範囲を取り出せます。変換はしないので一瞬で終わります。

```bash
./target/release/officelite-pdf book.xlsx --sheet-layout auto --describe
```

```json
[{"input": "book.xlsx", "sheets": [
  {"index": 1, "name": "一覧", "hidden": false, "layout": "auto", "pattern": "rows",
   "repeat_rows": "1:1", "repeat_cols": null, "thin_pages": 0, "text_pt": 10.0,
   "pages": [{"page": 1, "range": "A1:F45", "fill": 0.97, "scale": 0.91, "thin": false},
             {"page": 2, "range": "A46:F92", "fill": 0.97, "scale": 0.91, "thin": false}]}
]}]
```

`pattern` は実際に行われた切り方です（`rows` / `columns` / `grid`（縦横に分割）/ `flow` / `one-page` / `content` / `print` / `skipped` / `empty`）。
`text_pt` は縮小後の代表的な文字の大きさ（ポイント）、`scale` は縮小率です。
`fill` はそのページで新しく見える部分（隣のページとの重なりを除く）の幅が、使える幅に占める割合で、横に複数ページに分かれた所で 0.35 未満のページを `thin`（細いページ）として `thin_pages` に数えます。

```bash
./target/release/officelite-pdf flow.xlsx -o flow.pdf --sheet-layout auto
./target/release/officelite-pdf flow.xlsx -o out/flow -f png --sheet-layout content
```

### 画像（PNG / JPEG）で出力する

```bash
# 各ページを PNG に（report-1.png, report-2.png, ...）
./target/release/officelite-pdf report.docx -o out/report -f png

# 解像度と画質を指定して JPEG に
./target/release/officelite-pdf slides.pptx -o out/slides -f jpeg --dpi 200 --quality 85
```

```python
from officelite_pdf import convert_to_images, convert_bytes, ConversionOptions

# ファイル → 画像ファイル（書き出したパスの一覧が返ります）
paths = convert_to_images("slides.pptx", "out/slides", image_format="png", dpi=150)

# メモリ上で：ページごとの画像データ（bytes）の一覧
images = convert_to_images(open("budget.xlsx", "rb").read(), image_format="jpeg", dpi=100)

# 既存の API でも ConversionOptions で切り替えられます
images = convert_bytes(data, options=ConversionOptions(output_format="png", dpi=120))
```

画像は PDF と同じ配置計算から直接描いているため、PDF を画像化した場合と内容が一致します（自動テストで、本ツールの PDF を Chrome の描画部品 pdfium で画像化したものとピクセル単位で比較しています）。
複数のページは、描画しながら別の CPU コアで並行して PNG / JPEG に書き出します。

画像出力の速さ（150 dpi、プロセス起動を含む）：

| ファイル | PNG 所要時間 | JPEG 所要時間 | 参考：PDF を poppler の pdftoppm で PNG 化 |
| :-- | --: | --: | --: |
| Word 約 55 ページ | 0.49 秒 | 0.44 秒 | 4.4 秒 |
| PowerPoint 40 枚 | 0.44 秒 | 0.41 秒 | 4.0 秒 |
| Excel 264 ページ分 | 1.9 秒 | 1.9 秒 | 20.5 秒 |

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

# Excel を AI・画面向けに割り付ける（"print" / "auto" / "one-page" / "content" / "rows" / "columns" / "flow"）
opts = ConversionOptions(sheet_layout="auto", sheet_min_font=7.0)

# シートごとの設定（キーはシート名・"#2"・"*"）
opts = ConversionOptions(
    sheet_layout="auto",
    sheet_options={
        "一覧": {"layout": "rows", "repeat_rows": "1:2"},
        "工程表": {"layout": "columns", "repeat_cols": "A:C"},
        "#3": {"layout": "flow", "overlap": "15%"},
        "作業用": {"skip": True},
    },
)

# 各ページのセル範囲（変換はしない）
from officelite_pdf import describe_sheets
for sheet in describe_sheets("book.xlsx", options=opts):
    print(sheet["name"], sheet["pattern"], [p["range"] for p in sheet["pages"]])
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

### 4. ブラウザだけで動かす（デモ）

変換エンジンは WebAssembly（ブラウザで動く形式）にも組み立てられます。サーバーを用意しなくても、利用者のブラウザの中だけで変換が完結し、ファイルは外部に送られません。

```bash
demo/build.sh フォントを入れたフォルダ [サンプル文書のフォルダ]
python3 -m http.server -d demo/site 8000
```

ブラウザ版はパソコンのフォントを使えないため、使うフォントをページと一緒に配る必要があります（`demo/index.html` の `FONTS` に一覧があります）。日本語フォントは容量が大きいので、常用文字だけに絞る（`pyftsubset` など）と読み込みが軽くなります。
ブラウザ版の入口は `crates/officelite-wasm/` で、変換のたびに 1 つずつ処理します（並行処理はしません）。

---

## ライセンスについて

- 本ツール自体：**MIT ライセンス**（`LICENSE`）
- 実行ファイル・Python 拡張に組み込まれる部品：`THIRD_PARTY_LICENSES.md` に全 31 件を記載。**すべて MIT または Apache-2.0 で利用可能**です。
  - うち 1 件（`unicode-properties`：文字の分類表）は、MIT / Apache-2.0 のプログラムに、Unicode 協会の文字データ由来の表が含まれています。このデータには「Unicode License v3」が付いています。商用利用・改変・再配布・販売はすべて自由で、条件は MIT と同じく「著作権表示と許諾文を同梱すること」だけです（許諾文は `THIRD_PARTY_LICENSES.md` に収録済み）。Rust 本体を含め、文字を扱うほぼすべてのソフトが同じデータを使っています。
- 画像出力の部品は、条件を満たすものだけを選んでいます。高機能な描画部品 vello_cpu は MIT / Apache-2.0 ですが、依存部品の 1 つ（foldhash）が Zlib ライセンスのみのため採用していません。既存の JPEG 書き出し部品も IJG ライセンスが付くため使わず、自前で実装しました。
- この一覧は手作業ではなく、次のコマンドで機械的に作成・検査しています（MIT / Apache-2.0 で使えない部品が 1 つでも混ざると失敗します。`--strict` を付けると上記の Unicode データも不合格として扱います）。

  ```bash
  python3 tools/license_audit.py --write THIRD_PARTY_LICENSES.md
  ```

v0.1 との違い：

| | v0.1 | v0.2 |
| :-- | :-- | :-- |
| PDF 作成 | Cairo（**LGPL** / MPL）または ReportLab（BSD） | 自前の PDF 書き出し（MIT） |
| Office ファイルの読み取り | python-docx / openpyxl / python-pptx / lxml（MIT・BSD） | 自前の読み取り処理（MIT）＋ MIT/Apache の XML 部品 |
| 画像処理 | Pillow（HPND） | 自前（MIT） |
| 文字の形の処理（シェーピング） | なし | rustybuzz（MIT） |
| 右から左の文字の並べ替え | なし | unicode-bidi（MIT / Apache-2.0） |
| 画像出力 | なし | 図形の塗りつぶしに zeno（MIT / Apache-2.0）、JPEG の読み込みに zune-jpeg（MIT / Apache-2.0 / Zlib から選択）。色の合成・拡大縮小・文字の描画・PNG / JPEG の書き出しは自前 |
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

### Word（.docx）

- スタイル（継承を含む）、段落・文字の書式、箇条書き・段落番号（多段階、「第1章」形式、丸数字、いろは等）
- セクションごとの用紙サイズ・向き・余白、ヘッダー／フッター（ページ番号「1 / 5」形式を含む）
- 表（セル結合、罫線、塗りつぶし、表スタイル、見出し行の繰り返し、入れ子）
- 画像（行内・浮動配置、トリミング）、テキストボックス、ハイパーリンク、タブ位置（リーダー点を含む）
- 改ページ制御（次の段落と分離しない、段落を分割しない、2 行未満の泣き別れ防止）、文書グリッド
- 右から左の段落、複雑な文字用の書式

制限：段組みは 1 段として配置、図の周りの文字の回り込みは上下のみ、脚注・文末脚注の本文は省略（番号は表示）、変更履歴は反映後の状態で表示

### Excel（.xlsx）

- ブックの印刷設定に従った出力：用紙サイズ・向き・余白・拡大縮小・「1 ページに収める」・印刷範囲・印刷タイトル・改ページ・ページの順序・中央揃え・ヘッダー／フッター
- セルの書式：フォント、塗りつぶし、罫線（太さ・二重線・点線）、配置、折り返し、縮小して全体を表示、回転、インデント
- 表示形式：数値・通貨・パーセント・日付・時刻・和暦（令和など）・曜日・条件付き書式記号・色指定（Excel の組み込み形式を含む）
- 数式：計算結果が保存されていないブック（プログラムで作ったブック）は本ツールが計算（SUM、IF、VLOOKUP、ROUND、文字列関数、日付関数など約 50 種）
- 文字のはみ出し表示（隣が空のとき）、数値が収まらないときの「###」表示、画像、グラフ、右から左のシート
- シート上の図形（フロー図・テキストボックス・矢印やカギ線のコネクタ・グループ）。PowerPoint と同じ図形描画を使います
- ページの割り付け方の切り替え（印刷設定どおり／自動／必ず 1 枚／中身の大きさ／縦長の表／横長の表／フロー図）。自動では読める文字の大きさを保ちながら、区切りのよい所で分割します
- シートごとの設定（切り方・出力範囲・繰り返す見出し・重なり・出力しない）と、各ページのセル範囲の取り出し

制限：条件付き書式、データバー、スパークライン、コメントは表示しません

### PowerPoint（.pptx）

- スライドマスター・レイアウト・プレースホルダーからの書式の継承、テーマの色とフォント
- 図形約 90 種、自由図形、コネクタと矢印、グループ（回転・反転を含む）
- 表（スタイル、セル結合）、グラフ（棒・横棒・折れ線・円、データラベル）、画像（トリミング、回転）
- 文字の自動調整（保存された縮小率を使用）、縦書きテキスト（回転で近似）、スライド番号

制限：グラデーションは平均色の単色で表示、影・光彩・3D 効果は省略、ドーナツグラフは円グラフとして表示

共通の制限：

- 旧形式（`.doc` / `.xls` / `.ppt`）と、パスワード付きファイルは変換できません（エラーとしてお知らせします）。
- マクロは実行しません。
- EMF / WMF 形式の図は描けないため、同じ位置に灰色の枠を表示します。
- 縦書きには対応していません（その他の多言語の制限は「多言語対応」の章を参照）。
- Word のページ区切り位置は、Word / LibreOffice と数行ずれることがあります（行の折り返しはフォントに依存するため）。

**壊れたファイルを渡してもプロセスは落ちません。** 必ず「PDF を返す」か「分かりやすいエラーを返す」のどちらかになります（自動テストで、わざと壊したファイル 180 通りを確認しているほか、開発中に Word・Excel・PowerPoint それぞれ数十〜300 通りの破損ファイルで確認しています）。

---

## v0.1 から何が変わったか

v0.1 の説明には「LibreOffice の 27 倍速い」とありましたが、これは **1〜2 ページの小さなファイルを、起動済みの状態で**測った数字でした。
実務で扱う大きさのファイルで、プロセスの起動も含めて測り直したところ、次のとおり **v0.1 は LibreOffice より遅い**ことが分かりました。

| ファイル | v0.1（ReportLab 方式） | v0.1（Cairo 方式） | LibreOffice | v0.2（本ツール） |
| :-- | --: | --: | --: | --: |
| Word 1 ページ | 354 ms | 306 ms | 387 ms | 11 ms |
| Word 約 55 ページ | 6,119 ms | 2,562 ms | 2,205 ms | 28 ms |
| Excel 4 シート × 1,500 行 | 13,450 ms | 9,869 ms | 1,912 ms | 130 ms |
| PowerPoint 40 枚 | 7,702 ms | 2,405 ms | 2,045 ms | 13 ms |

（いずれもプロセス起動を含む所要時間。v0.1 と LibreOffice の列は改修前に同じマシンで測定した値です。）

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

## ハイブリッド構成（Pure-Python フォールバック）と商用フォント統制

通常は高速な **Rust ネイティブエンジン（`officelite_pdf._native`）** が既定（`backend="auto"`）で動作し、実行時の Python 外部依存パッケージはゼロです。一方で、Rust ツールチェーンや事前ビルド済みネイティブ Wheel が利用できない環境（ソースコード直接配置など）や、明示的に Python バックエンドを指定したい用途に向けて、**`python-docx` / `openpyxl` / `python-pptx` 非依存の Pure-Python ストリーミング変換エンジン**を同梱しています。

- **`backend="auto"`（既定）**: `_native` がビルド済みなら Rust エンジンを使用し、未ビルド環境では自動的に Pure-Python ストリーミングエンジン（`[python]` / `[strict-permissive]` / `[cairo]`）へフォールバックします。
- **`backend="native"` / `"python"` / `"reportlab"` / `"cairo"`**: 任意のエンジン・バックエンドを明示指定できます。
- **商用フォント `OS/2.fsType` バイナリ統制**: Rust コア（`crates/officelite-core/src/fonts.rs`）および Python 層（`src/officelite_pdf/font_guard.py`）の双方で SFNT/TTC の `OS/2.fsType` 埋め込み権限ビットを直接検証し、`0x0002`（Restricted License Embedding）・`0x0100`（サブセット禁止）・`0x0200`（ビットマップ限定）フォントの無言 PDF 埋め込みを自動拒否します。`strict_commercial_fonts=True` および `license_policy="permissive_only"` により、SIL OFL 1.1（`Noto CJK`）/ IPA（`IPAex`）フォントおよび純 MIT/BSD/Apache-2.0 ランタイムのみに厳格制限することも可能です。

```bash
# Rust 拡張なしで Pure-Python フォールバックのみを使う場合（LGPL 依存ゼロ構成）
pip install --no-build-isolation --no-deps .
pip install "lxml>=4.9.0" "Pillow>=10.0.0" "reportlab>=4.4.2,<6.0" "charset-normalizer>=3.0.0"
```

---

## 中身の構成

```
crates/officelite-core/   変換エンジン本体（Rust）
  src/zip.rs              Office ファイル（ZIP）の読み取り
  src/docx/ xlsx/ pptx/   Word / Excel / PowerPoint それぞれの解釈
  src/numfmt.rs           Excel の表示形式（#,##0 や yyyy/mm/dd など）
  src/formula.rs          Excel の数式の計算（計算結果が保存されていないブック用）
  src/fonts.rs            フォント探し・代用フォントの決定
  src/text.rs             文字の配置（折り返し・禁則処理・揃え・右から左の並べ替え・シェーピング）
  src/script.rs           文字の種類の判定、漢字の字形の言語判定
  src/image.rs            画像の埋め込み
  src/chart.rs            グラフの描画
  src/pdf.rs              PDF の書き出し
  src/raster.rs           画像（PNG / JPEG）の描画と書き出し
crates/officelite-cli/    コマンド（officelite-pdf）
crates/officelite-py/     Python 用の接続部分
crates/officelite-wasm/   ブラウザ（WebAssembly）用の接続部分
demo/                     ブラウザで動くデモ画面と組み立て手順
src/officelite_pdf/       Python パッケージ（API・並行処理・CLI・Pure-Python フォールバック・font_guard / safe_zip）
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
