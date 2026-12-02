# qsql-zhtw-eval 資料集說明（Datasheet，0.1-draft）

依 Gebru et al. "Datasheets for Datasets" 的節次撰寫，對應規格 `specs/zh-tw-eval-set.md`。本版只完成建置步驟 M0（授權盤點）與 M1（語料匯入），並收錄現成可用的查詢（DRCD 問題與政府 FAQ 問題）；M2 以後的人工查詢與標註尚未進行。

## 1. 動機（Motivation）

- 目的：為 Qsql（嵌入式 SQL + 向量 + BM25 資料庫）建立一套繁體中文（zh-TW）檢索評測集，用來選定分析器、融合權重、模型等預設值，並作為里程碑 E3 的向量索引與 BM25 引擎在真實資料上的驗證語料。
- 為什麼不用現成的：現有繁中評測（DRCD、ihower 排行榜、MKQA zh_TW、MIRACL zh）各有字面重疊偏高、規模小、跨語言或以簡體為主的問題（規格第 1 節）。
- 建置者：Qsql 專案；本草案由自動化腳本產生，人工審核授權與抽樣檢查內容。

## 2. 組成（Composition）

### 2.1 核心語料與查詢

| 來源 | 文件 | 參考切塊 | 查詢 | 標註（qrels） | 切塊長度 p50／p95（字元） |
|---|---|---|---|---|---|
| DRCD（維基條目段落） | 2,108 | 10,013 | 33,953（B2；train 26,936／dev 3,524／test 3,493） | 33,953 | 405／719 |
| 全國法規資料庫（法律 1,351 + 法規命令 6,028） | 7,379 | 138,840 | 0 | 0 | 100／436 |
| 政府 FAQ（78 個資料集、37 個機關） | 19,950 | 20,135 | 20,201（B1；dev 10,121／test 10,080） | 20,386 | 150／654 |
| **合計** | **29,437** | **168,988** | **54,154** | **54,339** | **114／517** |

- 文件（`corpus/documents.jsonl`）欄位：`doc_id, source, license, url, title, text, script, lang, published_at, attrs`。
- 參考切塊（`corpus/passages.ref.jsonl`）：`passage_id = <doc_id>#<k>`，`start`／`end` 是文件 `text` 的 **Unicode 字元（code point）偏移**，`text` 等於 `document.text[start:end]`（建置時逐筆驗證）。
- 查詢（`queries/queries.jsonl`）：`query_id, text, bucket, authoring, script, split, source, orig_id, answer(DRCD 才有), attrs`。
- 標註（`qrels/spans.jsonl`）：`query_id, doc_id, passage_id, start, end, grade, judged_by, overlap`；本版全部 `grade = 3`、`judged_by = "dataset"`（答案出處由原資料集給定，不是人工或 LLM 標註）。`qrels/dev.tsv`、`qrels/test.tsv`（另附 `train.tsv`）是 BEIR 相容的參考切塊層級格式。
- 字面重疊分數 `overlap`（規格第 7 節）：查詢與相關切塊先做 NFKC 與大小寫折疊，取漢字與英數字的字元 bigram，計算查詢 bigram 出現在切塊中的比例。**本版沒有做 OpenCC 繁簡折疊**（建置環境不裝 OpenCC），語料幾乎全為繁體，影響有限；之後補上時 `overlap` 會重算。分布：低（<0.3）10,436、中 25,130、高（≥0.6）18,773；DRCD 偏高（高 14,839／33,953），FAQ 偏低（低 7,966／20,386），符合規格對兩類查詢的預期。

### 2.2 各來源的對應方式

- **DRCD**：一篇條目 → 一份文件（`drcd-<條目編號>`），段落以 `\n\n` 連接；一段 → 一個切塊；一題 → 一個查詢（`q-B2-<n>`，`authoring = reading`），相關區間是整個段落，DRCD 的答案（文字、段落內偏移 `answer_start`、文件內偏移 `doc_start`、是否驗證）保留在查詢的 `answer` 欄。DRCD 原始切分是以**段落**為單位，同一條目的不同段落會分散在 training／dev／test（393 篇條目橫跨多個 split），因此文件層級合併了各 split 的段落，`attrs.splits` 列出來源 split，每個切塊的 `attrs.split` 記錄自己的 split；查詢的 `split` 沿用 DRCD（training→train、dev→dev、test→test，DRCD 有公開 test，不需要再切分）。
- **全國法規資料庫**：一部法規 → 一份文件（`law-<PCode>`），`text` 由前言（若有）、編章節標題與各條「第 X 條\n條文內容」以空行連接；每一條 → 一個切塊（編章節標題只在文件 text 裡）。`attrs` 保留 法規類別、法規性質（憲法／法律／命令）、最新異動日期、生效日期、廢止註記、PCode、法規網址、英文法規名稱。上限處理：法律 1,351 部全收（含 322 部已廢止，`attrs.廢止註記 = "廢"`），法規命令只收未廢止者，依 PCode 的 SHA-1 雜湊順序加入直到條文總數達 150,000（法律 47,381 條 + 命令 102,619 條）；結果收錄 6,028 部命令，1,222 部未廢止命令因上限未收，3,203 部已廢止命令未收。去除完全重複的切塊後剩 138,840 個（重複多為「第 N 條\n（刪除）」）。
- **政府 FAQ**：一個問答 → 一份文件（`faq-<機關代號>-<n>`，`title` = 問題、`text` = 回答、`attrs` = 機關、資料集 ID、資料集名稱、類別、更新日期、原始網址），回答為一個切塊，超過 1,500 字元時在段落（換行）邊界切開，仍超過時在句號等標點切開（128 份文件被切成多個切塊）；一個問題 → 一個查詢（`q-B1-<n>`，`authoring = real_question`），對該回答的所有切塊給 grade 3；dev／test 依 `query_id` 的 SHA-1 雜湊對半分。多數資料集的問題是機關整理的常見問題標題；兩個資料集（14519 汽車交通事故特別補償基金留言板、11024 金管會民意信箱）的問題是民眾留言原文，`attrs.kind = "message_board"`，查詢較長（>150 字元的查詢共 184 個）。
- **維基百科干擾語料**（`corpus/wiki-zh.passages.jsonl`，不在 `documents.jsonl` 內）：198,297 段（`passage_id = wiki-<_id>`、`title`、`text`、`url`），對應的 Cohere Embed v3 向量在本機 `eval/vectors/cohere-v3-wiki-zh-200k.f32.npy`（float32，形狀 (198297, 1024)，列順序與 `cohere-v3-wiki-zh-200k.ids.txt` 一致），不隨資料集散布。段落長度 p50 158／p95 364 字元。簡繁混雜估計（以 ~400 組只在一邊出現的字判斷）：只含簡體特徵字 70,022 段、只含繁體特徵字 83,908 段、兩者皆有 34,498 段、無特徵字 9,869 段，證實規格「內容簡繁混雜，正好用來測折疊」的判斷。

