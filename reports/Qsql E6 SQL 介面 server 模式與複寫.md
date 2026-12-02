# Qsql E6：SQL 介面、server 模式與複寫

- 日期：2026-11-06。
- 範圍：重新評估報告第 8 節的 E6：(1) SQL 介面；(2) server 模式；(3) 複寫。驗收是規格 AT-7 P1「同一個檔案在嵌入式與 server 模式的結果相同」。
- 引擎說明：`engine/README.md`（「SQL 介面」與「Server 模式與複寫」兩節）；qsql 0.5.0，檔案格式仍是 `qsql-e5/1`：E6 沒有改檔案格式，只在同一個引擎上加介面。
- 使用者決定跳過 E5.5（詞典上磁碟、增量快照），E5 報告第 5 節的限制仍在。

## 1. 結論

| 目標 | 結果 |
|---|---|
| SQL 介面 | 做到。一個和引擎契約一對一的方言：`PUT DOCUMENT`、`GRANT`、`SET MEMBERSHIP`、`SELECT ... FROM retrieve(...) WHERE ... AS PRINCIPAL ... FETCH [APPROX] FIRST n ROWS ONLY`、`EXPLAIN`、`WHY NOT`、狀態函式。沒寫 `FETCH APPROX` 就是精確；過濾與主體在每個通道挑候選前生效；規劃不了的形狀是帶位置的錯誤 |
| server 模式 | 做到。`qsql-server`：HTTP/JSON、多資料庫、寫交易綁定 session、每個資料庫一次一個請求；沒有外部相依 |
| 複寫 | 做到基本型。primary 保留已提交的日誌區段，副本從檔案複本啟動、拉取並套用每個框，和 primary 做同樣的衍生；副本唯讀、可查詢；測試在 primary 多次 checkpoint 後逐項相同 |
| AT-7 P1 嵌入式與 server 一致 | 通過（smoke 層）。`qsql-at at7-p1` 比對兩份報告的 45 項檢查：狀態、違規數、案例數全部相同（AT-1 的查詢次數不比，因為 kill 落在提交中時是否落地取決於時機，之後的工作負載跟著不同）。第一次比對找出一個真差異：斷電模擬只在嵌入式跑過，server 回「未執行」；補上 `POST /powercut` 端點後兩邊都跑、都通過 |

## 2. 設計

### 2.1 SQL（`src/sql.rs`）

- 詞法與語法手寫（遞迴下降），約 900 行；錯誤附位元組位置。
- `retrieve(mode => 'lexical'|'dense'|'hybrid', text => ..., vector => $n | [..], fusion => rrf | rrf(k) | linear | linear(w) | calibrated, window => n)` 對應 `Query`；`WHERE` 轉成引擎的過濾 JSON（`eq/ne/lt/le/gt/ge/in/and/or/not`，欄位含 `tenant`）；`FETCH APPROX (r)` 對應 `approx`。
- 結果欄位固定（rank、chunk_id、doc_id、version、score、details、text），每個敘述回 `Rows{columns, rows, strategy, plan, eligible, estimated_recall}`。
- `writes(text)` 讓 server 不解析語意也能分辨「會動寫交易的敘述」。

### 2.2 server（`crates/qsql-server`）

- 自寫的最小 HTTP/1.1：讀 request line、標頭、`Content-Length` 的 body，回 JSON，`Connection: close`；每個連線一個執行緒。
- 每個資料庫一個 `Slot{db, owner}`：請求序列化；`BEGIN` 的 session 成為 owner，直到交易結束；其他 session 的寫入 409、讀取照常。
- 錯誤碼：400（輸入）、404、409（交易被占、資料庫已存在）、500（儲存）。

### 2.3 複寫

