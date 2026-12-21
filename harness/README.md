# Qsql 驗收測試工具（qsql-at）

依 `specs/acceptance-tests.md` v0.1 實作的測試工具骨架，對應規格第 9 節的里程碑 2。同一套測試可以拿來跑任何系統，每個系統只要寫一個轉接器。Qsql 寫出來之後，也用這套工具驗收。

## 目前涵蓋範圍

| 測試 | 已實作 | 尚未實作 |
|---|---|---|
| AT-1 零孤兒的交易式衍生 | sync 模式、P1–P3 探針（有近似查詢的系統另跑近似探針）、C1 當機測試（kill -9：交易中、提交中、確認後）、C2 斷電模擬（系統自帶 I/O 模擬器時，例如 Qsql 的 `powercut_simulation`：未 fsync 的寫入逐筆保留、丟棄或撕裂，smoke 30 個點、standard 300 個點）、P4 與 P5（E8：對回報 embedding 狀態的系統另開一個非同步衍生的資料庫，寫入、讓模型補算、讓模型拒絕部分文字、改寫與刪除、kill -9 後重啟，每一步逐個 chunk 比對 pending／failed／current 與模型名稱，並確認沒有向量的 chunk 仍被 hybrid 與 lexical 查到且帶 `pending_embedding` 標示） | async 模式的延遲上限 Δ 判定、C2 的 LazyFS 版本（需要 Linux） |
| AT-2 權限檢索 | L1 外洩、L2 短缺、L3 召回（精確與近似兩種模式分別判定）、L4 撤銷、L5 統計旁路 | L6（agent／MCP 介面） |
| AT-3 為什麼沒被找到 | W1–W4：建構時就知道答案的案例（看不到、不存在、過濾、分析器、名次超出 k、已回傳、混合通道的 NO_CHANNEL 與視窗）；有近似查詢的系統另加 ANN_MISS 案例；W5 分數組成逐筆重建（RRF 完全相同、線性融合 1e-6） | POLICY、PENDING、重排階段 |
| AT-4 重新 embedding | `qsql-table`：G1–G7 全部實測（`acceptance/at4.py`）。四個情境（換模型同維度、換模型不同維度、換切塊、換分析器），每個情境三個資料庫收到相同的寫入：受測的、只有舊設定的、一開始就用新設定的；切換前逐筆比對前者與第二個，切換後比對第三個，回滾後再比對第二個。G3 另外逐 chunk 核對文字與向量；G5 量兩種規模的回滾時間；G7 用固定延遲的模型量預估剩餘時間的誤差。其他系統依介面判定 | 並行查詢下的原子切換由引擎的測試涵蓋，測試工具只從單一連線驗證（切換是一筆提交、回滾的交易不留痕跡） |
| AT-5 評測即資料 | 依介面判定 | E2 需要評測集 |
| AT-6 繁中全文 | Z2 行為案例（每個分析器各跑一次） | Z1 需要評測集 |
| AT-7 環境一致 | P1 同檔多模式：`qsql-at at7-p1 A.json B.json` 逐項比對兩種模式（`qsql` 嵌入式、`qsql-http` server）的檢查狀態與違規數；P5 記憶體預算（預算 = max(64 MB, 原始向量位元組／16)，量驅動子行程的 RSS 峰值相對基準值，記錄開檔時間與冷／熱查詢 p50）；P6 依介面判定 | P3 格式升級（引擎自己的測試 `tests/upgrade.rs` 驗證 0.6.0 寫的檔案能開啟並原地升級；測試工具尚未涵蓋）、線上重建 |
| AT-8 過濾檢索 | F1–F4（F3 比較系統自報的預估召回與實測召回；F4 分別記錄預設與近似查詢的延遲，並統計近似查詢實際用了哪種方法） | 經由 join 的父文件屬性（Qsql E7 已支援並由引擎測試驗證，轉接器介面尚未加入）、權限述詞 |

「依介面判定」的項目沒有實際量測，報告中會註明。

