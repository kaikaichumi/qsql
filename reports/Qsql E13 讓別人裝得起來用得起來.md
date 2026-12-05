# Qsql E13：讓別人裝得起來、用得起來

- 日期：2026-12-01。
- 範圍：E12 報告建議的第一項：Linux 與 macOS 的 wheel、使用者文件、模型端點支援 https。做的過程中另外找到三個「自己用沒事、交給別人就會出事」的問題，一併修正。
- 版本：qsql 0.13.0。**檔案格式沒有變**（`qsql-e11/1`），0.11.0、0.12.0、0.13.0 互相開得了對方的檔案。
- 使用者文件：專案根目錄的 `README.md` 與 `docs/`。工程紀錄：`engine/README.md`。

## 0. 工作項與結果

| # | 工作項 | 結果 |
|---|---|---|
| 1 | 引擎在 Linux 編譯並通過全部測試 | 完成。Windows 與 Linux 各 103 個測試通過 |
| 1b | 三個安全問題（原本不在清單上，Linux 測試與寫文件時發現） | 完成，見第 2 節 |
| 2 | 模型端點支援 https | 完成 |
| 3 | 好用的 Python 介面 | 完成 |
| 4 | 套件 | Windows x64、Linux x64：建置並實測。Linux arm64：只建置。原始碼套件：在 Linux 上實測。**macOS：只交了 CI 設定檔，沒有執行過** |
| 5 | 使用者文件，範例全部實際執行 | 完成。七份文件 |
| 6 | 全套驗證、版本、報告 | 完成 |

## 1. 現在別人拿到什麼

`dist/` 裡的檔案：

| 檔案 | 用途 |
|---|---|
| `qsql-0.13.0-cp39-abi3-win_amd64.whl` | Windows x64 |
| `qsql-0.13.0-cp39-abi3-manylinux2014_x86_64...whl` | Linux x64（glibc 2.17 以上） |
| `qsql-0.13.0-cp39-abi3-manylinux2014_aarch64...whl` | Linux arm64（沒有在實機上執行過） |
| `qsql-0.13.0.tar.gz` | 原始碼套件，其他平台用（需要 Rust） |
| `qsql-server-windows-x64.exe`、`qsql-server-linux-x86_64` | server 模式的執行檔（Linux 版需要 glibc 2.34 以上） |

一個 wheel 適用 Python 3.9 以上的所有版本（之前只有 Python 3.13 能裝）。

用起來是這樣：

```python
import qsql

db = qsql.connect("notes.qsql")
db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept)")
db.executemany("INSERT INTO notes VALUES (?, ?, ?)", [(1, "人事", "颱風來襲時停班停課的標準")])
for id, score in db.execute("SELECT id, score FROM retrieve(notes_ri, text => ?) WHERE dept = ? LIMIT 5", ("停班停課", "人事")):
    print(id, score)
```

E12 以前要寫 `qsql.Database.create(path, 0, [], "zh_tw", "tenant")`，查詢結果是一個 JSON 字串。那個底層介面還在（驗收測試用的就是它）。

## 2. 三個安全問題

這三個都不是 Linux 才有的問題，是原本就在、只是之前的用法碰不到。

### 2.1 多個執行緒共用資料庫時，寫入會混進別人的交易

之前一個資料庫只有一個「目前的交易」，誰呼叫就算誰的。執行緒 A 開了交易還沒提交時，執行緒 B 的 `INSERT` 會直接加進 A 的交易，立刻回報成功。A 回滾，B 的資料就跟著消失。Python 的網站後端常用執行緒池，這個情況很容易發生。

現在：

- 交易屬於開啟它的執行緒。
- 別的執行緒的寫入會等它結束（預設最多 5 秒，逾時丟 `BusyError`）。
- 別的執行緒的查詢不必等，讀到的是已提交的資料。
- 查詢之間也不再互相排隊。之前每個 SQL 查詢都握著交易的鎖，多個執行緒的查詢其實是一個一個跑。

### 2.2 同一個檔案可以被開兩次

之前沒有任何保護。兩個行程開同一個檔案，各寫各的日誌，檔案就壞了。現在第二個開啟者會被明確拒絕。行程結束（包含當掉）時鎖定自動解除，複製檔案做備份不受影響。