- 引擎：`Options.log_retain_bytes` 讓 checkpoint 不釋放最近的日誌區段（本次執行期間；目錄裡仍標為可用，重開後就不保留）；`Database::log_since(csn)` 從保留的區段讀出 csn 之後的框（鏈 CRC 逐框驗證）；`apply_log(csn, payload)` 在副本上寫入自己的日誌並套用，csn 必須是下一個；`read_only` 拒絕副本自己的交易。
- 副本行程：`GET /db/NAME/log?after=csn` 輪詢；`retained: false` 時停下並要求重新複製檔案。
- 因為指派分區、分裂與合併都是從狀態確定性地導出（E5），副本的近似答案和 primary 逐筆相同，`tests/replica.rs` 直接比對 hybrid 查詢的結果。

## 3. 驗收

- 引擎測試：lib 35（含 SQL 2）、ann 6、core 7、dst 2、hybrid 4、replica 2，全部通過。
- server 端對端（`scratchpad/server_smoke.py`，手動）：建立、腳本交易、session 互斥（B 的寫入 409、讀取 200）、hybrid 查詢、WHY NOT、錯誤訊息、日誌輸出、副本從檔案複本追到 csn 18 並給出相同答案、副本拒絕寫入。
- smoke 套件（嵌入式 `harness/runs/e6-smoke/`）：AT-1 0 違規（10 個 kill 點、30 個斷電點）、AT-2、AT-3 999/999、AT-6、AT-7 P5、AT-8 全部通過。
- smoke 套件（server 模式 `qsql-http`，`harness/runs/e6-smoke/`）：和嵌入式逐項相同的結果：AT-1 0 違規、10 個 kill 點（driver 與 server 一起被 kill -9，重啟後狀態等於最後確認的提交）、28,729 次查詢；AT-2 0 外洩 0 短缺；AT-3 999/999；AT-6 18/18；AT-7 P5 通過；AT-8 960/960。時間是嵌入式的 5–10 倍（AT-1 210 秒對 21 秒），因為每個操作與查詢都是一次 HTTP 來回與 JSON 編解碼。
- AT-7 P1（`qsql-at at7-p1`，`harness/runs/e6-smoke/at7-p1.json`）：45 項檢查無差異。中途發現的差異有兩種：(1) C2 斷電模擬在 server 模式原本是「未執行」，因為模擬器只有 Python 綁定能呼叫，加了 `POST /powercut` 後 server 行程內跑同一套，30 個點 0 違規；(2) AT-1 的 P3 查詢次數 28,729 對 28,562，因為 10 個 kill 點裡「提交中」的結果不同（嵌入式 2 筆落地，server 2 筆落地 2 筆回滾），後續工作負載分岔。後者是測試設計上的時機差異，不是兩種模式的行為差異，比對工具因此不比 AT-1 的查詢次數。
- standard 層 AT-1（10 萬次操作、100 個 kill 點、300 個斷電模擬點）：2026-11-06 凌晨兩次啟動都被 Claude Code 因系統記憶體不足停掉（其他程式占用：WSL 4.6 GB、Java 1.7 GB、Node 1.3 GB），每次跑到一半（約 40 分鐘）；smoke 層的 AT-1（嵌入式與 server 模式各一次，含 30 個斷電點）通過。要補跑請在機器閒置時說一聲，約一小時。

## 4. 已知限制

- server 每個資料庫一次處理一個請求，讀取不並行；沒有 TLS、認證、速率限制，只該綁 127.0.0.1 或放在反向代理之後。
- 複寫的日誌保留只在執行期間，沒有初始同步串流、沒有故障轉移與提升；副本落後就重新複製檔案。
- SQL 只涵蓋引擎的模型：沒有一般資料表、join 與投影，結果欄位固定，沒有 Arrow 格式。（E7 補上了一般資料表、join 與投影，見 `reports/Qsql E7 關聯式資料表與檢索 join.md`；Arrow 仍未做。）
- 格式升級（AT-7 P3）仍未做。

## 5. 下一步

- E5.5 的項目（詞典與每詞 meta 上磁碟、增量快照）仍是真實語料在預算內的前提。
- server：讀取並行（狀態的讀鎖本來就允許）、初始同步串流、副本提升；Arrow 結果格式與 ADBC。
- SQL：文件資料表與 join、`CREATE RETRIEVAL INDEX` 的宣告式介面、MCP 的型別化 `search` 工具。
