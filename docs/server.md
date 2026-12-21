# server 模式

<!-- needs: qsql-server -->

`qsql-server` 把同一個引擎放在 HTTP 後面。檔案格式和嵌入式完全相同：同一個檔案可以先用 Python 直接開，之後交給 server（反過來也可以），也可以同時：server 開著的檔案，同一台機器上的 Python 程式也可以開來讀寫，雙方的提交彼此都讀得到。

什麼時候用它：

- 多台機器要共用一個資料庫（同一台機器上的多個行程可以直接開同一個檔案）。
- 從沒有嵌入介面的語言存取。Node.js 與 C（以及能呼叫 C 函式庫的語言）可以直接嵌入，見 [Node.js 介面](node.md)與 [C 介面](c.md)。
- 需要唯讀的副本。

## 啟動

執行檔附在 GitHub 的 [Releases](https://github.com/kaikaichumi/qsql/releases) 頁面，每個版本有 Windows、Linux 與 macOS 的壓縮檔。也可以從原始碼建置：在 `engine/` 目錄下執行 `cargo build --release -p qsql-server`。

```powershell
qsql-server --data-dir data --port 7433
```

| 參數 | 預設 | 說明 |
|---|---|---|
| `--data-dir 目錄` | `qsql-data` | 資料庫 `NAME` 就是這個目錄下的 `NAME.qsql` |
| `--host 位址` | `127.0.0.1` | 監聽的位址 |
| `--port 埠號` | `7433` | |
| `--memory-budget 大小` | 1 GiB | 每個資料庫的記憶體預算：位元組數、`512M`、`4G` 這樣的寫法，或 `unlimited`（不設上限）。機器的記憶體不到 4 GiB 時，預設是四分之一。開了幾個資料庫，總量就是幾份。見[維運](operations.md#記憶體預算) |
| `--checkpoint-bytes 位元組` | 64 MiB | 日誌累積多少就自動 checkpoint |
| `--log-retain 位元組` | 0 | checkpoint 之後替副本保留多少日誌；有副本時一定要設 |
| `--session-timeout 秒數` | 60 | 開著交易的 session 超過這麼久沒有送出請求，就視為已經消失：別的 session 要寫入時，它的交易會被取消。0 表示永遠不取消（見 [session 與交易](#session-與交易)） |
| `--embedder 名稱,維度,網址` | | 註冊一個 HTTP embedding 端點，可以重複。`名稱=模型` 表示索引用「名稱」、送給端點的模型名稱是「模型」 |

和 embedding 端點有關的環境變數：`QSQL_EMBEDDER_KEY`（以 Bearer 送出的金鑰）、`QSQL_EMBEDDER_CA`（`system`、`bundled` 或 PEM 檔的路徑）、`QSQL_EMBEDDER_TIMEOUT`（一次呼叫的秒數，預設 120）、`QSQL_EMBEDDER_QUERY_TIMEOUT`（查詢的問句那一次的秒數，預設 10）、`HTTPS_PROXY`／`NO_PROXY`。意思和 [embedding 模型](embedding.md)相同。

**server 沒有驗證，也沒有 TLS。** 預設只監聽本機。要讓別台機器連，請放在會做驗證與 TLS 的反向代理後面，不要直接對外。

## HTTP 介面

所有請求與回應都是 JSON。下面的範例用 Python 的標準程式庫；任何能送 HTTP 的工具都可以。

```python
import json
import urllib.error
import urllib.request

SERVER = "http://127.0.0.1:7433"

def call(method, path, body=None, session=None):
    headers = {"Content-Type": "application/json"}
    if session:
        headers["X-Qsql-Session"] = session
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(SERVER + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(request) as response:
            return response.status, json.load(response)
    except urllib.error.HTTPError as e:
        return e.code, json.load(e)
```

| 請求 | 作用 |
|---|---|
| `GET /health` | server 是否活著，以及已開啟的資料庫 |
| `GET /db` | 資料目錄裡有哪些資料庫 |
| `POST /db/NAME` | 建立資料庫 `NAME`（名稱是英數、底線、連字號，最長 64 個字） |
| `POST /db/NAME/sql` | 執行 SQL |
| `GET /db/NAME/status` | 資料庫的狀態 |
| `GET /db/NAME/log?after=CSN` | 給副本用：這個提交序號之後的日誌 |

建立資料庫。只用資料表與檢索索引時，`dim` 給 0：

```python
print(call("POST", "/db/kb", {"dim": 0}))
```

```output
(201, {'ok': True, 'database': 'kb', 'format': 'qsql-e14/1'})
```

執行 SQL。`sql` 可以有多個敘述。`params` 是參數：寫成 `?` 或 `$1` 時是陣列；寫成 `:名稱`、`@名稱`、`$名稱` 時是物件，鍵是名稱本身（不含 `:`）。回應的 `results` 每個敘述一項：

```python
status, answer = call("POST", "/db/kb/sql", {"sql": """
    CREATE TABLE notes (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, body TEXT);
    CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept);
    INSERT INTO notes VALUES (1, '人事', '颱風來襲時停班停課的標準'), (2, '財務', '營業稅申報期限')
"""})
print(status, [r["columns"] for r in answer["results"]])

status, answer = call("POST", "/db/kb/sql", {
    "sql": "SELECT id, body FROM retrieve(notes_ri, text => ?) WHERE dept = ? LIMIT 5",
    "params": ["停班停課", "人事"],
})
print(status, answer["results"][0]["rows"], answer["results"][0]["eligible"])
```

```output
200 [['ok'], ['ok'], ['rows_affected']]
200 [[1, '颱風來襲時停班停課的標準']] 1
```

```python
status, answer = call("POST", "/db/kb/sql", {
    "sql": "SELECT id FROM notes WHERE dept = :dept OR body LIKE :word ORDER BY id",
    "params": {"dept": "財務", "word": "%颱風%"},
})
print(status, answer["results"][0]["rows"])
```

```output
200 [[1], [2]]
```

參數與結果的值：

| JSON | SQL |
|---|---|
| `null`、布林、數字、字串 | `NULL`、`BOOLEAN`、`INTEGER` 或 `REAL`、`TEXT` |
| 數字的陣列 | `VECTOR` |
| `{"$blob": "base64"}` | `BLOB` |
| 其他的陣列或物件 | `JSON` |

錯誤的回應是 `{"error": "訊息"}`，狀態碼：

| 狀態碼 | 意思 |
|---|---|
| 400 | 敘述或輸入有問題；或這個 session 的交易因為太久沒有請求，已經被取消 |
| 404 | 沒有這個資料庫或路徑 |
| 409 | 另一個 session 佔著寫入交易，或資料庫已存在 |
| 500 | 檔案讀寫失敗 |

```python
print(call("POST", "/db/kb/sql", {"sql": "SELECT * FROM missing"}))
```

```output
(400, {'error': 'invalid input: sql: no such table: missing'})
```

一個請求裡的敘述依序執行，遇到錯誤就停；錯誤之前已經各自提交的敘述不會取消。要一起成功或一起取消，請包在 `BEGIN ... COMMIT` 裡。

## session 與交易

交易跨多個請求時，每個請求帶同一個 `X-Qsql-Session` 標頭，值由您自己決定（例如一個隨機字串）：

```python
print(call("POST", "/db/kb/sql", {"sql": "BEGIN; INSERT INTO notes VALUES (3, '資訊', '遠距辦公的資安規範')"}, session="s1")[0])

# 別的 session：讀到的是已提交的資料；寫入會得到 409
print(call("POST", "/db/kb/sql", {"sql": "SELECT count(*) FROM notes"}, session="s2")[1]["results"][0]["rows"])
print(call("POST", "/db/kb/sql", {"sql": "INSERT INTO notes VALUES (4, '資訊', 'x')"}, session="s2"))

print(call("POST", "/db/kb/sql", {"sql": "COMMIT"}, session="s1")[0])
print(call("POST", "/db/kb/sql", {"sql": "SELECT count(*) FROM notes"}, session="s2")[1]["results"][0]["rows"])
```

```output
200
[[2]]
(409, {'error': 'another session holds the write transaction'})
200
[[3]]
```

- 不帶標頭時，`BEGIN ... COMMIT` 必須在同一個請求裡。請求結束時交易還開著（沒有寫 `COMMIT`、中途有敘述失敗、或 `COMMIT` 失敗），server 會取消這筆交易並回報錯誤，什麼都不寫入：

```python
status, answer = call("POST", "/db/kb/sql", {"sql": "BEGIN; INSERT INTO notes VALUES (9, '資訊', '新的一列'); INSERT INTO notes VALUES (1, '人事', '主鍵重複'); COMMIT"})
print(status, answer["error"])
print(call("POST", "/db/kb/sql", {"sql": "SELECT count(*) FROM notes"})[1]["results"][0]["rows"])
```

```output
400 UNIQUE constraint failed: notes.id; the transaction was rolled back (the request names no X-Qsql-Session that could continue it)
[[3]]
```

- 每個資料庫一次處理一個請求；不同的資料庫可以同時處理。

**設定也屬於 session。** `PRAGMA foreign_keys` 這類設定與 `changes()`、`last_insert_rowid()`，帶同一個 `X-Qsql-Session` 的請求共用。不帶標頭的請求每次都是新的 session，設定從預設開始：外鍵的檢查是開的（SQLite 預設是關的）。每個資料庫記得最近用過的 1,024 個 session 的設定，更早的 session 下一次請求時從預設開始。

```python
call("POST", "/db/kb/sql", {"sql": "PRAGMA foreign_keys = OFF"}, session="s4")
print(call("POST", "/db/kb/sql", {"sql": "PRAGMA foreign_keys"}, session="s4")[1]["results"][0]["rows"])
print(call("POST", "/db/kb/sql", {"sql": "PRAGMA foreign_keys"})[1]["results"][0]["rows"])
```

```output
[[0]]
[[1]]
```

### 開了交易就消失的 session

用戶端在 `BEGIN` 之後、`COMMIT` 之前當掉，它的交易沒有人能結束。server 的處理方式：開著交易的 session 超過 `--session-timeout` 秒（預設 60）沒有送出任何請求，而別的 session 這時要寫入，就取消那筆交易，讓寫入進行。沒有人要寫入時，交易會一直留著。（這份文件的範例執行時，server 以 `--session-timeout 3` 啟動。）

```python
import time

print(call("POST", "/db/kb/sql", {"sql": "BEGIN; INSERT INTO notes VALUES (5, '資訊', '沒有人會提交的一列')"}, session="s3")[0])
time.sleep(3.5)                                # s3 的用戶端當掉了，沒有再送出請求

# 超過逾時之後，別的 session 的寫入不再得到 409
print(call("POST", "/db/kb/sql", {"sql": "INSERT INTO notes VALUES (6, '資訊', '別的 session 的寫入')"}, session="s2")[0])

# s3 如果回來，第一個請求會被告知交易已經取消，這個請求不會執行
status, answer = call("POST", "/db/kb/sql", {"sql": "INSERT INTO notes VALUES (7, '資訊', '以為還在交易裡'); COMMIT"}, session="s3")
print(status, answer["error"].split(":")[0])
print(call("POST", "/db/kb/sql", {"sql": "SELECT id FROM notes ORDER BY id"})[1]["results"][0]["rows"])
```

```output
200
200
400 this session's transaction was rolled back
[[1], [2], [3], [6]]
```

- 被取消的交易什麼都不會寫入。原本的 session 只會被告知一次，之後可以重新 `BEGIN`。
- 只有那個 session 自己的請求算數（讀取也算）；別的 session 的請求不會讓它的交易留得更久。
- 交易中間需要停頓比較久（例如等人操作）時，把 `--session-timeout` 設大，或設成 0 關掉；關掉之後，消失的 session 會一直佔著寫入交易，直到 server 重新啟動。
- 用戶端在錯誤時仍然應該自己送出 `ROLLBACK`，別人才不必等到逾時。

## embedding 模型

server 上的模型只能是 HTTP 端點，啟動時用 `--embedder` 指定：

```powershell
$env:QSQL_EMBEDDER_KEY = "sk-..."
qsql-server --data-dir data --embedder bge-m3,1024,http://127.0.0.1:11434/v1/embeddings --embedder docs=text-embedding-3-small,1536,https://api.example.com/v1/embeddings
```

之後索引就可以宣告 `EMBED WITH 'bge-m3'` 或 `EMBED WITH 'docs'`。（這份文件的範例執行時，server 註冊了一個八維的模型 `local`。）

```python
status, answer = call("POST", "/db/kb/sql", {"sql": """
    ALTER RETRIEVAL INDEX notes_ri REBUILD EMBED WITH 'local' ASYNC;
    SELECT embed_pending();
    ALTER RETRIEVAL INDEX notes_ri SWITCH;
    SELECT retrieval_indexes()
"""})
last = answer["results"][-1]
print(status, [dict(zip(last["columns"], row))["role"] for row in last["rows"]])
```

```output
200 ['serving', 'previous']
```

模型沒有回應時，只給文字、沒有寫 `mode` 的查詢改用全文回答，那個敘述的結果會多一個 `fallback` 欄位說明原因；同步索引的寫入則失敗、什麼都不寫入（見 [embedding 模型](embedding.md)）。同一個資料庫的請求是一個接一個處理的，所以查詢等模型的時間有上限（`QSQL_EMBEDDER_QUERY_TIMEOUT`），而且模型沒有回應之後的一小段時間，查詢不會再去問它。同步索引的寫入則會等模型到 `QSQL_EMBEDDER_TIMEOUT` 為止，這段時間同一個資料庫的其他請求都在排隊：端點可能不回應時，把它設短，或改用 `ASYNC` 的索引。

## 檔案大小

刪除或改寫資料釋出的空間留在檔案裡重用。嵌入式用法在關閉檔案時會順便把檔案縮小，server 不會：它一直開著檔案，停止的方式是結束行程。要縮小請送 `VACUUM`，其他請求會等它做完（細節見[維運](operations.md#檔案大小)）。

```python
status, answer = call("POST", "/db/kb/sql", {"sql": "VACUUM"})
print(status, answer["results"][0]["columns"])
```

```output
200 ['freed_bytes']
```

副本的檔案是副本自己的：對副本送 `VACUUM`，縮小的是副本的檔案。

## 副本

副本是另一個 `qsql-server` 行程，持續從主要的 server 拉日誌並套用。副本只能讀。

```powershell
# 主要的 server：保留 256 MB 的日誌給副本
qsql-server --data-dir data --port 7433 --log-retain 268435456

# 副本：先把主要 server 的檔案複製一份當起點，再啟動
Copy-Item data\kb.qsql replica\kb.qsql
qsql-server --data-dir replica --port 7434 --replica-of http://127.0.0.1:7433 --db kb
```

- 副本不需要 embedding 模型：向量隨日誌一起過來。
- 副本開著的檔案，同一台機器上的別的行程可以開來讀，不能寫入（會得到錯誤）：副本的提交只從主要 server 來。副本結束之後就可以寫入了。
- 主要 server 的檔案也可以被同一台機器上的別的行程寫入：那些提交一樣會傳給副本，`--log-retain` 對它們一樣有效。
- 副本與主要 server 請用同一個版本的 `qsql-server`。副本是從主要 server 的檔案複本開始的，而 0.14.0 寫過的檔案，0.13.0 以前的版本打不開。升級時兩邊都換成新版，再重新複製一份檔案給副本。
- 副本落後太多、主要 server 已經不保留那段日誌時，副本會結束（結束碼 2）並要求重新複製檔案。
- 副本自己的 `--port` 被別的程式佔用時，副本會印出原因並結束（結束碼 1），和主要 server 一樣。0.13.0 的副本這時會留著繼續拉日誌，但沒有人連得上它。
- 主要 server 重新啟動之後，副本自己接著跟，不需要處理：重啟後的主要 server 還有最後一次 checkpoint 之後的日誌。只有重啟的當下落後到那次 checkpoint 之前的副本（例如主要 server 剛做完 `CHECKPOINT` 或 `VACUUM` 就重啟，副本還沒拉到）會結束並要求重新複製檔案：`--log-retain` 保留的日誌只在執行期間有效。
- 保留的日誌存在主要 server 的檔案裡：檔案會比資料本身多出最多約 `--log-retain` 這麼多，`VACUUM` 不會收回這一段（`freed_bytes` 是檔案實際縮小的量）。重新啟動之後留著的是最後一次 checkpoint 之後的日誌，之後照 `--log-retain` 的上限汰換。
- 要確認副本有沒有跟上，比較兩邊 `GET /db/NAME/status` 的 `csn`。
- 0.13.0 的主要 server 重新啟動之後不再給副本任何日誌，副本停在舊資料而沒有任何訊息。有副本時兩邊都要用 0.14.0；0.14.0 的副本遇到這種主要 server 會在輸出裡說明。
- 副本與主要 server 之間是純 http。
- 沒有自動的故障轉移。