同一個行程裡用 `qsql.connect()` 開同一個檔案多次沒有問題：拿到的是同一個開啟中的資料庫。在 notebook 裡重跑開檔那一格不會出錯。

### 2.3 持續有寫入時，世代可能永遠切換不了

E11 的 `SWITCH` 要求新世代「一個等待向量的 chunk 都沒有」。只要寫入不停，背景總是慢一步，這個時機可能永遠等不到。Windows 上的測試剛好趕得上，Linux 上第一次跑就卡住，才發現這件事。

現在 `SWITCH` 會把剩下的少量 chunk（最多 256 個）當場算完再切換。

## 3. 其他做了什麼

- **https 的模型端點**。憑證依作業系統的信任清單驗證，包含管理員加入的公司 CA；也可以指定內建清單或一個 PEM 檔（私有 CA）。連線保留重用。`HTTPS_PROXY` 與 `NO_PROXY` 有效，但本機的端點一律不走代理。可以加自訂標頭（有些服務把金鑰放在 `api-key`）。
- **SQL 的參數可以寫 `?`**，和 Python 其他資料庫的寫法一樣。
- **例外類別**：`qsql.InvalidError`、`BusyError` 等，同時也是原本丟的 `ValueError`／`RuntimeError`，舊程式不必改。
- **第三方授權清單**：`engine/THIRD-PARTY.md`，91 個套件，都是寬鬆授權。

## 4. 文件

| 文件 | 內容 |
|---|---|
| `README.md` | 這是什麼、安裝、五分鐘上手 |
| `docs/retrieval.md` | 檢索索引、`retrieve()`、過濾與 join、權限、混合檢索、近似、為什麼查不到 |
| `docs/embedding.md` | Python 函式與 HTTP 端點、同步與背景、換模型不停機 |
| `docs/sql.md` | SQL 語法參考與不支援的部分 |
| `docs/python.md` | Python 介面 |
| `docs/server.md` | server 模式 |
| `docs/operations.md` | 檔案、備份、記憶體預算、版本相容 |

**每個範例都實際執行過。** `docs/check_examples.py` 把文件裡的 Python 與 SQL 區塊照順序跑一遍，印出來的內容和文件裡寫的逐行比對；server 那份會真的啟動 `qsql-server`。這個檢查也放進了測試，文件和程式不一致時測試會失敗。

**這個檢查第一次跑就抓到我在 E11 寫錯的東西。** E11 的報告與說明文件，還有我當時給您的摘要，都寫了 `SELECT * FROM retrieval_indexes()`。這個寫法引擎不接受，正確的是 `SELECT retrieval_indexes()`。E11 的報告與 `engine/README.md` 已經改正。

## 5. 驗證

| 執行 | Windows | Linux（WSL2，Ubuntu 24.04） |
|---|---|---|
| 引擎測試 | 103 個通過 | 103 個通過 |
| Python 介面與文件範例（17 個） | Python 3.9、3.12、3.13 都通過 | Python 3.9、3.12 都通過 |
| 從原始碼套件安裝 | | 通過 |
| 測試工具自己的測試 | 20 個通過 | 20 個通過 |
| smoke，三個受測系統 | 都跑完 | 都跑完 |
| 和 SQLite 的對照，137,354 個敘述 | 不一致 0 個 | 不一致 0 個 |
| standard 層記憶體（上限 102.4 MB） | 84.3／89.5 MB | |

逐項比對（每組 45 項檢查）：

- 嵌入式對 server：差異 0 項。
- E12 對 E13（`qsql` 與 `qsql-table`）：差異 0 項。
- Windows 對 Linux（三個受測系統）：差異 0 項。

其他：

- 多執行緒的測試做了反向驗證：把「交易屬於執行緒」暫時關掉，四個測試全部失敗；還原後通過。
- 0.11.0、0.12.0、0.13.0 互開對方的檔案，四個方向答案逐位元相同。
- 效能沒有變：E12 與 E13 的執行檔同一個工作階段輪流跑，沒有寫入時的查詢 0.87 對 0.86–0.92 ms，每筆提交後查一次 0.94–0.95 對 0.94–0.97 ms，提交 1.57 對 1.57–2.11 ms。

