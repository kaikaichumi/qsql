# 從 sqlite3 換過來：`qsql.dbapi2`

為 Python 標準函式庫 `sqlite3` 寫的程式，把匯入那一行換掉，就在 Qsql 上執行：

```python
from qsql import dbapi2 as sqlite3
```

`connect()`、`Connection`、`Cursor`、`Row`、例外、adapter 與 converter、交易的開法與結束，都和 `sqlite3` 一樣。這份文件說明怎麼換、哪些地方一樣，以及哪些地方不一樣、為什麼。Qsql 自己的介面（檢索、embedding 模型）在 [Python 介面](python.md)；兩者可以混用，連到同一個檔案時共用同一個開啟的資料庫。

## 換法

```python
from qsql import dbapi2 as sqlite3

con = sqlite3.connect("shop.qsql")
cur = con.cursor()
cur.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL)")
cur.executemany("INSERT INTO items (id, name, price) VALUES (?, ?, ?)", [(1, "筆", 20.0), (2, "紙", 5.5), (3, "尺", 12.0)])
print(cur.rowcount)
con.commit()

for row in con.execute("SELECT name, price FROM items WHERE price > ? ORDER BY price", (10,)):
    print(row)
```

```output
3
('尺', 12.0)
('筆', 20.0)
```

`sqlite3.Row` 也一樣：用欄名取值不分大小寫，可以轉成 `dict`。

```python
con.row_factory = sqlite3.Row
row = con.execute("SELECT id, name FROM items WHERE id = ?", (1,)).fetchone()
print(row["name"], row["ID"], row.keys(), dict(row))
con.row_factory = None
```

```output
筆 1 ['id', 'name'] {'id': 1, 'name': '筆'}
```

具名參數用 `dict` 傳入，`lastrowid` 是剛寫入那一列的 `rowid`：

```python
cur = con.execute("INSERT INTO items (name, price) VALUES (:name, :price)", {"name": "膠帶", "price": 30.0})
print(cur.lastrowid, con.execute("SELECT name FROM items WHERE id = :id", {"id": cur.lastrowid}).fetchone())
con.rollback()
```

```output
4 ('膠帶',)
```

## 一樣的部分

| 項目 | 說明 |
|---|---|
| `connect(database, timeout, detect_types, isolation_level, check_same_thread, factory, cached_statements, uri, *, autocommit)` | 參數和 `sqlite3.connect` 相同。`database` 可以是路徑（`str`、`bytes`、`Path`）、`":memory:"`、或 `uri=True` 時的 `file:` URI |
| `Connection` | `cursor`、`execute`、`executemany`、`executescript`、`commit`、`rollback`、`close`、`with`、`row_factory`、`text_factory`、`total_changes`、`in_transaction`、`isolation_level`、`autocommit`、`create_function`、`create_aggregate`、`create_window_function`、`create_collation`、`set_trace_callback`、`backup`、`serialize`、`deserialize`、`iterdump` |
| `Cursor` | `execute`、`executemany`、`executescript`、`fetchone`、`fetchmany`、`fetchall`、逐列 `for`、`description`、`rowcount`、`lastrowid`、`arraysize`、`row_factory`、`close` |
| `Row` | 用索引或欄名（不分大小寫）取值、`keys()`、`len()`、`==`、`hash()`、`dict(row)` |
| 參數 | `?`、`?1` 用序列傳入；`:name`、`@name`、`$name` 用 `dict` 傳入。個數不對、少了名稱、型別不支援，丟的例外與訊息和 `sqlite3` 相同 |
| 例外 | `Warning`、`Error`、`InterfaceError`、`DatabaseError`、`DataError`、`OperationalError`、`IntegrityError`、`InternalError`、`ProgrammingError`、`NotSupportedError`，繼承關係和 PEP 249 一樣 |
| adapter 與 converter | `register_adapter`、`register_converter`、`adapt`、`__conform__`、`PARSE_COLNAMES`、Python 3.12 起已不建議使用的日期預設轉換 |
| 其他 | `complete_statement`、`enable_callback_tracebacks`、`Binary`、`Date`、`Timestamp` 等型別建構函式、`apilevel`、`paramstyle`、`threadsafety` |

`sqlite_version` 是 `"3.55.0"`：SQLite 的版本之間答案不同的地方，Qsql 照這一版回答。這裡沒有 SQLite 函式庫；有些套件（例如 SQLAlchemy）看這個數字決定能送哪些 SQL，例如 `RETURNING`。

## 交易