**關聯式 SQL 的對照測試（E7）**：`qsql-at sqlfuzz --seeds 200 --statements 500` 把同樣的隨機寫入（INSERT、upsert、UPDATE、DELETE、提交或回滾的交易、建立與刪除索引）與隨機查詢（過濾、join、分組、子查詢、集合運算、排序加分頁）同時送進 Qsql 與 SQLite（`src/qsql_at/sqlfuzz.py`）。每個敘述兩邊的結果必須相同（查詢固定了全序時逐列比對，否則比對多重集合；整數與實數視為不同答案），一邊拒絕另一邊也必須拒絕，每批寫入後整表逐列比對；過程中 Qsql 的檔案會 checkpoint、重開，有時在 8 MB 的記憶體預算下重開。產生器只產生兩個系統定義相同的敘述（同型別比較、不除以零、主鍵明寫、唯一欄位一次改一列）。`tests/test_sqlfuzz.py` 在每次 pytest 跑 8 個種子。加上 `--joins 60` 時另外跑 60 個種子的 join 比對：每個種子建五張資料表（客戶、訂單、品項、廠商、標籤，各幾十到 2,500 列，每個索引有六成的機會建立），送出 60 個隨機的 join（二到四張表；內部、`LEFT`、`RIGHT`、`FULL`、逗號與 `CROSS JOIN`；條件寫在 `ON` 或 `WHERE`；接分組、`DISTINCT`、視窗函式，或排序加 `LIMIT`），考驗引擎自己決定的 join 順序、用鍵查找或雜湊，以及照索引順序讀到夠就停。SQLite 算太久或結果達 20 萬列的查詢不比對，另外計數。

**純量函式的對照測試**：`qsql-at funcfuzz --calls 20000 --seed 1` 把隨機的函式呼叫（文字、數字、`printf`、日期與時間、JSON、`CAST` 與運算子，每次一個值）同時送進 Qsql 與 SQLite（`src/qsql_at/funcfuzz.py`）。兩邊都回答時值與型別必須相同；只有 Qsql 拒絕的呼叫依函式計數，不算不一致。已知的差異（刻意不同的，以及找到了還沒修的缺陷）列在同一個檔案的 `KNOWN`，執行時依種類計數並印出來，某一種不再出現就是修好了；有新的不一致時指令以結束碼 1 結束。`tests/test_funcfuzz.py` 在每次 pytest 跑 5 個種子、共 2 萬個呼叫。

**寫入的對照測試**：`qsql-at writefuzz --seeds 200 --statements 40` 每個種子建一個隨機的資料庫（主鍵、`NOT NULL`、`UNIQUE`、`CHECK`、外鍵的各種動作與延後檢查、產生欄位、部分索引與運算式索引、`WITHOUT ROWID`），再把同樣的隨機寫入（衝突處理、upsert、`RETURNING`、觸發器與 `RAISE`、交易與 savepoint、`ALTER TABLE`）同時送進 Qsql 與 SQLite（`src/qsql_at/writefuzz.py`）。每個敘述兩邊要一樣成功或以同一種限制失敗，回傳的列、`changes()`、`total_changes()`、`last_insert_rowid()` 與之後每張表的內容都要相同；Qsql 的檔案不時關閉再開啟，並通過 `check()`。刻意不同的地方寫在檔案開頭，產生器避開它們，或那個資料庫就停在那裡。也可以直接執行 `python -X utf8 src/qsql_at/writefuzz.py 1 1000 40 --show 5`。`tests/test_writefuzz.py` 在每次 pytest 跑 60 個資料庫。

**SQL 的標準答案**：`engine/crates/qsql-core/tests/sql/*.test` 是一句句 SQL 和 SQLite 對每一句的回答（列、`ok`、`changes N` 或錯誤訊息），`engine/crates/qsql-core/tests/sql_golden.rs` 在 `cargo test -p qsql-core` 時把每個檔案在新的資料庫上跑一次，再跑一次「每個 `##` 區塊之前關閉再開啟」（輪流是正常關閉、行程被結束後重播日誌、checkpoint 之後），每個不同的地方都附檔名與行號。答案由 `scripts/sql_golden.py` 用 Python 內建的 `sqlite3` 寫進檔案（檔案第一行記著 SQLite 的版本），所以來自 SQLite 而不是 Qsql；新增案例時只寫 SQL、空一行，再執行 `python -X utf8 scripts/sql_golden.py`，`--check` 只檢查檔案是否是最新的。Qsql 刻意不同的地方標 `---- qsql meant: 理由`、未修的缺陷標 `---- qsql known: 說明`，下面接 Qsql 自己的回答；缺陷修好之後測試會要求拿掉標記。格式的細節在 `scripts/sql_golden.py` 開頭。

**在 Linux 上執行**（E13）：測試工具本身不分平台。`qsql-http` 預設找 `engine/target/release/qsql-server`（Windows 上是 `.exe`），也可以用 `QSQL_SERVER_EXE` 指定。E13 在 WSL2 的 Ubuntu 24.04 上跑過三個受測系統的 smoke 與 SQLite 對照，報告在 `runs/e13-linux`，和 Windows 的 `runs/e13-smoke` 用 `at7-p1` 逐項比對相同。