## 6. 沒有做到的，以及需要您決定的

**沒有驗證到的平台：**

- **macOS 沒有建置也沒有測試過。** 這台機器沒有 macOS。我寫了 CI 設定檔 `.github/workflows/wheels.yml`（Windows、Linux、macOS 的測試與 wheel），但專案還沒有 GitHub 儲存庫，所以它一次都沒有執行過，第一次跑時多半要調整。
- Linux arm64 的 wheel 只建置，沒有執行過。
- Linux 只在 WSL2 上跑過。wheel 確認只用到 glibc 2.17 的符號，但沒有在舊系統的實機上裝過。

**需要您決定的：**

1. **授權。** 套件資訊從早期就標 Apache-2.0，那是我當時填的，您沒有確認過。專案裡還沒有 LICENSE 檔。對外發佈之前請決定授權。
2. **發佈。** wheel 放在 `dist/`，沒有上傳到 PyPI，也沒有建立 GitHub 儲存庫。這兩件事都是對外的動作，要用您的帳號，我沒有做。`qsql` 這個名稱在 PyPI 上是否可用，我沒有查。

**我在這台機器上裝的東西**（都在 WSL Ubuntu 的使用者目錄，沒有用 sudo）：Rust 工具鏈、uv、建置用的虛擬環境，以及原始碼的複本 `~/qsql`。移除方式：`rustup self uninstall`，再刪掉 `~/qsql`、`~/.local/bin/uv`、`~/.local/bin/uvx`。

**功能上還沒做的：**

- 系統函式（`retrieval_indexes()`、`tables()`）不能放在 `FROM` 裡挑欄位或過濾。
- server 沒有驗證也沒有 TLS，只適合本機或放在反向代理後面。
- 先前報告列的項目不變：設了記憶體預算又邊寫邊查時比較慢、不設預算時每個問句第一次問比較慢、`CREATE RETRIEVAL INDEX` 是一筆提交回填、AT-5 不支援、檔案不會縮小、standard 層 AT-1 等您說可以再跑。

## 7. 下一步的建議

1. **決定授權，把專案放上 GitHub 跑 CI。** macOS 與 arm64 要靠它才驗證得到；之後才談得上發佈到 PyPI。這一步要您先決定。
2. **預算下的小筆寫入**（E12 報告的第 2 項）：罕見詞的變動先記在記憶體。影響「設了預算又邊寫邊查」的使用者。
3. **系統函式放進 `FROM`**，以及 **server 的驗證與 TLS**。
4. **評測即資料**（AT-5）。

在您決定第 1 項之前，我可以先做第 2 或第 3 項。

## 8. 檔案位置

- 發佈檔案：`dist/`。
- 文件：`README.md`、`docs/`；檢查程式 `docs/check_examples.py`。
- 程式：`engine/crates/qsql-core/src/db.rs`（交易的擁有者、`catch_up`）、`src/store/io.rs`（檔案鎖定）、`src/retrieval.rs`（HTTP 用戶端）、`src/sql/parse.rs`（`?` 參數）；`engine/crates/qsql-py/`（`python/qsql/` 是上層介面，`src/lib.rs` 是原生模組）。
- 測試：`tests/threads.rs`、`tests/https.rs`、`crates/qsql-py/tests/`。
- CI 設定（未執行）：`.github/workflows/wheels.yml`。
- 執行結果：`harness/runs/e13-smoke`、`e13-linux`、`e13-standard`、`e13-sqlfuzz.json`。

## 發佈前的修正（2026-12-02）

提交到 GitHub 之前的驗證，用從暫存檔案重新建置的套件照 README 實際操作，發現背景執行緒與 `embed_pending()` 會把同一批 chunk 各送一次給模型：300 列送了 600 段文字，server 上的 `SELECT embed_pending()` 也一樣。查詢結果是對的，所以本報告的測試都沒有抓到，但付費的 embedding API 會收兩次錢。

已修正（`engine/crates/qsql-core/src/db.rs` 的 `embed_batch`：同一個索引同時只有一個執行緒在算），並加上測試 `tests/generations.rs` 的 `embed_pending_and_the_background_thread_send_each_chunk_once`。修正後，同樣的操作 300 列送 300 段文字，server 上 3 列送 3 段。

