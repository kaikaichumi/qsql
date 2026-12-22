# 從 SQLite 搬過來

已經有 SQLite 的資料庫檔案時，一個指令就能轉成 Qsql 的檔案：資料表、欄位、主鍵、`NOT NULL`、`DEFAULT`、`UNIQUE`、`CHECK`、外鍵、產生的欄位、索引、檢視、觸發程序與資料都照 SQLite 的寫法搬過來，搬完再一列一列讀回來和 SQLite 比對。搬不過來的東西不會默默消失，而是列在報告裡。

```text
qsql import 舊的.sqlite 新的.qsql
```

SQLite 的檔案只會以唯讀方式打開，從頭到尾在同一筆讀取交易裡讀，所以搬到的是同一個時間點的內容；其他程式這時候還可以繼續用它。

## 一個例子

這個 SQLite 資料庫有幾樣不能原樣搬過來的東西：一欄從舊系統來的 Big5 文字、一個 FTS5 全文資料表、Qsql 的欄位不能宣告的 `RTRIM` 定序，以及一筆指向已刪除客戶的訂單（SQLite 預設不檢查外鍵）：

```python
import sqlite3
import struct

con = sqlite3.connect("shop.sqlite")
con.executescript("""
CREATE TABLE customers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    email TEXT UNIQUE,
    code TEXT COLLATE RTRIM,
    joined DATETIME DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    customer_id INTEGER REFERENCES customers (id),
    amount NUMERIC CHECK (amount >= 0),
    ref,
    note TEXT,
    meta TEXT,
    emb BLOB
);
CREATE INDEX orders_customer ON orders (customer_id);
CREATE VIEW big_orders AS SELECT * FROM orders WHERE amount > 1000;
CREATE VIRTUAL TABLE notes USING fts5(title, body);
""")
con.executemany(
    "INSERT INTO customers (name, email, code, joined) VALUES (?, ?, ?, ?)",
    [("小陳", "chen@example.com", "A01", "2024-03-01 09:00:00"), ("Amy", "amy@example.com", "B02", "2024-05-20 14:30:00"), ("離職的", None, "C03", "2024-06-01 08:00:00")],
)
con.execute("DELETE FROM customers WHERE id = 3")
con.executemany(
    "INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?, ?)",
    [
        (1, 1, 1280, 7, "網路訂單", '{"via": "web"}', struct.pack("<4f", 0.1, 0.2, 0.3, 0.4)),
        (2, 2, 99.5, "A-17", None, '{"via": "store", "gift": true}', struct.pack("<4f", 0.5, 0.5, 0.0, -0.5)),
        (5, 3, 45, 12, None, '{"via": "web"}', struct.pack("<4f", 1.0, 0.0, 0.0, 0.0)),
    ],
)
# 舊系統寫進來的 Big5 位元組（「中文」），不是 UTF-8
con.execute("UPDATE orders SET note = CAST(x'a4a4a4e5' AS TEXT) WHERE id = 2")
con.executemany("INSERT INTO notes VALUES (?, ?)", [("颱風假", "停班停課的標準"), ("報稅", "五月申報綜合所得稅")])
con.commit()
con.close()
```

