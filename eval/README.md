# eval/ — qsql-zhtw-eval 建置目錄

`qsql-zhtw-eval/` 是規格 `specs/zh-tw-eval-set.md` 第 8 節的資料集（目前 0.1-draft，只完成 M0 授權盤點與 M1 語料匯入）。本檔說明目錄配置、從零重建的指令與目前的計數。授權見 `qsql-zhtw-eval/LICENSES.md`，資料集說明見 `qsql-zhtw-eval/DATASHEET.md`。

## 目錄

```text
eval/
  README.md                 本檔
  tools/                    建置腳本（純 Python 3.13；只用 requests / pyarrow / huggingface_hub / numpy）
    common.py               共用：JSONL、個資遮蔽、字面重疊分數、簡繁判斷、雜湊分割
    wiki_download.py        從 Hugging Face 只下載需要的 zh parquet 分片
    faq_fetch.py            從 data.gov.tw REST API 取得 FAQ 資料集詮釋資料並下載檔案
    convert_drcd.py         DRCD → build/drcd/
    convert_law.py          全國法規資料庫 → build/law/
    convert_faq.py          FAQ → build/faq/
    convert_wiki.py         維基 parquet → corpus/wiki-zh.passages.jsonl + vectors/*.npy
    assemble.py             合併 build/* → qsql-zhtw-eval/（含完整性檢查、BEIR TSV、VERSION、stats.json）
    manifest.py             產生或驗證 MANIFEST.sha256
  raw/                      原始下載檔（不可信資料；腳本只讀取，不在裡面執行任何東西）
    drcd/  moj-law/  gov-faq/<資料集ID>/  cohere-wiki-zh/
  build/                    各來源的中間檔（documents/passages/queries/qrels.jsonl + stats.json）
  vectors/                  Cohere 向量（不散布；見 LICENSES.md 第 4 節）
  qsql-zhtw-eval/           成品
```

成品配置（規格第 8 節；`acl/`、`runs/` 要到 M3 以後才有）：

```text
qsql-zhtw-eval/
  VERSION                 0.1-draft
  MANIFEST.sha256         qsql-zhtw-eval/ 下每個檔案的 SHA-256（不含 raw/、vectors/）
  LICENSES.md  DATASHEET.md  stats.json
  corpus/documents.jsonl        29,437 份文件（DRCD、法規、FAQ）
  corpus/passages.ref.jsonl     168,988 個參考切塊（字元偏移指向 documents.text）
  corpus/wiki-zh.passages.jsonl 198,297 段維基干擾語料（不在 documents.jsonl 內）
  queries/queries.jsonl         54,154 個查詢（B2 33,953、B1 20,201）
  qrels/spans.jsonl             54,339 筆區間層級標註（全部 grade 3，judged_by = dataset）
  qrels/dev.tsv  test.tsv  train.tsv   BEIR 相容（query-id, corpus-id = passage_id, score）
```

## 執行方式

- 所有腳本以 `uv run --python 3.13 --with requests --with pyarrow --with huggingface_hub --with numpy --with tqdm python -X utf8 -I <script> <args>` 執行；下面用 `$PY` 代表這一串。不要在 `eval/` 下建 `.venv`（那是向量管線的環境）。
- `-X utf8` 是必要的：Windows 主控台預設 cp950，腳本輸出含中文與 emoji 的 JSON 會失敗。
- 路徑一律用 Windows 風格（`D:/...`，不是 `/d/...`），在 Git Bash 下要加 `MSYS_NO_PATHCONV=1` 以免 `/api/...` 這類 URL 被當成路徑改寫。
- 下載的原始資料放在 `eval/raw`（約 0.7 GB），向量在 `eval/vectors`（約 0.8 GB）；兩者都不在儲存庫裡。

```bash
PY="uv run --python 3.13 --with requests --with pyarrow --with huggingface_hub --with numpy --with tqdm python -X utf8 -I"
E="$(git rev-parse --show-toplevel)/eval"    # 儲存庫的 eval 目錄（絕對路徑）
export MSYS_NO_PATHCONV=1
```

### 1. DRCD

```bash
mkdir -p $E/raw/drcd && cd $E/raw/drcd
for f in DRCD_training.json DRCD_dev.json DRCD_test.json README.md; do
  curl -sSL -o "$f" "https://raw.githubusercontent.com/DRCKnowledgeTeam/DRCD/master/$f"
done
$PY $E/tools/convert_drcd.py --raw-dir $E/raw/drcd --out-dir $E/build/drcd
```

### 2. 全國法規資料庫

```bash
mkdir -p $E/raw/moj-law && cd $E/raw/moj-law
curl -sSL -A "Mozilla/5.0" -o ch_law.json.zip   https://law.moj.gov.tw/api/ch/law/json
curl -sSL -A "Mozilla/5.0" -o ch_order.json.zip https://law.moj.gov.tw/api/ch/order/json
unzip -o -q ch_law.json.zip   -d extracted/law
unzip -o -q ch_order.json.zip -d extracted/order
$PY $E/tools/convert_law.py --law-json $E/raw/moj-law/extracted/law/ChLaw.json \
    --order-json $E/raw/moj-law/extracted/order/ChOrder.json \
    --out-dir $E/build/law --max-passages 150000
```