第二次驗證另外發現：模型故障（例如 HTTP 429 或 503）時，一次 `embed_pending()` 送出 260 個請求，因為整批失敗後會逐段重試、每段一個請求。已改成先試分散的三段，都失敗就當成模型的問題、其餘留到下一輪（`embed_batch`），並加上測試 `tests/retrieval.rs` 的 `a_model_that_answers_nothing_is_not_asked_once_per_text`。同時 `qsql-server --embedder` 不再接受空白的名稱或模型名稱。

第三次驗證發現上一項修正的副作用：試的三段固定是第一段、中間、最後一段，模型拒絕的文字剛好落在這三個位置、又沒有別的文字在等時，每一輪都被當成模型故障，同一批模型算得出來的文字永遠不會算（64 段裡三段被拒絕時，改版前算出 61 段，改版後 0 段）。已改成每一輪換位置，並加上測試 `tests/retrieval.rs` 的 `rejected_texts_where_the_probes_look_do_not_keep_the_others_waiting`。第四次驗證發現只在同一次開檔內換位置還不夠：開檔、呼叫一次 `embed_pending()`、關檔的排程程式，每次都從同一個位置試起，連跑五次都還在等。現在每次開檔的起點是隨機的，同一個測試也涵蓋每輪重新開檔的情況。引擎測試因此是 106 個（本報告寫的是 103 個）。

這幾次驗證在操作中還看到四件和當次改動無關的事，之後一併修正：

- **模型沒有回應時，只給文字的查詢直接失敗**。現在改用全文回答，結果的 `fallback` 說明原因；明寫 `mode` 的查詢照舊失敗，模型設定錯誤（維度不對）也照舊失敗。
- **提交失敗的訊息一律寫「交易仍然開著」**，但單一敘述與 `with db.transaction()` 其實已經取消；`executemany()` 則真的把交易留給沒有開交易的人；server 上不帶 session 的 `BEGIN ... COMMIT` 請求失敗後，整個資料庫的寫入都得到 409，只能重啟。現在這幾種情況都會取消交易，訊息照實寫；自己開的交易維持開啟。
- **`qsql-at bench` 遇到打錯的系統名稱、沒準備的資料、沒有結果的報告時印出錯誤堆疊**。現在說明缺什麼、該先執行什麼。
- **公開的 `eval/` 檔案裡是寫下它們的那台機器的絕對路徑**，資料集描述檔因此只能在那台機器上用。描述檔改成相對路徑（以描述檔所在的目錄為準），文件與工具裡的路徑改成從儲存庫根目錄算起；`embed.py` 不再把模型快取指到一個固定的磁碟位置，改由 `HF_HOME` 決定。

上面的修正當時留下兩個沒解決的問題，之後補上：

- **一批文字幾乎每段都被模型拒絕時，要等好幾分鐘才分得出來**（64 段裡 62 段被拒絕，實測 240 秒後仍在等）；被拒絕的文字佔滿佇列最前面時，後面的文字永遠輪不到。現在單獨試的幾段都失敗時，引擎請模型算一個單字 `hello`：算得出來就表示模型正常，這一批逐段試完、算不出來的標成失敗；算不出來才當成模型的問題。同樣的情況一輪就分完。
- **模型故障期間，每個查詢都先問模型一次**，端點不回應時每個查詢都要等到逾時（預設 120 秒）。現在模型的錯誤分成兩種：「沒有回應」（連不上、逾時、HTTP 408／429／502／503／504）和其他。沒有回應之後的一小段時間（1 秒起，連續失敗就加倍，最長 30 秒），查詢不再去問模型，直接用全文回答；查詢的問句另有較短的逾時（`query_timeout`，預設 10 秒）。
- 同一個區分也用在背景補算：得到「沒有回應」時這一輪不再多問，而且不會把文字標成失敗。原本被限流（429）的大量匯入會留下一堆其實算得出來的失敗段落。

引擎測試因此是 109 個。細節與測試見 `engine/README.md`（E13 一節）與 `harness/README.md`。