### 2.3 隱藏集

本版沒有 hidden split；規格第 6 節的 dev 40％／test 40％／hidden 20％ 分層抽樣要等 M2 人工查詢加入後再做。

## 3. 蒐集過程（Collection process）

- 時間：2026-10-31（UTC）至 2026-11-01。
- 方式：全部由 `eval/tools/` 的腳本直接下載機器可讀檔案（GitHub raw、法務部 Open API、data.gov.tw REST API 與各機關的 CSV／JSON／XML 連結、Hugging Face Hub 單檔下載）。**沒有爬取 HTML 網頁**；RSS／XML 中的 HTML 標記在轉換時去除。
- 下載的原始檔案與詮釋資料（含每個 FAQ 資料集的 API 回應、下載網址、SHA-256、擷取時間）保存在 `eval/raw/<source>/`，視為不可信資料，只被腳本讀取。
- 授權逐來源確認，見 `LICENSES.md`。
- 已知的取得障礙：多個 `*.gov.tw` 主機的 TLS 憑證缺少 Subject Key Identifier，Python 3.13 預設的嚴格 X.509 檢查會拒絕；`faq_fetch.py --relaxed-x509` 只關閉 `VERIFY_X509_STRICT`，憑證鏈仍驗證。`mas.nstc.gov.tw`（國科會，資料集 7783、40478）連 TLS 交握都失敗，未取得。

## 4. 前處理（Preprocessing / cleaning / labeling）

- 保留原始字元（異體字、全形、簡繁混雜都不正規化），例外如下：
  - 換行統一為 `\n`（法規原檔為 `\r\n`）；FAQ 去除 HTML 標記、解碼 HTML 實體、移除 Excel 匯出殘留 `_x000D_`、去除問題／回答開頭的「一、」「Q：」「A：」等列舉符號、去除首尾空白。
  - 個人資料掃描（規格第 10 節）：對所有文字比對 身分證字號（英文字母 + 9 位數字）、台灣手機號碼（09 + 8 位數字，排除「第09…號」公文字號）、電子郵件三種格式。DRCD、法規：0 筆。FAQ：以固定字串遮蔽，電子郵件 208 處（幾乎都是機關聯絡信箱）、手機 39 處、身分證字號 2 處（表單範例）。維基：整列捨棄，22 列（電子郵件 20、身分證格式 9、手機 0）。
  - 完全重複的切塊：DRCD 1 段（4 個查詢改指向保留的那一段）、法規 11,160 條、FAQ 完全相同的問答對 9,212 組捨棄、回答相同但問題不同者 251 個查詢改指向同一份文件、維基 1,681 段捨棄。近似重複（規格 M1）尚未處理。
- `script` 欄位用約 400 組簡繁特徵字判斷（trad／simp／mixed）；文件層級 29,396 trad、41 mixed。

## 5. 用途（Uses）

- 預期用途：BM25／向量／混合檢索的離線評測、分析器與融合權重的選擇、規模測試（M 層干擾語料）。
- 不適合的用途：B1 查詢多為機關撰寫的 FAQ 標題，不是「查詢先於文件」的自然問句，字面重疊仍偏高（規格 B1 的目標要靠 M2 人工撰寫達成）；所有標註都是 grade 3 的單一正確答案，沒有分級、沒有 pooling 下的負例，因此不能用來估計 judged@10 或分級 nDCG 的上限；法規語料目前沒有查詢。

## 6. 散布（Distribution）

- 可公開散布的部分：`qsql-zhtw-eval/` 全部（含維基文字段落），授權依 `LICENSES.md`（CC BY-SA 3.0、OGDL-1.0、CC BY-SA 3.0／4.0）。
- 不散布的部分：`eval/vectors/`（Cohere 向量，無授權）與 `eval/raw/`（原始下載檔，依各來源授權可自行重抓）。
- 完整性：`MANIFEST.sha256` 列出 `qsql-zhtw-eval/` 下每個檔案的 SHA-256，`tools/manifest.py --check` 可驗證。

## 7. 維護（Maintenance）

- 版本 `0.1-draft`，變更依規格第 10 節：語料或查詢變動升主版本、新增標註升次版本、修錯升修訂版本。
- 重建：`eval/README.md` 列出從零重建的全部指令；法規與 FAQ 來源會更新，重建結果的計數可能與本文件不同，應以重建當時的 `stats.json` 為準。