（`--max-passages` 是去重前的條文上限：法律全收，未廢止的命令依 PCode 雜湊順序補到上限。）

### 3. 政府 FAQ

```bash
# 資料集清單（含「授權方式」欄位），68 MB
curl -sSL -A "Mozilla/5.0" -o /path/to/scratch/dgt_datasets.csv https://data.gov.tw/datasets/export/csv
# 要抓的資料集 ID 清單：build/faq/datasets.json 的 dataset_id，或 LICENSES.md 第 3 節的表格
$PY $E/tools/faq_fetch.py --ids-file faq_ids.txt --out-dir $E/raw/gov-faq \
    --catalog /path/to/scratch/dgt_datasets.csv --relaxed-x509
$PY $E/tools/convert_faq.py --raw-dir $E/raw/gov-faq --out-dir $E/build/faq
```

`--relaxed-x509`：十幾個 `*.gov.tw` 主機的憑證缺 Subject Key Identifier，Python 3.13 的嚴格 X.509 檢查會拒絕；這個旗標只在嚴格模式失敗時改用關閉 `VERIFY_X509_STRICT` 的連線重試，憑證鏈仍然驗證。`mas.nstc.gov.tw` 連 TLS 交握都失敗，兩個國科會資料集因此未取得。

### 4. 維基百科干擾語料與向量

```bash
$PY $E/tools/wiki_download.py --out-dir $E/raw/cohere-wiki-zh --config zh --target-rows 200000
$PY $E/tools/convert_wiki.py --raw-dir $E/raw/cohere-wiki-zh --n 200000 \
    --out-passages $E/qsql-zhtw-eval/corpus/wiki-zh.passages.jsonl \
    --out-npy $E/vectors/cohere-v3-wiki-zh-200k.f32.npy \
    --out-ids $E/vectors/cohere-v3-wiki-zh-200k.ids.txt \
    --stats $E/build/wiki.stats.json
```

只會下載 `zh/0000.parquet` 與 `zh/0001.parquet`（各 100,000 列、約 230 MB），掃描 200,000 列後捨棄含個資格式的 22 列與完全重複的 1,681 段，得到 198,297 段。

### 5. 合併、雜湊

```bash
$PY $E/tools/assemble.py --build-dir $E/build --sources drcd,law,faq \
    --out-dir $E/qsql-zhtw-eval --version 0.1-draft
$PY $E/tools/manifest.py --dir $E/qsql-zhtw-eval           # 產生 MANIFEST.sha256
$PY $E/tools/manifest.py --dir $E/qsql-zhtw-eval --check   # 驗證
```

`assemble.py` 會逐筆檢查 `passages.ref.jsonl` 的 `document.text[start:end] == text`、ID 唯一、qrels 都指向存在的查詢與切塊。

## 目前的計數（0.1-draft，2026-11-01 建置）

| 來源 | 文件 | 切塊 | 查詢 | qrels | 切塊長度 p50／p95 |
|---|---|---|---|---|---|
| DRCD | 2,108 | 10,013 | 33,953（train 26,936／dev 3,524／test 3,493） | 33,953 | 405／719 |
| 全國法規資料庫 | 7,379 | 138,840 | 0 | 0 | 100／436 |
| 政府 FAQ（78 資料集／37 機關） | 19,950 | 20,135 | 20,201（dev 10,121／test 10,080） | 20,386 | 150／654 |
| 合計 | 29,437 | 168,988 | 54,154 | 54,339 | 114／517 |
| 維基干擾語料（另置） | — | 198,297 | — | — | 158／364 |

字面重疊分數分布（規格第 7 節，未做 OpenCC 折疊）：低 10,436、中 25,130、高 18,773。各來源的細項（去重、個資遮蔽、上限、簡繁估計）在 `build/*/stats.json`、`build/wiki.stats.json` 與 `qsql-zhtw-eval/stats.json`。

## 已知限制與待辦

- 法規語料沒有查詢（B7、B10 要在 M2 人工撰寫）。
- B1 查詢大多是機關撰寫的 FAQ 標題，不是「查詢先於文件」的自然問句；留言板型的兩個資料集（`attrs.kind = message_board`）才是民眾原文。
- 近似重複的文件尚未去除（M1 要求的另一半）；只去掉了完全重複的切塊與問答對。
- 字面重疊分數沒有做 OpenCC 繁簡折疊。
- Cohere 向量沒有授權，只能本機使用；`MANIFEST.sha256` 不含 `vectors/`。
- data.gov.tw 的法規／FAQ 內容會持續更新，重建後的計數會變。