**記憶體預算下的用量與速度**：`scripts/budget_compare.py` 用 Python 套件載入段落與向量、再用另一個行程查詢，印出行程自己配置的記憶體（不含它自己映射的向量檔）與各種查詢的時間；`docs/operations.md` 記憶體預算那張表的數字來自它。

**跨版本的寫入速率**：`scripts/write_ab.py` 用 Python 綁定把語料寫進帶檢索索引的資料表（可設記憶體預算、帶不帶向量），印出每秒列數。引擎的 Rust 基準只能對現在這一版編譯；這支程式裝哪一版的 wheel 就量哪一版，例如 `uv run --isolated --no-project --with <wheel> python scripts\write_ab.py <passages.jsonl> --budget-mb 256`。`scripts/cross_open.py` 用同樣的方式驗證一個版本寫的檔案能被另一個版本開啟：`write` 建檔並記下幾個問題的答案，`read`（換一個版本的 wheel）開檔、比對每個 id 與分數、再寫入並檢查。

**和常見方案比較**（`src/qsql_at/compare/`）：同一份真實語料與問題，分別交給 Qsql、SQLite（FTS5 + sqlite-vec）、DuckDB（fts + vss）、LanceDB 與 Chroma，量載入時間、檔案大小、記憶體、全文／向量／混合檢索的品質與延遲、帶過濾條件時答案是否精確，以及寫入、修改、刪除、回滾之後立即查詢看到什麼。每個系統先照它的文件用預設設定跑一次；熟悉的人會為中文或速度改設定的，再跑一組「調校」（例如先用 jieba 斷詞、改用 trigram 或 ICU 斷詞、加 HNSW 或 IVF_PQ 索引），兩組分開列。`relational` 另外用同樣的 SQL 敘述比 Qsql 與 SQLite 的一般資料表操作。

```powershell
uv pip install --python .venv\Scripts\python.exe -e ".[compare]"
.venv\Scripts\python.exe -m qsql_at bench prepare --corpus ..\eval\datasets\qwen3-0.6b-1024.json   # 語料、問題抽樣、精確答案、jieba 斷詞
.venv\Scripts\python.exe -m qsql_at bench run                  # 各系統依序執行，每個系統、每個階段一個行程
.venv\Scripts\python.exe -m qsql_at bench relational           # Qsql 與 SQLite 的關聯式 SQL
.venv\Scripts\python.exe -m qsql_at bench report               # runs\bench\report.md
```

`bench run --systems qsql:default,sqlite:jieba` 只跑指定的系統與設定。DuckDB 第一次執行時會從網路安裝 fts 與 vss 擴充套件。各系統一個接一個跑，不同時執行，免得計時互相干擾。

- 語料與向量不在儲存庫裡，要先照 `eval/README.md` 建出來；`bench prepare` 找不到時會列出缺哪些檔案。
- 各系統建出來的資料庫跑完就刪除。只想重跑 `--phases query` 時，先用 `--keep` 跑一次 `load`。
- 系統名稱打錯、資料還沒準備、沒有結果就跑 `report`：指令會說缺什麼、該先執行什麼，結束碼是 2。某個階段失敗時，畫面上會印出原因的最後一行，完整輸出在 `runs\bench\logs`。

可測的系統（`qsql-at systems`）：`qsql`（嵌入式，Python 綁定）、`qsql-http`（E6 的 server 模式：每個受測資料庫一個 `qsql-server` 行程，所有操作走 SQL over HTTP；需要先 `cargo build --release -p qsql-server`，或以 `QSQL_SERVER_EXE` 指定執行檔）、`qsql-table`（E8：文件存成一般資料表 `chunks` 的列，經 `CREATE RETRIEVAL INDEX` 建的檢索索引查詢；屬性是 FILTER 欄位、租戶與權限是列的欄位，向量由列自帶，設定 `embedding="async"` 時改由註冊的模型在提交後補算）、`sqlite-vec`、`pgvector`、`pgvector-iter`。

`qsql-table` 讓同一套驗收測試檢查「資料表加檢索索引」這條路：chunk 的識別碼由應用程式的欄位（文件、版本、序號）組成，`WHY NOT` 走 `WHY NOT ROW (鍵)`。文件 API 允許對沒有 chunk 的文件授權（測試會在同一筆交易裡先刪文件再授權），列的模型沒有地方放這種授權，轉接器另用一張小表記住它；這是模型的差異，寫在轉接器開頭。

## 快速開始（Windows PowerShell）

