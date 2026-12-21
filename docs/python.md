# Python 介面

```python
import qsql

print(qsql.__version__, qsql.FORMAT)
```

```output
0.14.0 qsql-e14/1
```

## 開啟：`qsql.connect`

```python
db = qsql.connect("app.qsql")
```

| 參數 | 預設 | 說明 |
|---|---|---|
| `path` | | 資料庫檔案。不存在就建立。`":memory:"` 是只在記憶體裡的新資料庫：不寫磁碟，連線關閉就消失，每次 `connect` 都是另一個 |
| `create` | `True` | 設成 `False` 時，檔案不存在是錯誤 |
| `memory_budget` | `None` | 開啟期間引擎最多用多少記憶體：位元組數，或 `"512M"`、`"4G"` 這樣的寫法；放不下的資料需要時再從檔案讀。不指定時是 1 GiB（機器的記憶體不到 4 GiB 時取四分之一；`qsql.default_memory_budget()` 回傳這個數字）。`"unlimited"` 表示不設上限，讀過的都留在記憶體。見[維運](operations.md#記憶體預算) |
| `analyzer` | `"zh_tw"` | 新檔案預設的斷詞方式（檢索索引可以各自指定） |
| `busy_timeout` | `5.0` | 等待其他執行緒或其他行程的寫入交易最多幾秒，超過就丟 `BusyError` |
| `background` | `True` | 是否由資料庫自己的執行緒補算 `ASYNC` 索引的向量、建置新世代。設成 `False` 時由您呼叫 `embed_pending()` |
| `keep_free_pages` | `False` | 設成 `True` 時，關閉檔案不會順便把它縮小。見[維運](operations.md#檔案大小) |
| `read_only` | `False` | 唯讀開啟：檔案必須存在，一個位元組都不會被寫；會寫入的敘述都丟 `InvalidError`。別的行程也可以同時唯讀開啟，但有人唯讀開著時，誰都不能開來寫入 |

**好幾個行程可以同時開啟同一個檔案**，都可以讀寫，像 SQLite 的 WAL 模式：別的行程佔著寫入交易時，寫入最多等 `busy_timeout` 秒，逾時丟 `BusyError`；查詢不必等。見[維運](operations.md#檔案)。不同機器之間要共用一個資料庫，請用 [server 模式](server.md)。

為標準函式庫 `sqlite3` 寫的程式，請改用 `from qsql import dbapi2 as sqlite3`，見[從 sqlite3 換過來](sqlite3.md)。

**同一個行程裡可以 `connect` 很多次。** 對已經開啟的檔案再 `connect`，得到的是連到同一個資料庫的另一個連線，不會重複開檔。所以在 notebook 裡重跑開檔的那一格、或每個執行緒各自 `connect`，都沒有問題。第一次 `connect` 的選項就是這個資料庫的選項；之後用不同的 `memory_budget` 再開會被拒絕。

```python
again = qsql.connect("app.qsql")
print(again.raw is db.raw)
again.close()
```

```output
True
```

用完呼叫 `close()`，或用 `with`。最後一個連線關閉時，檔案才真的關閉（並寫一個 checkpoint）。

`":memory:"` 不開檔案，每次都是一個新的、只在記憶體裡的資料庫：

```python
with qsql.connect(":memory:") as scratch:
    scratch.execute("CREATE TABLE t (n INTEGER)")
    print(scratch.execute("INSERT INTO t VALUES (1), (2)").rowcount, scratch.path)
```

```output
2 :memory:
```

```python
with qsql.connect("app.qsql") as other:
    other.execute("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, name TEXT, price REAL, data BLOB, emb VECTOR(2), meta JSON)")
```

## 執行：`execute`

```python
result = db.execute("INSERT INTO items (name, price) VALUES (?, ?), (?, ?)", ("筆", 20.0, "紙", 5.5))
print(result.rowcount)

result = db.execute("SELECT id, name, price FROM items WHERE price > ? ORDER BY id", (10,))
print(result.columns)
print(result.rows)
for id, name, price in result:
    print(id, name, price)
```

```output
2
['id', 'name', 'price']
[(1, '筆', 20.0)]
1 筆 20.0
```

| 方法 | 說明 |
|---|---|
| `execute(sql, params=None)` | 執行並回傳最後一個敘述的 `Result`。一段文字可以有多個用 `;` 分開的敘述 |
| `execute_all(sql, params=None)` | 回傳每個敘述各一個 `Result` |
| `executemany(sql, rows)` | 對每一組參數執行一次，全部在同一筆交易裡；回傳改了幾列。不在交易裡時自己開一筆，任何一組失敗或提交失敗就整筆取消 |
| `cursor()` | 一個 PEP 249 樣式的 cursor（`execute`、`fetchone`、`fetchmany`、`fetchall`、`description`），給已經照那個介面寫的程式用 |

參數寫成 `?`（依順序）或 `$1`、`?2`（第幾個），用序列傳入；或寫成具名的 `:名稱`、`@名稱`、`$名稱`，用 `dict` 傳入。一段文字只能用其中一種寫法。

```python
print(db.execute("SELECT name FROM items WHERE price > :min AND name <> :skip", {"min": 1, "skip": "紙"}).rows)
```

```output
[('筆',)]
```

Python 的值對應如下，查詢結果也照這張表轉回來：

| Python | SQL |
|---|---|
| `None` | `NULL` |
| `bool` | `BOOLEAN` |
| `int` | `INTEGER` |
| `float` | `REAL` |
| `str` | `TEXT`（寫進 `JSON` 欄位時當成 JSON 文字解析） |
| `bytes` | `BLOB` |
| 數字的序列（`list`、`tuple`、NumPy 陣列） | `VECTOR`；讀回來是 `list[float]` |
| `dict`、`list`（讀回來時） | `JSON` 欄位的內容。寫入時請用 `json.dumps()` 轉成文字 |

```python
import json

db.execute("INSERT INTO items (name, data, emb, meta) VALUES (?, ?, ?, ?)", ("尺", b"\x00\x01", [0.5, 1.5], json.dumps({"顏色": ["紅", "藍"]})))
print(db.execute("SELECT data, emb, meta FROM items WHERE name = ?", ("尺",)).first())
```

```output
(b'\x00\x01', [0.5, 1.5], {'顏色': ['紅', '藍']})
```

## 結果：`Result`

| 屬性或方法 | 說明 |
|---|---|
| `columns` | 欄位名稱 |
| `rows` | 列的清單，每一列是 tuple。`Result` 本身可以直接 `for`、`len()`、用索引取 |
| `first()` | 第一列，沒有就是 `None` |
| `scalar()` | 第一列的第一個值 |
| `dicts()` | 每一列轉成 `dict` |
| `rowcount` | `INSERT`／`UPDATE`／`DELETE` 改了幾列；其他敘述是回傳的列數 |
| `changes` | `INSERT`／`UPDATE`／`DELETE` 改了幾列；其他敘述是 `None` |
| `lastrowid` | `INSERT` 最後新增那一列的 row id；其他敘述是 `None` |
| `fetchone()`、`fetchmany(size)`、`fetchall()`、`description`、`arraysize` | 給照 PEP 249 寫的程式：像 cursor 一樣一列一列取（不影響 `rows` 與 `for`） |
| `strategy`、`plan`、`eligible`、`estimated_recall` | 查詢裡有 `retrieve()` 時：用了什麼方法、執行計畫、合格的段落數、預估召回。其他時候是 `None` |
| `fallback` | 平常是 `None`。`retrieve()` 因為 embedding 模型沒有回應而改用全文回答時，是說明原因的文字（見 [embedding 模型](embedding.md)） |

```python
print(db.execute("SELECT count(*) FROM items").scalar())
print(db.execute("SELECT name, price FROM items ORDER BY id LIMIT 2").dicts())

result = db.execute("SELECT id FROM items ORDER BY id")
print(result.fetchone(), result.fetchmany(2), result.description[0][0])
```

```output
3
[{'name': '筆', 'price': 20.0}, {'name': '紙', 'price': 5.5}]
(1,) [(2,), (3,)] id
```

## 交易與執行緒

沒有開交易時，每個敘述各自提交。

```python
with db.transaction():                      # 區塊正常結束就提交，丟出例外就全部取消
    db.execute("UPDATE items SET price = price * 2 WHERE name = ?", ("筆",))
    db.execute("INSERT INTO items (name, price) VALUES (?, ?)", ("橡皮擦", 8.0))

try:
    with db.transaction():
        db.execute("DELETE FROM items")
        raise RuntimeError("後悔了")
except RuntimeError:
    pass

print(db.execute("SELECT count(*) FROM items").scalar(), db.in_transaction)
```

```output
4 False
```

也可以自己呼叫 `db.begin()`、`db.commit()`、`db.rollback()`。沒有交易時 `commit()` 與 `rollback()` 什麼都不做。自己 `begin()` 的交易要自己結束：中途丟出例外而沒有 `rollback()` 的話，交易會一直開著，別的執行緒的寫入會等到逾時。`with db.transaction()` 不會有這個問題，建議優先使用。

提交可能失敗（例如同步的 embedding 模型連不上）。這時什麼都不會寫入：

- `with db.transaction()`、`executemany()` 與沒有開交易的單一敘述：整筆取消，不會留下開著的交易。
- 自己 `begin()` 的交易：維持開啟（`db.in_transaction` 是真），可以稍後再 `commit()` 一次，或 `rollback()`。

**一個連線可以給多個執行緒用，多個連線也可以連到同一個檔案。** 規則是：

- 交易屬於開啟它的那個執行緒。
- 執行緒結束時交易還開著的話，這筆交易會被取消（沒有提交的內容不會寫入），其他執行緒可以繼續寫入。還活著的執行緒不算，例如執行緒池裡等下一件工作的執行緒：它的交易會一直開著。
- 別的執行緒的**寫入**會等它結束（最多 `busy_timeout` 秒，逾時丟 `BusyError`），絕不會混進別人的交易。
- 有好幾個執行緒在等的時候，依開始等的先後輪到；一個不停寫入的執行緒不會讓其他執行緒一直等。
- 別的執行緒的**查詢**不必等，讀到的是已提交的資料。
- 查詢之間互不阻擋，可以同時執行。
- `changes()`、`last_insert_rowid()` 是每個執行緒各自的：看到的是自己上一個寫入敘述的數字。
- `PRAGMA foreign_keys` 這類設定屬於開啟的資料庫，不屬於連線或執行緒：同一個行程裡用 `qsql.connect` 連到這個檔案的每個連線，共用同一組設定。外鍵的檢查一開始就是開的（SQLite 預設是關的）。

```python
import threading

def worker(n):
    mine = qsql.connect("app.qsql")          # 每個執行緒自己 connect 也可以，共用 db 也可以
    for i in range(50):
        mine.execute("INSERT INTO items (name, price) VALUES (?, ?)", (f"第 {n} 個執行緒的第 {i} 件", 1.0))
    mine.close()

threads = [threading.Thread(target=worker, args=(n,)) for n in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print(db.execute("SELECT count(*) FROM items WHERE price = 1.0").scalar())
```

```output
200
```

## embedding 模型

| 方法 | 說明 |
|---|---|
| `register_embedder(name, dim, fn)` | 註冊一個 Python 函式 `fn(texts, is_query)`，回傳每段文字一個長度 `dim` 的數字序列。函式丟出 `ConnectionError` 或 `TimeoutError` 表示模型沒有回應，其他例外視為可能和文字有關（見 [embedding 模型](embedding.md)） |
| `register_http_embedder(name, dim, url, *, model=None, api_key=None, headers=None, ca=None, timeout=None, query_timeout=None)` | 註冊一個 OpenAI 相容的 embeddings 端點（http 或 https）。`timeout` 是一次呼叫的秒數（預設 120），`query_timeout` 是查詢的問句那一次（預設 10） |
| `embed_pending()` | 立刻把等待中的向量算完、把建置中的世代填完；回傳各項數量 |
| `retrieval_indexes()` | 每個檢索索引的每個世代一個 `dict` |

細節與範例在 [embedding 模型](embedding.md)。

## SQL 函式、彙總函式與排序規則

程式可以給 SQL 自己的函式、彙總函式與排序規則。它們屬於開啟的資料庫：同一個行程裡連到這個檔案的每個連線都看得到，別的行程看不到，也不會寫進檔案。名稱相同時，它們取代內建的那一個。

| 方法 | 說明 |
|---|---|
| `create_function(name, nargs, func)` | `name(...)` 呼叫 `func`，`nargs` 是參數個數（`-1`：任意個） |
| `create_aggregate(name, nargs, cls)` | 彙總函式，和 `sqlite3` 的一樣：每一組在第一列時建立一個 `cls()`，每一列呼叫 `step(*args)`，結果是 `finalize()` 的回傳值；沒有任何列的組是 `NULL`。內建彙總函式能用的地方都能用 |
| `create_window_function(name, nargs, cls)` | 同上，再加上 `value()`（到目前為止的結果）與 `inverse(*args)`（框架離開的列），所以也能寫成 `name(...) OVER (...)` |
| `create_collation(name, func)` | `... COLLATE name` 用 `func(a, b)` 比較文字：`a` 在前回傳負數、相等回傳 `0`、`b` 在前回傳正數 |

傳 `None` 就是收回。函式與彙總函式丟出的例外會讓敘述失敗（`InvalidError`），排序規則丟出的例外就是執行敘述的呼叫丟出的例外。排序規則只能用在查詢裡：欄位與索引只能宣告成 `BINARY` 或 `NOCASE`。

```python
class Spread:
    def __init__(self):
        self.values = []

    def step(self, value):
        self.values.append(value)

    def inverse(self, value):
        self.values.remove(value)

    def value(self):
        return max(self.values) - min(self.values) if self.values else None

    finalize = value

with qsql.connect(":memory:") as scratch:
    scratch.execute("CREATE TABLE temps (city TEXT, day INTEGER, high REAL)")
    scratch.executemany("INSERT INTO temps VALUES (?, ?, ?)", [("台北", 1, 31.0), ("台北", 2, 33.5), ("台北", 3, 30.0), ("花蓮", 1, 29.0)])
    scratch.create_window_function("spread", 1, Spread)
    print(scratch.execute("SELECT city, spread(high) FROM temps GROUP BY city ORDER BY city").fetchall())
    print(scratch.execute("SELECT day, spread(high) OVER (ORDER BY day ROWS 1 PRECEDING) FROM temps WHERE city = '台北' ORDER BY day").fetchall())
    scratch.create_collation("by_length", lambda a, b: len(a) - len(b))
    print(scratch.execute("SELECT city FROM temps GROUP BY city COLLATE by_length").fetchall())
```

```output
[('台北', 3.5), ('花蓮', 0.0)]
[(1, 0.0), (2, 2.5), (3, 3.5)]
[('台北',)]
```

## 其他

| 方法 | 說明 |
|---|---|
| `checkpoint()` | 立刻寫一個 checkpoint |
| `vacuum()` | 把檔案裡空出來的空間還給檔案系統，回傳檔案少了多少位元組。見[維運](operations.md#檔案大小) |
| `check()` | 檢查索引與資料是否一致，不一致就丟例外 |
| `interrupt()` | 從別的執行緒停下這個資料庫上正在執行的敘述：同一個行程裡用 `qsql.connect` 連到這個檔案的每個連線的敘述，都丟 `InterruptedStatementError`，它們寫的被取消 |
| `status()` | 資料庫的狀態（`dict`）：格式、大小、記憶體用量 |
| `raw` | 這個連線背後的底層物件 `qsql.Database`（文件介面與驗收測試用的介面） |
| `path` | 檔案的完整路徑 |

`qsql.analyze("zh_tw", 文字)` 回傳一段文字斷出來的詞，用來看某個詞為什麼查得到或查不到：

```python
print(qsql.analyze("zh_tw", "颱風假"))
```

```output
['颱', '颱風', '風', '風假', '假']
```

唯讀開啟的連線只能查詢；同一個行程裡別的連線照樣可以寫：

```python
reader = qsql.connect("app.qsql", read_only=True)
print(reader.execute("SELECT count(*) FROM items").scalar())
try:
    reader.execute("DELETE FROM items")
except qsql.InvalidError as e:
    print(e)
reader.close()
```

```output
204
attempt to write a readonly database: this connection was opened with read_only=True
```

停下一個跑太久的查詢：

```python
import time

other = qsql.connect("app.qsql")
stopped = []

def long_query():
    try:
        other.execute("SELECT count(*) FROM items a, items b, items c, items d")
    except qsql.InterruptedStatementError as e:
        stopped.append(e)

t = threading.Thread(target=long_query)
t.start()
while t.is_alive():
    time.sleep(0.2)
    db.interrupt()
other.close()
print(type(stopped[0]).__name__, "|", stopped[0])
```

```output
InterruptedStatementError | interrupted
```

## 例外

所有例外都繼承 `qsql.Error`。為了相容舊程式，它們同時也是內建的 `ValueError` 或 `RuntimeError`。它們也照 PEP 249 分類，和 `sqlite3` 一樣（見[從 sqlite3 換過來](sqlite3.md#例外)）。

| 例外 | 也是 | 什麼時候 |
|---|---|---|
| `InvalidError` | `ValueError` | 敘述或輸入有問題：語法錯誤、沒有這張表、違反限制、模型沒有註冊 |
| `IntegrityError` | `InvalidError`、`DatabaseError` | 違反限制（`PRIMARY KEY`、`UNIQUE`、`NOT NULL`、`CHECK`、`FOREIGN KEY`），或存進欄位的值不合欄位的型別。違反限制的訊息和 SQLite 的相同，例如 `UNIQUE constraint failed: items.id` |
| `InterruptedStatementError` | `RuntimeError`、`OperationalError` | 敘述被 `interrupt()` 停下 |
| `TransactionError` | `ValueError`、`OperationalError` | 沒有交易卻 `COMMIT`／`ROLLBACK`，或在交易裡又 `BEGIN` |
| `BusyError` | `ValueError`、`OperationalError` | 別的執行緒或行程佔著寫入交易超過 `busy_timeout`；或檔案在這個行程裡已經開著、在網路磁碟上已被別的行程開啟、正被別的行程唯讀開啟 |
| `StorageError` | `RuntimeError`、`OperationalError` | 檔案讀寫失敗 |
| `CorruptError` | `StorageError` | 從檔案讀到的內容和寫進去的不一樣 |

`DatabaseError`、`OperationalError`、`ProgrammingError`、`NotSupportedError` 等 PEP 249 的類別也都在 `qsql` 底下。

```python
try:
    db.execute("SELECT * FROM no_such_table")
except qsql.InvalidError as e:
    print(type(e).__name__, "|", e)

db.close()
```

```output
InvalidError | invalid input: sql: no such table: no_such_table
```