和 `sqlite3` 預設的行為一樣：`INSERT`、`UPDATE`、`DELETE`、`REPLACE` 之前如果沒有交易，會自動開一筆；`commit()` 提交，`rollback()` 取消；`close()` 時還沒提交的會被取消。`with con:` 區塊正常結束就提交，丟出例外就取消（不會關閉連線）。

```python
con.execute("UPDATE items SET price = price * 2")
print(con.in_transaction)
con.rollback()
print(con.execute("SELECT sum(price) FROM items").fetchone())

with con:
    con.execute("INSERT INTO items (id, name, price) VALUES (?, ?, ?)", (4, "橡皮擦", 8.0))
print(con.in_transaction, con.total_changes)
```

```output
True
(37.5,)
False 8
```

`isolation_level=None`（或 Python 3.12 起的 `autocommit=True`）時不會自動開交易，每個敘述各自提交；要交易就自己寫 `BEGIN`。`autocommit=False` 是 PEP 249 的做法：一直在交易裡，`commit()` 之後接著下一筆。

**交易屬於連線**，和 SQLite 一樣，不管是哪個執行緒在用（`check_same_thread=False` 時）。別的連線看不到還沒提交的資料；它要寫入時，會等這筆交易結束，最多等 `timeout` 秒，逾時丟 `OperationalError: database is locked`。

```python
other = sqlite3.connect("shop.qsql", timeout=0.1)
con.execute("DELETE FROM items WHERE id = 4")
print(other.execute("SELECT count(*) FROM items").fetchone())
try:
    other.execute("DELETE FROM items")
except sqlite3.OperationalError as e:
    print("OperationalError:", str(e)[:18])
con.commit()
print(other.execute("SELECT count(*) FROM items").fetchone())
other.close()
```

```output
(4,)
OperationalError: database is locked
(3,)
```