```powershell
cd harness
uv venv .venv --python <Python 3.11 以上，sqlite3 需支援 load_extension>
uv pip install --python .venv\Scripts\python.exe -e ".[dev]"
.venv\Scripts\python.exe -m pytest -q

# PostgreSQL + pgvector：專案內的私有叢集（localhost:54329），不會動到系統上的 PostgreSQL
conda create -p .tools\pg -c conda-forge --override-channels postgresql "pgvector=0.8.6" -y
.venv\Scripts\python.exe -m qsql_at pg init

.venv\Scripts\python.exe -m qsql_at run --system sqlite-vec --suite smoke
.venv\Scripts\python.exe -m qsql_at run --system pgvector --suite smoke
.venv\Scripts\python.exe -m qsql_at run --system pgvector-iter --suite smoke
.venv\Scripts\python.exe -m qsql_at compare <各次執行的 report.json> --out runs\comparison.md
```

每次執行會在 `runs/<時間>-<系統>-<套件>/` 產生 `report.json`（規格第 6 節格式）、`summary.md`（中文摘要）、`raw/`（逐查詢紀錄，可重算）與 `logs/`。

可測的系統：

| 名稱 | 內容 |
|---|---|
| `qsql` | Qsql 引擎（`engine/`，目前 E7），透過 Python 綁定 `import qsql`；需先建置並安裝 wheel（見 `engine/README.md`） |
| `sqlite-vec` | SQLite + sqlite-vec + FTS5，應用程式在同一筆交易中同步三份資料；過濾與權限用 `rowid IN (子查詢)` |
| `pgvector` | PostgreSQL + pgvector（HNSW 預設參數）+ tsvector + RLS，迭代掃描關閉（預設） |
| `pgvector-iter` | 同上，但開啟 `hnsw.iterative_scan = relaxed_order`，是調過參數的參考組 |

套件等級：`smoke`（S 層 1 萬筆、128 維）、`standard`（M 層 10 萬筆、1024 維）、`full`（L 層）。可用 `--set KEY=VALUE` 覆寫參數，例如 `--set n_flat=20000`。

真實資料（E3 起）：`--corpus eval\datasets\qwen3-0.6b-1024.json` 讓 AT-2 與 AT-8 改用 `qsql-zhtw-eval` 的真實段落與問題向量（描述檔格式見 `src/qsql_at/realdata.py`；維度自動取自描述檔；描述檔裡的路徑可以寫相對路徑，以描述檔所在的目錄為準，所以儲存庫放在哪裡、從哪個目錄執行都找得到）。過濾模式與屬性和合成語料相同：相關過濾保留離焦點問題最近的文件、反相關保留最遠的。`qsql_at eval --corpus …` 另外量 BM25、dense 精確與 RRF 的 Hit@5、MRR@10、nDCG@10、Recall@100，依查詢類別、來源與字面重疊分組，結果在 `runs\eval-*`。

## 架構

- **受測系統在子行程執行**（`driver.py`，一行一個 JSON 的協定）。因此可以 kill -9 做當機測試，記憶體量測也不會混到測試工具本身。
- **oracle**：測試工具自己維護「已提交狀態」的參考模型，包括存活集合、權限與精確搜尋。查詢的正確答案一律由它計算。
- **全域檢查**：不論哪一項測試發出的查詢，每一筆結果都要通過三項檢查：只能是查詢當下存活的版本（P3）、主體看得到、符合過濾條件。
- **合成語料**：評測集完成前，使用高斯混合的單位向量、Zipf 分布的假詞，以及每個 chunk 唯一的哨兵詞（`qzk` 加 12 個 base32 字元）。權限與過濾的選擇率是精確的：`r_<mode> < t` 恰好選出 t 筆，`correlated` 選離查詢最近的、`anti` 選最遠的。
- **狀態**：規格定義的通過、失敗、部分支援、不支援，再加上兩種測試工具本身的狀態：「未執行」表示測試工具尚未實作，「僅記錄」表示該項不判定通過與否。

## 新增轉接器

在 `src/qsql_at/adapters/` 新增 `Adapter` 子類別，並登記到 `adapter.py` 的 `SYSTEMS`。必要的方法有 `setup`、`open`、`begin`、`commit`、`rollback`、`put_document`、`delete_document`、`search`。權限、`scan` 等選配能力不支援時拋出 `Unsupported`，報告會列出來，不會略過。

## 限制

- 合成向量的分布和真實 embedding 不同。ANN 的召回數字只能用來比較各系統處理過濾與權限的方式，不能當成真實資料上的召回。
- 延遲的量法：SQLite 量整個查詢；PostgreSQL 量主查詢的執行與取回，不含 `SET LOCAL` 等設定。
- AT-1「提交中當機」的結果取決於時序，提交或未提交都合法，只要是原子的。
- conda-forge 目前讓 pgvector 0.8.6 搭配 PostgreSQL 16.15，這個版本組合記錄在每份報告裡。