```console
$ qsql import shop.sqlite shop.qsql
shop.sqlite -> shop.qsql (… s)

Tables (copied, then every row read back and compared):
  customers           2 rows  verified
  orders              3 rows  verified
  notes               2 rows  verified  (fts5 table in SQLite)

Also carried over:
  table customers: DEFAULT: joined DEFAULT CURRENT_TIMESTAMP
  table customers: id INTEGER PRIMARY KEY AUTOINCREMENT; numbers go on after 3, as in SQLite
  table orders: CHECK: amount CHECK (amount >= 0)
  view big_orders: as written in SQLite

Decisions about types and keys:
  customers.joined: TEXT: declared DATETIME, and every value is a text; the dates keep the form they had
  orders.ref: no type (ANY): it holds 2 integers and 1 text, which no one type keeps; a column without a type keeps each value as it is
  orders.note: no type (ANY): it holds 1 text and 1 text(s) that are not UTF-8, which no one type keeps; a column without a type keeps each value as it is
  table notes: an fts5 full-text table: copied as an ordinary table with its 2 column(s) and its rows
  table notes: its row numbers are a column "rowid" INTEGER PRIMARY KEY, so that a search with a retrieval index on it gives them back

Values written differently:
  orders.note: 1 text(s) that are not valid UTF-8 are BLOBs of the same bytes (Qsql's texts are UTF-8) (for example rowid 2: b'\xa4\xa4\xa4\xe5' -> b'\xa4\xa4\xa4\xe5')

Not carried over:
  customers.code: COLLATE RTRIM: a column of this engine is BINARY or NOCASE; the column compares by its bytes
  table orders: FOREIGN KEY: customer_id REFERENCES customers (id) (1 row(s) refer to rows that are not there (SQLite checks only when a program turns PRAGMA foreign_keys on))
  table notes: its fts5 full-text index (MATCH): Qsql searches text with a retrieval index (see the suggestions)

Suggestions (not done; ask for them, see below):
  orders.meta: every value is a JSON object or array: as JSON its values come back as dicts and lists, and text that is not JSON is refused; ask with column_types={"orders.meta": "JSON"}, or qsql import --type "orders.meta=JSON"
  orders.emb: every value is 16 bytes, which read as 4 float32 numbers: as VECTOR(4) it is a vector Qsql can search; ask with column_types={"orders.emb": "VECTOR(4)"}, or qsql import --type "orders.emb=VECTOR(4)"
  table notes: search the text with a retrieval index
      CREATE RETRIEVAL INDEX "notes_ri" ON "notes" ("title", "body")

Not exact: 1 column(s) with values written differently, 3 thing(s) not carried over (listed above).
```

報告分成幾段：