（`qsql.connect` 的交易則屬於執行緒，見 [Python 介面](python.md#交易與執行緒)。兩種連線用在同一個檔案上也沒問題，各自的交易互相等待。）

## 例外

錯誤的種類和 `sqlite3` 一致：敘述有錯（語法、沒有這張表）是 `OperationalError`，違反限制是 `IntegrityError`，介面用錯（連線已關閉、參數個數不對、一次執行兩個敘述）是 `ProgrammingError`。違反限制的訊息和 SQLite 相同（`UNIQUE constraint failed: 資料表.欄位`、`NOT NULL constraint failed: ...`、`CHECK constraint failed: ...`、`FOREIGN KEY constraint failed`）。其他訊息是 Qsql 的說法，但程式常去比對的幾句保留 SQLite 的寫法：`database is locked`、`attempt to write a readonly database`、`file is not a database`、`cannot commit - no transaction is active`。

```python
for sql in ["SELECT * FROM missing", "INSERT INTO items (id, name) VALUES (1, '重複')", "SELECT 1; SELECT 2"]:
    try:
        con.execute(sql)
    except sqlite3.Error as e:
        print(type(e).__name__, "|", e)
```

```output
OperationalError | no such table: missing
IntegrityError | UNIQUE constraint failed: items.id
ProgrammingError | You can only execute one statement at a time.
```

例外的 `sqlite_errorcode` 與 `sqlite_errorname` 也和 `sqlite3` 相同。違反限制時是各自的代碼：`SQLITE_CONSTRAINT_UNIQUE`（2067）、`SQLITE_CONSTRAINT_PRIMARYKEY`（1555）、`SQLITE_CONSTRAINT_ROWID`（2579）、`SQLITE_CONSTRAINT_NOTNULL`（1299）、`SQLITE_CONSTRAINT_CHECK`（275）、`SQLITE_CONSTRAINT_FOREIGNKEY`（787），型別存不進欄位是 `SQLITE_CONSTRAINT_DATATYPE`（3091）。有一個不同：觸發器用 `RAISE` 丟出的錯誤是 `SQLITE_CONSTRAINT`（19），`sqlite3` 是 `SQLITE_CONSTRAINT_TRIGGER`（1811）。

```python
try:
    con.execute("INSERT INTO items (id, name) VALUES (1, '重複')")
except sqlite3.IntegrityError as e:
    print(e.sqlite_errorcode, e.sqlite_errorname)
```

```output
1555 SQLITE_CONSTRAINT_PRIMARYKEY
```

這些例外類別也就是 `qsql` 的例外類別：`sqlite3.Error` 就是 `qsql.Error`，`qsql.BusyError` 是一種 `OperationalError`，違反限制的 `IntegrityError` 同時也是 `qsql.InvalidError`。所以 `except qsql.Error` 也接得到這裡的例外。

## 記憶體中的資料庫與唯讀開啟

`":memory:"`（或空字串）是一個只在記憶體裡的新資料庫：不寫磁碟、不建暫存檔，連線關閉就消失，每次 `connect` 都是另一個。它的「檔案」本身就在記憶體裡，所以用掉的記憶體是檔案的大小，再加上引擎在[記憶體預算](operations.md#記憶體預算)之內自己保留的部分。URI 寫 `file:名稱?mode=memory&cache=shared` 時，這個行程裡用同一個名稱的連線共用同一個記憶體資料庫，最後一個連線關閉時消失。

```python
mem = sqlite3.connect(":memory:")
mem.execute("CREATE TABLE t (n INTEGER)")
mem.execute("INSERT INTO t VALUES (1)")
print(mem.execute("SELECT n FROM t").fetchall())
another = sqlite3.connect(":memory:")
try:
    another.execute("SELECT n FROM t")
except sqlite3.OperationalError as e:
    print(e)
mem.close()
another.close()
```

```output
[(1,)]
no such table: t
```

`uri=True` 加上 `mode=ro` 是唯讀開啟：檔案一個位元組都不會被寫（連關閉時的 checkpoint 都沒有），每個會寫入的敘述都丟 `OperationalError: attempt to write a readonly database`。唯讀開啟的連線可以有很多個，別的行程也可以同時唯讀開啟同一個檔案；但有人唯讀開著時，誰都不能開來寫入，反之亦然。`mode=rw` 是檔案必須已經存在，`mode=rwc` 是預設（不存在就建立）。

```python
con.close()
ro = sqlite3.connect("file:shop.qsql?mode=ro", uri=True)
print(ro.execute("SELECT count(*) FROM items").fetchone())
try:
    ro.execute("DELETE FROM items")
except sqlite3.OperationalError as e:
    print(e)
```

```output
(3,)
attempt to write a readonly database
```

`qsql.connect` 也可以這樣開：`qsql.connect(path, read_only=True)`、`qsql.connect(":memory:")`。

## 備份與複製

`backup(target)` 把整個資料庫複製到另一個連線，取代它原本的內容。資料庫使用中也可以備份：其他執行緒照常查詢，它們的提交會等複製完成（一次完成，不分批）；還沒提交的交易不在副本裡，也不受影響。`progress` 參數會在完成時被呼叫一次。

```python
copy = sqlite3.connect("copy.qsql")
ro.backup(copy)
print(copy.execute("SELECT name FROM items ORDER BY id").fetchall())
copy.close()
ro.close()
```

```output
[('筆',), ('紙',), ('尺',)]
```

`serialize()` 回傳整個資料庫的位元組（Qsql 的檔案格式，不是 SQLite 的），`deserialize(data)` 把連線換成那份資料在記憶體裡的資料庫。`iterdump()` 和 `sqlite3` 一樣，把資料表、索引、檢視、觸發器與資料輸出成 SQL 敘述。

## 彙總函式、視窗函式與排序規則

`create_aggregate`、`create_window_function`、`create_collation` 和 `sqlite3` 的一樣：參數、`None` 的意思、方法丟出例外時的例外類別都相同。彙總函式可以用在內建彙總函式能用的每個地方：`GROUP BY`、`HAVING`、`ORDER BY`、括號裡的 `DISTINCT`、`ORDER BY` 與 `FILTER`，子查詢、view、trigger。有 `value` 與 `inverse` 的（`create_window_function`）也能加 `OVER (...)`，任何框架都可以；只有 `step` 與 `finalize` 的加 `OVER` 會被拒絕，和 SQLite 一樣。

```python
class Spread:
    """最大值減最小值；有 value 與 inverse，所以也能當視窗函式。"""

    def __init__(self):
        self.values = []

    def step(self, value):
        self.values.append(value)

    def inverse(self, value):
        self.values.remove(value)

    def value(self):
        return max(self.values) - min(self.values) if self.values else None

    finalize = value

con = sqlite3.connect(":memory:")
con.execute("CREATE TABLE temps (city TEXT, day INTEGER, high REAL)")
con.executemany("INSERT INTO temps VALUES (?, ?, ?)", [("台北", 1, 31.0), ("台北", 2, 33.5), ("台北", 3, 30.0), ("花蓮", 1, 29.0), ("花蓮", 2, 30.5)])
con.create_aggregate("spread", 1, Spread)
print(con.execute("SELECT city, spread(high) FROM temps GROUP BY city ORDER BY city").fetchall())
con.create_window_function("spread", 1, Spread)
print(con.execute("SELECT day, spread(high) OVER (ORDER BY day ROWS 1 PRECEDING) FROM temps WHERE city = '台北' ORDER BY day").fetchall())

con.execute("CREATE TABLE tags (name TEXT)")
con.executemany("INSERT INTO tags VALUES (?)", [("python",), ("go",), ("rust",), ("c",), ("java",)])
con.create_collation("by_length", lambda a, b: len(a) - len(b))
print(con.execute("SELECT name FROM tags ORDER BY name COLLATE by_length, name").fetchall())
print(con.execute("SELECT count(*) FROM tags WHERE name = 'abcd' COLLATE by_length").fetchone())
try:
    con.execute("CREATE TABLE named (name TEXT COLLATE by_length)")
except sqlite3.OperationalError as e:
    print(e)
con.close()
```

```output
[('台北', 3.5), ('花蓮', 1.5)]
[(1, 0.0), (2, 2.5), (3, 3.5)]
[('c',), ('go',), ('java',), ('rust',), ('python',)]
(2,)
a column can be declared COLLATE BINARY or NOCASE only: COLLATE by_length would need another file format; a query compares by it without one (name COLLATE by_length)
```

和 `sqlite3` 不一樣的地方：

- **排序規則只用在查詢裡。** 欄位、索引只能宣告成 `BINARY` 或 `NOCASE`：檔案只記得欄位是不是 `NOCASE`。宣告成 `RTRIM` 或程式註冊的排序規則會丟 `OperationalError`（上面最後一行），沒註冊過的名稱是 `no such collation sequence`，和 SQLite 一樣。查詢裡的 `COLLATE` 每一種都能用，用在比較、`BETWEEN`、`IN`、`CASE`、`ORDER BY`、`GROUP BY`、`DISTINCT`、`UNION` 等集合運算、`min()`／`max()` 與視窗的 `PARTITION BY`／`ORDER BY`；索引不會用在這樣的比較與排序上。
- **排序規則不是每比較一次就呼叫一次。** 一個敘述遇到的每段不同的文字，用二分搜尋放進排序規則的順序裡（這時呼叫函式），之後就照位置比較。所以函式被呼叫的次數和順序與 SQLite 不同；函式給的順序自相矛盾時（例如永遠回傳 `1`），結果是某一種順序，不會出錯。
- **程式註冊的 `NOCASE`** 和 SQLite 一樣取代內建的，宣告成 `NOCASE` 的欄位在查詢裡也照它比較（`UNIQUE` 仍照內建的 `NOCASE` 判斷）。收回之後內建的 `NOCASE` 就回來了；`sqlite3` 收回之後就沒有 `NOCASE` 了。
- **錯誤訊息。** 彙總函式的方法丟出例外時，`OperationalError` 的訊息包含 `sqlite3` 的那一句（例如 `user-defined aggregate's 'step' method raised error`），前面多了函式名稱，後面多了丟出的例外。排序規則丟出的例外，和 `sqlite3` 一樣就是執行敘述的呼叫丟出的例外。
- **視窗的框架一開始是空的時候**（例如 `ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING` 的第一列），Qsql 建立實例並呼叫 `value()`；`sqlite3`（Python 3.12、3.13）在這裡會讓行程當掉。
- 函式或彙總函式回傳 Qsql 放不下的整數（超過 64 位元）是 `OperationalError`；`sqlite3` 是 `DataError: string or blob too big`。

## 和 sqlite3 不一樣的地方

**檔案是 Qsql 的，不是 SQLite 的。** SQLite 建的 `.db` 打不開（`DatabaseError: file is not a database`），Qsql 的檔案 SQLite 也打不開。要把資料搬過來，就用兩邊的連線一起讀寫：

```python
import sqlite3 as real_sqlite3

old = real_sqlite3.connect("old.db")
old.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
old.executemany("INSERT INTO notes VALUES (?, ?)", [(1, "颱風假"), (2, "補班")])
old.commit()
old.close()

try:
    sqlite3.connect("old.db")
except sqlite3.DatabaseError as e:
    print(type(e).__name__, "|", str(e)[:22])

old = real_sqlite3.connect("old.db")
new = sqlite3.connect("notes.qsql")
new.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
new.executemany("INSERT INTO notes VALUES (?, ?)", old.execute("SELECT id, body FROM notes"))
new.commit()
print(new.execute("SELECT * FROM notes ORDER BY id").fetchall())
old.close()
new.close()
```

```output
DatabaseError | file is not a database
[(1, '颱風假'), (2, '補班')]
```

**好幾個行程可以同時開同一個檔案**，都可以讀寫，和 SQLite 的 WAL 模式一樣：查詢不必等；別的行程正在寫入交易中時，寫入最多等 `timeout` 秒，逾時丟 `OperationalError: database is locked`。檔案要在同一台機器上（不能放在網路磁碟），見[維運](operations.md#檔案)。不同機器之間要共用，請用 [server 模式](server.md)。

**同一個行程裡連到同一個檔案的連線，共用同一個開啟的資料庫。** 所以 `timeout` 和記憶體預算是第一個連線的；`create_function` 註冊的函式與暫存資料表（`CREATE TEMP TABLE`），每個連線都看得到。

**交易一開始就拿到寫入權。** SQLite 的 `BEGIN`（DEFERRED）要到第一次寫入才鎖；Qsql 的 `BEGIN` 一開始就是唯一的寫入者，像 `BEGIN IMMEDIATE`。自動開的交易本來就從第一個 `INSERT`／`UPDATE`／`DELETE` 開始，所以只有自己寫 `BEGIN` 再只做查詢時才看得出差別：那段期間別的連線不能寫入。

**存入時檢查型別，像 SQLite 的 `STRICT` 資料表。** 寫成數字的文字照樣轉換（`'12'` 存進 `INTEGER` 欄位是 12，和 SQLite 相同），存不進去的值（`'abc'` 存進 `INTEGER` 欄位、文字存進 `BLOB` 欄位）SQLite 照存，Qsql 丟 `IntegrityError`。查詢的計算和 SQLite 相同；外鍵的檢查也和 `sqlite3` 一樣預設關閉（`PRAGMA foreign_keys = ON` 打開，只影響這個連線）。查詢結果的 `BOOLEAN` 是 `0`／`1`、`JSON` 是文字，和 SQLite 一樣；Qsql 的 `VECTOR` 是 `list[float]`，參數傳 `list` 或 `tuple` 就是向量（`sqlite3` 會拒絕）。SQL 的差異見 [SQL 語法參考](sql.md)。

**查詢的結果在執行時一次讀完。** SQLite 是取一列讀一列；這裡 `execute()` 時就把結果全部讀進記憶體，`fetchmany()` 分批取並不會少用記憶體。很大的結果請用 `LIMIT` 分段。也因此 `INSERT ... RETURNING` 的 `rowcount` 在 `execute()` 之後就知道（`sqlite3` 要取完列才知道）。

**`executescript()` 先把整段解析完才開始執行。** 中間有語法錯誤的話，一個敘述都不會執行；SQLite 會執行到錯誤之前。

**`set_trace_callback` 每次執行呼叫一次**，`executescript()` 是整段一次（SQLite 是每個敘述一次）。參數會像 SQLite 一樣寫進文字裡。

**`create_function` 註冊的函式不能使用正在執行它的資料庫**：在函式裡對同一個資料庫 `execute`，那個敘述會丟 `OperationalError`（`a function that a statement calls cannot use the database the statement runs on`）。`sqlite3` 允許這樣做。

**`interrupt()` 與 `set_progress_handler()`**：`interrupt()` 從別的執行緒停下這個連線正在執行的敘述，敘述丟 `OperationalError: interrupted`，它寫的被取消。`set_progress_handler(handler, n)` 大約每讀 `n` 列呼叫一次 `handler`（SQLite 是每 `n` 個虛擬機器指令），`handler` 回傳真值時敘述一樣丟 `OperationalError: interrupted`。

**沒有提供的功能**，呼叫時丟 `NotSupportedError`：`set_authorizer`，擴充模組（`enable_load_extension`、`load_extension`），`blobopen`，`getlimit`／`setlimit`，`getconfig`／`setconfig`。傳 `None`（移除）的呼叫不會出錯。`cached_statements` 會被忽略：Qsql 自己快取解析過的敘述。

**`PARSE_DECLTYPES` 與 `PARSE_COLNAMES`** 和 `sqlite3` 一樣：照欄位宣告的型別名稱（例如 `TIMESTAMP`），或欄名裡的 `"x [timestamp]"`，找 `register_converter` 註冊的 converter。

## SQLAlchemy 與 pandas

兩者都可以接在 `qsql.dbapi2` 上：`sa.create_engine("sqlite:///檔名", module=qsql.dbapi2)`。用法、測試過的範圍與已知的不同見 [SQLAlchemy 與 pandas](sqlalchemy.md)。