- **Tables**：每張資料表搬了幾列，以及是否驗證過（見[驗證](#驗證)）。
- **Also carried over**：照 SQLite 的寫法搬過來、值得一提的東西：檢視、觸發程序、`CHECK`、外鍵、運算式的 `DEFAULT`、`AUTOINCREMENT` 等。
- **Decisions**：不是一眼就看得出來的決定，例如欄位的型別和 SQLite 宣告的不同、主鍵改成 `UNIQUE`。
- **Values written differently**：寫進 Qsql 之後和原本不一樣的值：有幾個、哪幾列（舉例）、變成什麼。
- **Not carried over**：沒有搬過來的東西，附上原因；Python 的報告物件裡還有它在 SQLite 的 SQL。
- **Suggestions**：可以改用更合適的型別或索引的地方。只是建議，不會自動做。
- **Notes**：沒有遺失任何東西、但值得知道的事。

上面這個例子裡：

- Big5 的文字不是 UTF-8，Qsql 的文字只能是 UTF-8，所以它以原本的位元組存成 BLOB，其他的值照舊是文字（欄位沒有型別，見下一節）。要轉成正確的中文，請在搬過來之後用 Python 解碼（`value.decode("big5")`）再寫回去。
- 外鍵沒有建立，因為有一筆訂單指向已經刪掉的客戶，Qsql 會拒絕這種資料列。補上或刪掉那筆資料再匯入一次，外鍵就會搬過來。

`qsql import` 選項：

| 選項 | 作用 |
|---|---|
| `--overwrite` | 目標檔案已經存在時取代它（沒有這個選項就是錯誤） |
| `--type 資料表.欄位=型別` | 指定欄位的型別，見[建議與指定型別](#建議與指定型別)；可以寫好幾次 |
| `--renumber-rowids` | 引擎不接受指定列號時，有跳號的列號重新編（見[主鍵與列號](#主鍵與列號)） |
| `--report 檔案` | 另外把報告寫成 JSON |
| `--strict` | 不是全部原樣搬過來時，結束碼是 3 |
| `--memory-budget 大小` | 寫入期間新資料庫的記憶體預算，預設 `64M` |
| `--quiet` | 不顯示進度（進度只在終端機裡顯示） |

結束碼：0 成功（報告裡可能有沒搬過來的東西），1 失敗（什麼都沒寫入目標檔名），2 命令列寫錯，3 用了 `--strict` 而不是全部原樣搬過來。

## 型別怎麼決定

SQLite 的欄位什麼值都能放：宣告成 `INTEGER` 的欄位也可以有文字。Qsql 的 `INTEGER`、`TEXT` 這些型別是嚴格的，不是數字的文字不能放進 `INTEGER` 欄位（`'12'` 這種是數字的文字會存成 12，和 SQLite 的 `STRICT` 資料表相同）。所以每個欄位的型別是依**實際存放的值**決定的，原則是每個值都要原樣保留：

| 欄位裡的值 | Qsql 的型別 |
|---|---|
| 只有整數 | `INTEGER`（超過 2^53 的整數也完全一樣） |
| 只有實數 | `REAL` |
| 只有文字 | `TEXT` |
| 只有 BLOB | `BLOB`（空的 BLOB 和 `NULL` 不同，也保留） |
| 宣告成 `NUMERIC`、`DECIMAL` 這類，值是整數或實數 | `NUMERIC`：整數維持整數、實數維持實數，和 SQLite 一樣 |
| 好幾種值混在一起（數字和文字、文字和 BLOB……） | 不指定型別（`ANY`），每個值維持原本的型別 |
| 全是 `NULL`（或沒有資料） | 依宣告的型別：`DATE`／`DATETIME` 是 `TEXT`，`DECIMAL`／`NUMERIC` 是 `NUMERIC`，`BOOLEAN` 是 `INTEGER`，沒宣告型別是 `ANY` |

- 不是合法 UTF-8 的文字（舊系統的 Big5、二進位資料誤存成文字）以原本的位元組存成 BLOB，列在 Values written differently；同一欄裡的其他文字維持文字。
- 日期：存成文字的日期（`'2024-03-01 09:00:00'`）維持文字，照樣可以比大小、排序、用日期函式；存成數字的（Unix 時間、Julian day）維持數字。
- `BOOLEAN` 欄位裡的 0 和 1 維持整數，因為程式裡的 `WHERE flag = 1` 原本就這樣寫；要改成 Qsql 的 `BOOLEAN` 可以用 `--type`（報告會建議）。
- 負零（`-0.0`）：SQLite 在沒有宣告型別的欄位裡保留零的正負號，這種欄位裡有 `-0.0` 時不指定型別（`ANY`），值原樣保留。Qsql 的 `REAL` 欄位只有一個零：用 `--type` 指定成 `REAL`，或 SQLite 的 `REAL` 欄位本身留著 `-0.0`（比 3.53 新的 SQLite）時，`-0.0` 存成 `0.0`，列在 Values written differently。
- `INTEGER` 欄位裡的文字、`TEXT` 欄位裡的數字：SQLite 的寫入規則會轉的都已經轉了，剩下的就是混在一起的值，欄位不指定型別。

## 主鍵與列號

- `INTEGER PRIMARY KEY` 的值（就是 SQLite 的 rowid）原樣保留，包括跳號與負數。
- `AUTOINCREMENT`：SQLite 不會重複使用刪掉的編號，Qsql 也一樣，而且接著 SQLite 用過的最大編號往下編（上面的例子：刪掉的 3 不會再出現，下一筆是 4）。
- 其他主鍵（文字、多個欄位）照樣是主鍵，`WITHOUT ROWID` 也照寫。SQLite 允許主鍵裡有 `NULL`（有 rowid 的資料表才會），Qsql 不允許；這時改成 `UNIQUE`，效果相同（`NULL` 彼此不衝突），報告會說明。這種資料表在 SQLite 另外有 rowid，在 Qsql 沒有，報告會提醒。
- 沒有主鍵的資料表：每一列的 rowid 原樣保留，跳號也一樣。
- 全文資料表（FTS）的 rowid 是文件的編號，搬成一個 `"rowid" INTEGER PRIMARY KEY` 欄位，因為檢索索引的查詢結果是資料表的欄位，這樣才拿得到它。
- 主鍵或索引的一個項目最多 2,048 位元組。有值比這更長時，那個主鍵、`UNIQUE` 或索引不建立，資料照樣搬過來，報告會列出。

## 搬不過來的東西

這些會列在 Not carried over（資料本身都會搬過來）：

| SQLite 的東西 | 結果 |
|---|---|
| FTS5／FTS4／FTS3 全文資料表 | 內容搬成一般資料表（保留 rowid），全文索引不搬；建議改建檢索索引。外部內容（`content='表'`）與沒有內容（`content=''`）的全文資料表只是索引，資料在別的表裡或根本沒有 |
| R*Tree | 內容搬成一般資料表；Qsql 沒有空間索引 |
| 其他虛擬資料表 | 不搬 |
| `RTRIM` 與自訂的定序 | 不搬（Qsql 的欄位只能宣告成 `BINARY` 或 `NOCASE`；查詢裡可以寫 `COLLATE RTRIM`，也可以用程式註冊的排序規則）；那一欄依位元組比較 |
| 外鍵，而有資料列指向不存在的資料 | 不搬，報告說有幾列。SQLite 預設不檢查外鍵，Qsql 會檢查，所以這種外鍵建立了也放不進原本的資料 |
| 主鍵、`UNIQUE` 或索引的項目超過 2,048 位元組 | 不建立那個主鍵、`UNIQUE` 或索引 |
| 引擎不接受的檢視、觸發程序、索引或 `CHECK`（例如用到 Qsql 沒有的函式） | 不搬，報告附上引擎的錯誤訊息與原本的 SQL |

匯入時會先在一個暫存的資料庫上試試看引擎接受哪些寫法（每個行程試一次），接受的才照 SQLite 的寫法建立，不接受的就列在報告裡。所以用比較舊的 Qsql 匯入時，檢視、觸發程序、外鍵這些可能會列在 Not carried over，而用新版就會搬過來，不必改程式。試的結果可以用 `capabilities()` 查：

```python
from qsql.sqlite_import import capabilities

print(sorted(name for name, ok in capabilities().items() if not ok))
```

```output
['collate_rtrim']
```

（目前的引擎只差欄位不能宣告成 `RTRIM`：查詢裡的 `COLLATE RTRIM` 可以用。）

## 驗證

每張資料表搬完之後，都會從 SQLite 與 Qsql 兩邊把每一列讀出來比對：列數，以及每一個值和它的型別（1、1.0 與 `TRUE` 不算相同）。值在搬的時候刻意轉換過的（上面表格裡的情形），比對的是轉換之後應有的值；產生的欄位比對的是 Qsql 重新算出來的值。

比對不符時匯入失敗，錯誤訊息舉出不一樣的資料列，而目標檔名下什麼都不會留下。

## 中斷與失敗

匯入時先寫到 `新的.qsql.partial`，全部搬完、驗證過之後才改名成 `新的.qsql`。所以：

- 按了 Ctrl-C、或匯入失敗時，`.partial` 會被刪掉，目標檔名下什麼都沒有。
- 程式被強制結束時會留下 `.partial`，但不會出現看起來像是完成的 `新的.qsql`。下一次匯入會先刪掉它再重來。
- 目標檔案已經存在時不會覆蓋，除非加 `--overwrite`；加了也是在新檔案完成之後才取代。

觸發程序在資料搬完之後才建立，所以搬資料不會觸發它們（它們在 SQLite 裡已經做過了）。大的資料表分批讀、分批寫入，記憶體不會隨資料量成長。在終端機裡會顯示進度。

## 建議與指定型別

報告的 Suggestions 列出可以改用更合適型別的欄位，只有在**每一個值**都符合時才會建議：

- 每個值都是 JSON 物件或陣列的文字欄位：`JSON`。
- 每個值都是同樣長度、讀成 float32 數字也合理的 BLOB（例如 `numpy` 的 `tobytes()`）：`VECTOR(n)`。
- 每個值都是同樣長度的數字陣列的文字欄位（`'[0.1, 0.2]'`）：`VECTOR(n)`。
- 宣告成 `BOOLEAN`、值只有 0 和 1 的欄位：`BOOLEAN`。
- 全文資料表：用它的欄位建檢索索引（附上 `CREATE RETRIEVAL INDEX` 敘述）。

要採用就用 `--type` 再匯入一次。有值轉不過去時匯入失敗，訊息指出是哪個值：

```console
$ qsql import --overwrite --quiet --type orders.meta=JSON --type "orders.emb=VECTOR(4)" shop.sqlite shop.qsql --report report.json
shop.sqlite -> shop.qsql (… s)

Tables (copied, then every row read back and compared):
  customers           2 rows  verified
  orders              3 rows  verified
  notes               2 rows  verified  (fts5 table in SQLite)

Also carried over:
  table customers: DEFAULT: joined DEFAULT CURRENT_TIMESTAMP
  table customers: id INTEGER PRIMARY KEY AUTOINCREMENT; numbers go on after 3, as in SQLite
  table orders: CHECK: amount CHECK (amount >= 0)
  view big_orders: as written in SQLite

Decisions about types and keys:
  customers.joined: TEXT: declared DATETIME, and every value is a text; the dates keep the form they had
  orders.ref: no type (ANY): it holds 2 integers and 1 text, which no one type keeps; a column without a type keeps each value as it is
  orders.meta: JSON, as asked (declared TEXT; it holds 3 texts)
  orders.emb: VECTOR(4), as asked (declared BLOB; it holds 3 BLOBs)
  orders.note: no type (ANY): it holds 1 text and 1 text(s) that are not UTF-8, which no one type keeps; a column without a type keeps each value as it is
  table notes: an fts5 full-text table: copied as an ordinary table with its 2 column(s) and its rows
  table notes: its row numbers are a column "rowid" INTEGER PRIMARY KEY, so that a search with a retrieval index on it gives them back

Values written differently:
  orders.note: 1 text(s) that are not valid UTF-8 are BLOBs of the same bytes (Qsql's texts are UTF-8) (for example rowid 2: b'\xa4\xa4\xa4\xe5' -> b'\xa4\xa4\xa4\xe5')

Not carried over:
  customers.code: COLLATE RTRIM: a column of this engine is BINARY or NOCASE; the column compares by its bytes
  table orders: FOREIGN KEY: customer_id REFERENCES customers (id) (1 row(s) refer to rows that are not there (SQLite checks only when a program turns PRAGMA foreign_keys on))
  table notes: its fts5 full-text index (MATCH): Qsql searches text with a retrieval index (see the suggestions)

Suggestions (not done; ask for them, see below):
  table notes: search the text with a retrieval index
      CREATE RETRIEVAL INDEX "notes_ri" ON "notes" ("title", "body")

Not exact: 1 column(s) with values written differently, 3 thing(s) not carried over (listed above).
$ qsql shop.qsql "SELECT id, meta, emb, note FROM orders WHERE id = 2" "INSERT INTO customers (name) VALUES ('新客戶') RETURNING id"
2|{"via":"store","gift":true}|[0.5, 0.5, 0.0, -0.5]|x'a4a4a4e5'
4
```

全文資料表照建議建一個檢索索引，就能用文字搜尋，結果裡的 `rowid` 就是 SQLite 裡的編號：

```console
$ qsql shop.qsql "CREATE RETRIEVAL INDEX notes_ri ON notes (title, body)" "SELECT rowid, title FROM retrieve(notes_ri, text => '停班') LIMIT 3"
1|颱風假
```

## 在 Python 裡

```python
from qsql.sqlite_import import import_sqlite

report = import_sqlite("shop.sqlite", "shop2.qsql", column_types={"orders.meta": "JSON"})
print(report.exact)
print([(t.name, t.rows, t.verified) for t in report.tables])
for item in report.not_carried:
    print(item.where, "|", item.sql)
```

```output
False
[('customers', 2, True), ('orders', 3, True), ('notes', 2, True)]
customers.code | None
table orders | None
table notes | CREATE VIRTUAL TABLE notes USING fts5(title, body)
```

`import_sqlite(source, target, *, overwrite=False, column_types=None, keep_rowids=True, progress=None, memory_budget="64M")`：

| 參數 | 說明 |
|---|---|
| `overwrite` | 目標檔案存在時取代它 |
| `column_types` | `{"資料表.欄位": "型別"}`（或 `{("資料表", "欄位"): "型別"}`）：`JSON`、`VECTOR(n)`、`BOOLEAN`、`INTEGER`、`REAL`、`TEXT`、`BLOB` |
| `keep_rowids` | `False` 等於 `--renumber-rowids` |
| `progress` | 一個函式，不時以 `(資料表, "copy" 或 "verify", 已完成, 總數)` 呼叫 |
| `memory_budget` | 寫入期間新資料庫的記憶體預算 |

回傳 `ImportReport`：`str(report)` 是上面的報告，`report.as_dict()` 是同樣內容的字典（`--report` 寫的 JSON），`report.exact` 表示全部原樣搬過來，`report.tables`、`carried`、`decisions`、`changed`、`not_carried`、`suggestions`、`notes` 是各段的項目（每項有 `where`、`message`、`sql`）。無法完成時丟出 `ImportFailed`（是 `qsql.Error` 的一種），它的 `report` 是到失敗為止的報告。

## 時間與記憶體

一個 SQLite 檔案，20 萬筆訂單（整數主鍵、客戶、金額、狀態、日期、一段中文備註，兩個索引）加 2 萬筆客戶（`UNIQUE` 的電子郵件），36.7 MiB。每種方式在自己的行程裡跑三次取中位數（Windows，`harness/scripts/sqlite_import_bench.py`）：

| 方式 | 時間 | 其中驗證 | 記憶體高峰 | 結果的檔案 |
|---|---|---|---|---|
| `qsql import`（預設，`64M`） | 3.7 秒 | 1.1 秒 | 120 MiB | 48.8 MiB |
| `qsql import --memory-budget 1G` | 3.9 秒 | 1.2 秒 | 232 MiB | 44.8 MiB |
| 用 Python 的 `sqlite3` 複製到另一個 SQLite 檔案（每次 5,000 列） | 1.0 秒 | | 15 MiB | 36.1 MiB |
| SQLite 自己複製（`ATTACH` 加 `INSERT ... SELECT`） | 0.4 秒 | | 8 MiB | 36.0 MiB |

100 萬筆訂單（185.5 MiB，跑一次）：`qsql import` 30 秒（驗證 8 秒），記憶體高峰 210 MiB；加 `--memory-budget 1G` 是 25 秒、420 MiB；Python 的 `sqlite3` 複製 5.7 秒，SQLite 自己 2.8 秒。

- 記憶體高峰是行程自己配置的記憶體（private bytes）比開始時多出的部分。引擎自己記錄的用量是 55 到 75 MiB，其餘是剛釋放、Windows 還沒收回的記憶體，關閉檔案一秒後就回到 7 MiB 左右。
- 時間大約三分之一花在驗證上：每一列都從兩邊讀回來比對。
- 索引在搬資料之前建立，隨著資料長大；檔案因此比索引最後才建立時大一成左右，`VACUUM` 也縮不回去，這和一般使用中長大的資料庫一樣。
