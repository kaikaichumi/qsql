# SQL 語法參考

Qsql 的 SQL 照 SQLite 的寫法，查詢與運算的結果也照 SQLite 計算：為 SQLite 寫的敘述，在 Qsql 上大多原樣執行、得到相同的答案。這份文件依序說明每一部分，也標出 Qsql 自己加的東西。刻意和 SQLite 不同的地方集中在最後的[和 SQLite 不同的地方](#和-sqlite-不同的地方)。檢索索引與 `retrieve()` 的細節在[檢索](retrieval.md)。

範例都在同一個資料庫上執行：

```python
import qsql

db = qsql.connect("ref.qsql")
```

## 總覽

| 部分 | 和 SQLite 的關係 |
|---|---|
| 查詢：各種 join、子查詢、`WITH` 與 `WITH RECURSIVE`、集合運算、`GROUP BY`、視窗函式、`LIMIT` | 相同 |
| 運算與比較：型別親和性、`NULL`、`COLLATE BINARY`／`NOCASE`／`RTRIM`、`LIKE`、`GLOB` | 相同 |
| 函式：文字、數學、日期時間、JSON、彙總、視窗 | 相同；少數幾個沒有，見[函式](#函式) |
| 資料表定義：限制、衝突子句、外鍵、`CHECK`、`DEFAULT`、產生的欄位、`AUTOINCREMENT`、暫存資料表、`ALTER TABLE`、檢視、觸發器、索引 | 相同。存入的值照欄位的型別檢查，像 SQLite 的 `STRICT` 資料表 |
| 寫入：`INSERT`、`UPDATE`、`DELETE`、upsert、`REPLACE`、`RETURNING`、`UPDATE ... FROM` | 相同 |
| 交易：`BEGIN`、`COMMIT`、`ROLLBACK`、`SAVEPOINT` | 相同。`BEGIN` 一開始就拿到寫入權 |
| `PRAGMA`、`sqlite_master` | 工具常讀的都有，見 [PRAGMA](#pragma) |
| `ATTACH`、`VACUUM INTO`、虛擬資料表、擴充模組 | 沒有 |
| Qsql 自己的 | `BOOLEAN`、`JSON`、`VECTOR(n)` 型別，向量常值 `[1, 2]`，`x::型別`，`ILIKE`，`vector_distance()`，檢索索引與 `retrieve()`，`CHECKPOINT`，系統函式 |

## 寫法

- **名稱**：英文字母不分大小寫。查詢結果的欄名和 SQLite 相同：欄位照建立時的寫法，運算式照查詢裡的寫法。可以直接用中文。保留字或含空白的名稱用 `"名稱"`、`` `名稱` `` 或 `[名稱]`。
- **字串**：單引號；字串裡的單引號寫兩次：`'it''s'`。沒有反斜線跳脫。
- **數字**：`42`、`3.14`、`.5`、`1e-3`、十六進位 `0xFF`。數字之間可以用底線分隔：`1_000_000`。
- **BLOB**：`x'00ff'`。
- **向量**（Qsql 自己的）：`[0.1, 0.2, 0.3]`，裡面只能是數字。
- **其他常值**：`TRUE`、`FALSE`、`NULL`、`CURRENT_DATE`、`CURRENT_TIME`、`CURRENT_TIMESTAMP`。
- **參數**：`?`（依出現順序）、`?2` 或 `$2`（第幾個），或具名的 `:名稱`、`@名稱`、`$名稱`（`:a`、`@a`、`$a` 是同一個參數）。一段文字只能用其中一種寫法。Python 用序列傳 `?` 與 `$1`，用 `dict` 傳具名參數。
- **註解**：`-- 到行尾` 與 `/* 區塊 */`。
- **多個敘述**：用 `;` 分開，依序執行，遇到第一個錯誤就停。同一段文字的敘述共用同一組參數。

```python
print(db.execute("SELECT ? || '，' || ?, [1, 2.5], 7 / 2, 7 / 2.0, 0x10, x'4142'", ("你好", "世界")).first())
print(db.execute("SELECT :city || :city, @n + 1", {"city": "台北", "n": 41}).first())
```

```output
('你好，世界', [1.0, 2.5], 3, 3.5, 16, b'AB')
('台北台北', 42)
```

## 型別與存入

欄位宣告的型別決定它存什麼。型別名稱照 SQLite 的規則判斷，另外多了 Qsql 自己的三種：

| 宣告 | 欄位的型別 |
|---|---|
| 名稱裡有 `INT`（`INTEGER`、`BIGINT`、`TINYINT`……） | `INTEGER` |
| 名稱裡有 `CHAR`、`CLOB` 或 `TEXT`（`VARCHAR(50)`……），以及 `STRING` | `TEXT`，長度不檢查 |
| 名稱裡有 `BLOB`，以及 `BYTEA` | `BLOB` |
| 名稱裡有 `REAL`、`FLOA` 或 `DOUB` | `REAL`（64 位元浮點數） |
| `NUMERIC`、`DECIMAL(10,2)`、`NUMBER`、`MONEY` 等 | `NUMERIC`：整數或實數，沒有小數部分的實數存成整數 |
| `BOOLEAN`、`BOOL` | `BOOLEAN`（Qsql 自己的） |
| `JSON`、`JSONB` | `JSON`（Qsql 自己的）：存入時解析 |
| `VECTOR(n)` | n 維向量（Qsql 自己的），每個分量是 32 位元浮點數 |
| 不寫型別、`ANY`，或其他名稱（`DATE`、`DATETIME`、`TIMESTAMP`……） | 任何值，原樣存 |

**存入時檢查型別，像 SQLite 的 `STRICT` 資料表。** 不會失真的轉換照做；其他不合的值是錯誤（`IntegrityError`，訊息和 SQLite 的 `STRICT` 資料表相同）：

| 欄位 | 接受 | 拒絕 |
|---|---|---|
| `INTEGER` | 整數；沒有小數部分的實數；寫成整數的文字（`'12'`、`' 12 '`、`'2.0'`、`'1e3'`）；`TRUE`／`FALSE`（存成 1、0） | 有小數的實數、其他文字、BLOB、向量 |
| `REAL`、`NUMERIC` | 數字；寫成數字的文字；`TRUE`／`FALSE` | 其他文字、BLOB、向量 |
| `TEXT` | 文字；數字與 `TRUE`／`FALSE`（存成它的文字） | BLOB、向量 |
| `BLOB` | BLOB | 其他 |
| `BOOLEAN` | `TRUE`／`FALSE`、整數 `1`／`0` | 其他 |
| `JSON` | 是 JSON 的文字（解析後存）、數字、`TRUE`／`FALSE` | 不是 JSON 的文字、BLOB、向量 |
| `VECTOR(n)` | n 維的向量 | 維度不對的向量、其他型別（包括寫成向量的文字） |

`NULL` 都可以存，除非欄位是 `NOT NULL`。寫上 `STRICT` 的資料表規則相同。

```python
db.execute("CREATE TABLE typed (n INTEGER, r REAL, t TEXT, d DATE, b BOOLEAN)")
db.execute("INSERT INTO typed VALUES ('12', 3, 45, '2025-07-01', TRUE)")
print(db.execute("SELECT n, typeof(n), r, t, typeof(t), d, b, typeof(b) FROM typed").first())
```

```output
(12, 'integer', 3.0, '45', 'text', '2025-07-01', True, 'boolean')
```

```sql error
INSERT INTO typed (n) VALUES ('12abc')
```

```output
IntegrityError: cannot store TEXT value in INTEGER column typed.n
```

查詢結果回到 Python 時，`BOOLEAN` 是 `True`／`False`，`JSON` 是 `dict`、`list` 等值，向量是 `list[float]`。`qsql.dbapi2` 照 `sqlite3` 的習慣，`BOOLEAN` 是 `0`／`1`，`JSON` 是文字。

## 比較與運算

查詢裡的運算照 SQLite 計算，包含它對不同型別的處理：

- 欄位和常值比較時，常值先照欄位的型別轉換（SQLite 的親和性）：`INTEGER` 欄位 `= '12'` 找得到 12。兩個常值之間不轉換：`1 = '1'` 是假。
- 不同型別的值可以比較：`NULL` 最小，再來是數字、文字、BLOB。
- 文字預設逐位元組比較（`BINARY`）。`COLLATE NOCASE` 不分 A 到 Z 的大小寫，`COLLATE RTRIM` 不管結尾的空白。欄位可以宣告成 `COLLATE NOCASE`。
- 文字參與算術時取開頭的數字：`'5x' + 1` 是 6，`'abc' + 1` 是 1。
- 除以零是 `NULL`；整數溢位時改用實數繼續算。`sum()` 的整數溢位和 SQLite 一樣是錯誤。
- `CAST(x AS 型別)` 照 SQLite 的規則轉換任何文字：`CAST('12abc' AS INTEGER)` 是 12。Qsql 另外可以寫 `x::型別`。
- 任何型別都可以當條件：數字 0 是假，文字先轉成數字。
- `LIKE` 不分 A 到 Z 的大小寫，`GLOB` 分大小寫。Qsql 另外有 `ILIKE`，不分任何字母的大小寫。

```sql
SELECT 1 = '1', '5x' + 1, 1 / 0, 9223372036854775807 + 1, CAST('12abc' AS INTEGER),
       'a ' = 'a' COLLATE RTRIM, 'ABC' LIKE 'a%', 'É' LIKE 'é', 'É' ILIKE 'é'
```

```output
(False, 6, None, 9.223372036854776e+18, 12, True, True, False, True)
```

Qsql 自己的型別在運算裡：`TRUE`、`FALSE` 和 `BOOLEAN` 欄位當成 1 與 0 計算，`typeof()` 是 `'boolean'`。比較（`=`、`<`、`BETWEEN`、`IN`、`LIKE`、`GLOB`、`IS NULL`）、`AND`／`OR`／`NOT` 與 `EXISTS` 的結果也是 `BOOLEAN`：`SELECT 1 = 1` 在 `qsql.connect()` 是 `True`、命令列印成 `true`、server 回傳 JSON 的 `true`，在 `qsql.dbapi2` 是 `1`（和 `sqlite3` 相同）；`(1 = 1) + 1` 是整數 2。`JSON` 欄位的值給 JSON 函式時是 JSON，其他地方是它的文字。向量可以用 `=` 比較，距離用 `vector_distance()`。

### 運算子

優先順序由低到高，和 SQLite 相同：

| 運算子 | 說明 |
|---|---|
| `OR` | |
| `AND` | |
| `NOT` | |
| `=` `==` `!=` `<>` `IS [NOT]` `IS [NOT] DISTINCT FROM` `[NOT] IN` `[NOT] BETWEEN` `[NOT] LIKE ... [ESCAPE ...]` `[NOT] GLOB` `[NOT] ILIKE` `ISNULL` `NOTNULL` `NOT NULL` | `IN` 的右邊可以是清單、子查詢或資料表名稱。`(a, b) = (1, 2)`、`(a, b) IN (SELECT ...)` 一次比較多個值 |
| `<` `<=` `>` `>=` | |
| `&` `\|` `<<` `>>` | 位元運算 |
| `+` `-` | |
| `*` `/` `%` | 整數相除得到整數（`7 / 2` 是 3） |
| `\|\|` `->` `->>` | 接文字；JSON 取值 |
| `COLLATE`、`::型別` | |
| 負號、`+`、`~` | |

另外有 `CASE WHEN ... THEN ... [ELSE ...] END`、`CASE x WHEN ... END`、`CAST(x AS 型別)`、`EXISTS (查詢)`，以及只回傳一個值的子查詢 `(查詢)`。`REGEXP` 與 `MATCH` 不能用。

## 查詢

```text
[WITH [RECURSIVE] 名稱 [(欄位, ...)] AS [[NOT] MATERIALIZED] (查詢), ...]
SELECT [DISTINCT | ALL] 項目, ...
  [FROM 來源 [聯結 來源 [ON 條件 | USING (欄位, ...)]] ...]
  [WHERE 條件]
  [GROUP BY 運算式, ...] [HAVING 條件]
  [WINDOW 名稱 AS (視窗), ...]
  [UNION [ALL] | INTERSECT | EXCEPT 另一個 SELECT ...]
  [ORDER BY 運算式 [COLLATE ...] [ASC | DESC] [NULLS FIRST | NULLS LAST], ...]
  [LIMIT n [OFFSET m] | LIMIT m, n | [OFFSET m ROWS] FETCH FIRST n ROWS ONLY]
```

- **來源**：資料表（`[main.]名稱 [AS 別名]`，可以加 `INDEXED BY 索引` 或 `NOT INDEXED`，Qsql 照樣自己挑讀法）、檢視、子查詢（別名可以不寫）、`(VALUES ...)`，會回傳列的函式 `json_each()`、`json_tree()`、`generate_series()`、`pragma_table_info()` 等，以及 Qsql 的 `retrieve()`。
- **聯結**：`JOIN`／`INNER JOIN`、`LEFT`、`RIGHT`、`FULL [OUTER] JOIN`、`CROSS JOIN`、`NATURAL JOIN`、逗號；條件寫 `ON` 或 `USING`。一個查詢區塊最多 60 個來源。
- **彙總**：`GROUP BY` 可以寫運算式、選取項目的編號或別名。和 SQLite 一樣，彙總旁邊可以放沒有分組的欄位；只有一個 `max()` 或 `min()` 時，它的值來自最大或最小的那一列。
- 單獨的 `VALUES (...), (...)`、沒有 `FROM` 的 `SELECT 1 + 2`、`SELECT DISTINCT` 都可以。

```sql
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE, age INTEGER, score REAL DEFAULT 1.5, prefs JSON);
CREATE TABLE memberships (user_id INTEGER, club TEXT, since INTEGER, PRIMARY KEY (user_id, club));
INSERT INTO users (name, email, age) VALUES ('amy', 'amy@example.com', 30), ('bob', 'bob@example.com', 25), ('carol', NULL, 35), ('dave', NULL, 25), ('erin', NULL, NULL);
INSERT INTO memberships VALUES (1, '登山社', 2021), (2, '登山社', 2023), (1, '讀書會', 2022), (9, '讀書會', 2024);

SELECT u.name, m.club
FROM users u RIGHT JOIN memberships m ON m.user_id = u.id
ORDER BY m.club, u.name
```

```output
('amy', '登山社')
('bob', '登山社')
(None, '讀書會')
('amy', '讀書會')
```

```sql
SELECT age, count(*) AS n, group_concat(name, '、' ORDER BY name) AS names
FROM users
WHERE age IS NOT NULL
GROUP BY age
ORDER BY n DESC, age
```

```output
(25, 2, 'bob、dave')
(30, 1, 'amy')
(35, 1, 'carol')
```

```sql
SELECT name, max(age) FROM users
```

```output
('carol', 35)
```

**`WITH` 與遞迴。** `WITH` 也可以放在 `INSERT`、`UPDATE`、`DELETE` 前面。

```sql
WITH RECURSIVE days(d) AS (
    SELECT date('2025-02-26')
    UNION ALL
    SELECT date(d, '+1 day') FROM days WHERE d < '2025-03-02'
)
SELECT d, strftime('%w', d) AS weekday FROM days
```

```output
('2025-02-26', '3')
('2025-02-27', '4')
('2025-02-28', '5')
('2025-03-01', '6')
('2025-03-02', '0')
```

**視窗函式。** 寫法是 `OVER (PARTITION BY ... ORDER BY ... 框架)`，框架可以是 `ROWS`、`RANGE`、`GROUPS`，可以加 `EXCLUDE`。`WINDOW 名稱 AS (...)` 定義具名的視窗。彙總函式也能加 `OVER`。

```sql
SELECT name, age,
       rank() OVER (ORDER BY age DESC) AS rank,
       sum(age) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS two,
       lag(name) OVER w AS before
FROM users
WHERE age IS NOT NULL
WINDOW w AS (ORDER BY id)
ORDER BY id
```

```output
('amy', 30, 2, 30, None)
('bob', 25, 3, 55, 'amy')
('carol', 35, 1, 60, 'bob')
('dave', 25, 3, 60, 'carol')
```

**沒有 `ORDER BY` 時的順序。** 單一資料表的查詢照主鍵的順序回傳。主鍵是 `INTEGER PRIMARY KEY`，或資料表沒有主鍵時，這就是 SQLite 的列號順序。主鍵是其他型別或好幾欄時，SQLite 照列號（寫入的先後），Qsql 照主鍵。要固定的順序，請寫 `ORDER BY`。

### 排序與索引

主鍵和索引本身是排好的。`ORDER BY` 要的順序和其中一個相同時，Qsql 直接照那個順序讀，不另外排序；有 `LIMIT` 時讀到夠了就停，不管符合條件的列有多少：

```sql
CREATE INDEX users_age ON users (age);
EXPLAIN SELECT name, age FROM users WHERE age >= 25 ORDER BY age DESC LIMIT 2
```

```output
('users: read by index users_age (0 equal column(s) and a range), from the last entry down',)
('users: the rows come in the order asked for: 2 read, nothing to sort',)
('result: 2 row(s)',)
```

這些情形會照主鍵或索引的順序讀：

| 查詢 | 用到的順序 |
|---|---|
| `ORDER BY id DESC LIMIT 20` | 主鍵，從尾端往回讀 |
| `WHERE age BETWEEN ? AND ? ORDER BY age` | `(age)` 的索引：範圍條件和排序是同一欄 |
| `WHERE club = ? ORDER BY user_id DESC LIMIT 10` | `(club, user_id)` 的索引：前面的欄位用 `=` 固定，接著的欄位就是順序 |
| `ORDER BY age LIMIT 10`（沒有可用的條件） | `(age)` 的索引，沿著它讀到 10 列為止 |

- `ORDER BY` 有好幾欄時，要和索引的欄位依序相同，而且方向一致（全部 `ASC`，或全部 `DESC`）。只有前幾欄相同時，照索引讀、每一小段再排序，有 `LIMIT` 時一樣可以提早停。
- 第一個排序欄位的 `NULLS FIRST`／`NULLS LAST` 寫不寫都可以用索引。後面的欄位要用預設的位置（`ASC` 時 `NULL` 在前，`DESC` 時在後）或是不會有 `NULL`，否則和「只有前幾欄相同」一樣處理。
- 沒有可用的條件、只為了順序而沿著索引讀時，其他條件是一列一列檢查的。符合的列太少時不會一路讀下去：讀過 1,024 個索引項之後，照目前符合的比例估計，湊滿 `LIMIT` 要讀的項目超過「資料表列數的八分之一加 1,024」，就改成把整張表讀一遍（`EXPLAIN` 會有一行 `given up after ...`）。常常這樣查的話，建一個「條件欄位在前、排序欄位在後」的索引，例如 `(status, created)`。
- 其他情形（依運算式排序、`ASC` 和 `DESC` 混用、join 或 `GROUP BY` 之後的排序）還是全部讀出來再排序。有 `LIMIT` 時只留需要的那幾列，記憶體不會跟著資料量成長：

```sql
EXPLAIN SELECT name, score FROM users ORDER BY score DESC LIMIT 2
```

```output
('users: full scan (5 rows)',)
('sort: the first 2 of 5 row(s) kept',)
('result: 2 row(s)',)
```

**排序值相同的列，順序是固定的。** 讀單一資料表的查詢（沒有 join、`GROUP BY`、`DISTINCT`），結果就像在 `ORDER BY` 的最後再加上主鍵，方向和最後一個排序欄位相同：`ORDER BY age` 等於 `ORDER BY age, id`，`ORDER BY age DESC` 等於 `ORDER BY age DESC, id DESC`。沒有主鍵的資料表用 `rowid`。不管查詢走哪一個索引，結果都一樣，所以用 `LIMIT`／`OFFSET` 分頁不會重複、也不會漏列：

```sql
SELECT club, user_id FROM memberships ORDER BY club DESC
```

```output
('讀書會', 9)
('讀書會', 1)
('登山社', 2)
('登山社', 1)
```

有 join、`GROUP BY` 或 `DISTINCT` 的查詢沒有這個保證：要固定的順序，請把足以區分每一列的欄位寫進 `ORDER BY`。

### EXPLAIN

`EXPLAIN 查詢`（`EXPLAIN QUERY PLAN` 也一樣）回傳 Qsql 實際的執行步驟，一步一列。查詢會真的執行一次，所以列數是真的；寫入的敘述只說明怎麼找到要改的列，不會寫入。格式是 Qsql 自己的，和 SQLite 的不同。

- 每張表一行，說明怎麼讀：`full scan (N rows)`、`read by primary key ...`、`read by index 名稱 ...`、`read in the order of index 名稱 ...`。索引裡已經有查詢要讀的每一欄時，這一行最後是 `, without the table`：只讀索引，不讀資料表。
- 只有 `SELECT count(*) FROM 資料表` 時是 `the table knows how many rows it has (N)`：不必讀任何一列。
- join 的資料表不一定照寫的順序讀，`EXPLAIN` 列出實際的順序。
- 接著是排序（`sort: ...`）與結果的列數（`result: N row(s)`）。

```sql
EXPLAIN SELECT name FROM users WHERE email = 'bob@example.com'
```

```output
('users: read by index sqlite_autoindex_users_1 (1 equal column(s))',)
('result: 1 row(s)',)
```

```sql
EXPLAIN SELECT age FROM users WHERE age = 25
```

```output
('users: read by index users_age (1 equal column(s)), without the table',)
('result: 2 row(s)',)
```

```sql
EXPLAIN SELECT count(*) FROM users
```

```output
('users: the table knows how many rows it has (5)',)
('result: 1 row(s)',)
```

## 函式

除了 `coalesce`、`ifnull`、`iif`、`concat`、`concat_ws`、`typeof`、`quote` 等本來就處理 `NULL` 的函式，參數有 `NULL` 時結果就是 `NULL`，和 SQLite 相同。

| 種類 | 函式 |
|---|---|
| 文字 | `length`、`octet_length`、`lower`、`upper`、`substr`／`substring`、`trim`、`ltrim`、`rtrim`、`replace`、`instr`、`concat`、`concat_ws`、`printf`／`format`、`quote`、`hex`、`unhex`、`char`、`unicode`、`like(模式, 文字[, 跳脫])`、`glob(模式, 文字)` |
| 數字 | `abs`、`round`、`ceil`／`ceiling`、`floor`、`trunc`、`sign`、`mod`、`pi`、`sqrt`、`exp`、`ln`、`log`、`log10`、`log2`、`pow`／`power`、`sin`、`cos`、`tan`、`asin`、`acos`、`atan`、`atan2`、`sinh`、`cosh`、`tanh`、`asinh`、`acosh`、`atanh`、`degrees`、`radians`、`random`、`randomblob`、`zeroblob` |
| 比較與 `NULL` | `coalesce`、`ifnull`、`nullif`、`iif`／`if`、多個參數的 `min`、`max`、`typeof`、`likely`、`unlikely`、`likelihood` |
| 日期與時間 | `date`、`time`、`datetime`、`julianday`、`unixepoch`、`strftime`、`timediff`、`current_date`、`current_time`、`current_timestamp`。修飾詞與 SQLite 相同（`'+1 day'`、`'start of month'`、`'end of month'`、`'weekday 0'`、`'weekday -1'`、`'unixepoch'`、`'localtime'`、`'utc'`、`'subsec'`……） |
| JSON | `json`、`json_array`、`json_object`、`json_extract`、`->`、`->>`、`json_insert`、`json_replace`、`json_set`、`json_remove`、`json_patch`、`json_array_length`、`json_type`、`json_valid`、`json_quote`、`json_pretty` |
| 會回傳列的函式（放在 `FROM`） | `json_each`、`json_tree`、`generate_series(起, 迄[, 間隔])`，以及 `pragma_table_info` 等 `pragma_` 開頭的函式 |
| 彙總 | `count`、`sum`、`total`、`avg`、`min`、`max`、`group_concat`／`string_agg`、`json_group_array`、`json_group_object`。都可以加 `DISTINCT`、括號裡的 `ORDER BY`，以及 `FILTER (WHERE ...)` |
| 視窗 | `row_number`、`rank`、`dense_rank`、`percent_rank`、`cume_dist`、`ntile`、`lag`、`lead`、`first_value`、`last_value`、`nth_value`，以及加上 `OVER` 的彙總函式 |
| 上一個敘述 | `changes()`、`total_changes()`、`last_insert_rowid()` |
| Qsql 自己的 | `vector_distance(a, b[, 方式])`（`'l2'` 是預設，另有 `'l1'`、`'cosine'`（1 減餘弦）、`'dot'`（內積的負值））、`vector_dims(v)`、`least`／`greatest`（多個參數的 `min`／`max`）、`char_length`（`length`）、`now()`（`current_timestamp`）、`qsql_version()` |

`'localtime'` 與 `'utc'` 依這台機器的時區換算，設了 `TZ` 環境變數就依它（Windows 上寫成 `EST5EDT` 這種形式：三個字母的名稱加上比 UTC 晚幾小時，東八區是 `CST-8`；其他系統寫時區的名稱，例如 `Asia/Taipei`），算法和 SQLite 相同：1970 年以前與 2037 年以後的日期，用 2000 年前後某一年同一天的時差。

SQLite 自己的版本之間答案不同的地方，Qsql 和 3.55（2026-12-07 發布）相同。手上的 SQLite 比較舊時，會看到不同答案的主要是這幾處：實數轉成文字時寫出能讀回原值的位數（`CAST(0.1 + 0.2 AS TEXT)` 是 `0.30000000000000004`，3.49 以前的 SQLite 是 `0.3`）；3.54 新增的修飾詞 `'weekday -1'`（往回找星期一）、`'end of month'`、`'end of year'`、`'end of day'`，與 `printf` 的 `%j`、`%J`（寫成 JSON 字串）；`datetime('2024-03-15 24:00:00')` 寫成實際的那一天 `2024-03-16 00:00:00`；`printf('')` 是空字串；`'inf'` 這個字在算術與 `CAST(... AS REAL)` 裡是無限大。完整的對照表在[工作清單](../ROADMAP.md#和-sqlite-不同的地方)。

程式自己的函式、彙總函式與排序規則見 [Python 介面](python.md#sql-函式彙總函式與排序規則)。

SQLite 有而 Qsql 沒有的函式：`sqlite_version()`、`sqlite_source_id()`、`sqlite_compileoption_get()`／`used()`、`sqlite_offset()`、`load_extension()`、`subtype()`、`json_error_position()`，以及二進位 JSON 的 `jsonb` 系列。呼叫它們會得到 `unknown function` 的錯誤。

```sql
SELECT printf('%5.2f|%-4s|%05d', 3.14159, 'ab', 42), format('%,d', 1234567), substr('繁體中文檢索', 3, 2), length('繁體中文'),
       date('2024-01-31', '+1 month'), strftime('%Y 第 %W 週', '2024-12-30'), timediff('2024-03-01', '2024-02-01')
```

```output
(' 3.14|ab  |00042', '1,234,567', '中文', 4, '2024-03-02', '2024 第 53 週', '+0000-01-00 00:00:00.000')
```

```sql
SELECT date('2024-03-15', 'end of month'), date('2024-03-15', 'weekday -1'), datetime('2024-03-15 24:00:00'),
       printf('%j', '他說 "好"'), CAST(0.1 + 0.2 AS TEXT), 'inf' + 0
```

```output
('2024-03-31', '2024-03-11', '2024-03-16 00:00:00', '他說 \\"好\\"', '0.30000000000000004', inf)
```

```sql
UPDATE users SET prefs = json_object('tags', json_array('登山', '閱讀')) WHERE id = 3;
SELECT prefs ->> '$.tags[1]', json_array_length(prefs, '$.tags'),
       round(vector_distance([1, 0], [0, 1]), 3), vector_distance([1, 0], [0, 1], 'cosine')
FROM users WHERE id = 3
```

```output
('閱讀', 2, 1.414, 1.0)
```

```sql
SELECT key, value FROM json_each('{"台北": 1, "花蓮": 2}') ORDER BY value DESC
```

```output
('花蓮', 2)
('台北', 1)
```

## 資料表

```text
CREATE [TEMP] TABLE [IF NOT EXISTS] 名稱 (
    欄位 [型別] [限制 ...], ...
    [, 資料表的限制 ...]
) [STRICT] [WITHOUT ROWID]
CREATE [TEMP] TABLE [IF NOT EXISTS] 名稱 AS 查詢
```

| 欄位的限制 | |
|---|---|
| `PRIMARY KEY [ASC \| DESC] [衝突子句] [AUTOINCREMENT]` | |
| `NOT NULL [衝突子句]`、`UNIQUE [衝突子句]` | |
| `CHECK (條件)` | |
| `DEFAULT 常值`、`DEFAULT (運算式)`、`DEFAULT CURRENT_TIMESTAMP` | |
| `COLLATE BINARY` 或 `COLLATE NOCASE` | 欄位只能宣告這兩種。`RTRIM` 與程式註冊的排序規則只能用在查詢裡 |
| `REFERENCES 資料表 [(欄位)] [ON DELETE ...] [ON UPDATE ...] [DEFERRABLE INITIALLY DEFERRED]` | 見[外鍵](#外鍵) |
| `[GENERATED ALWAYS] AS (運算式) [VIRTUAL \| STORED]` | 產生的欄位 |
| `CONSTRAINT 名稱` | 放在任何一個限制前面 |

資料表的限制有 `PRIMARY KEY (a, b)`、`UNIQUE (a, b)`、`CHECK (...)`、`FOREIGN KEY (a) REFERENCES ...`。衝突子句是 `ON CONFLICT ABORT | FAIL | ROLLBACK | IGNORE | REPLACE`，意思和 SQLite 相同。

```sql
CREATE TABLE orders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users (id),
    item TEXT NOT NULL COLLATE NOCASE,
    qty INTEGER NOT NULL CHECK (qty > 0),
    price REAL NOT NULL,
    total REAL AS (qty * price),
    created TEXT DEFAULT CURRENT_TIMESTAMP
);
INSERT INTO orders (user_id, item, qty, price) VALUES (1, 'Pen', 2, 20.0), (2, 'paper', 10, 1.5)
RETURNING id, item, total, length(created)
```

```output
(1, 'Pen', 40.0, 19)
(2, 'paper', 15.0, 19)
```

```sql error
INSERT INTO orders (user_id, item, qty, price) VALUES (1, 'pen', 0, 20.0)
```

```output
IntegrityError: CHECK constraint failed: qty > 0
```

- **自動編號**：單一欄位的 `INTEGER PRIMARY KEY` 就是 `rowid`。沒給值時取目前最大的值加一，和 SQLite 相同；加上 `AUTOINCREMENT` 則不會重用刪掉的號碼，用過的最大值記在 `sqlite_sequence`。
- **沒有主鍵的資料表**有一個隱藏的列號，用 `rowid`（或 `oid`、`_rowid_`）讀得到。
- **主鍵是其他型別或好幾欄時**，主鍵的欄位不能是 `NULL`，這種資料表也沒有 `rowid`，和 SQLite 的 `WITHOUT ROWID` 資料表一樣。`WITHOUT ROWID` 可以寫，意思相同。
- `VECTOR` 與 `JSON` 欄位不能當主鍵，也不能建索引。
- **暫存資料表**（`CREATE TEMP TABLE`）只在記憶體裡，不寫進檔案，最後一個連線關閉時消失。同一個行程裡連到同一個檔案的連線都看得到它（SQLite 的暫存資料表只屬於一個連線）。暫存的檢視與觸發器也是這樣。讀它時直接寫名稱，或寫 `temp.名稱`；它的名稱不能和檔案裡的資料表相同。它們列在 `sqlite_temp_master`，不在 `sqlite_master`。
- `CREATE TABLE ... AS 查詢` 用查詢結果建表。欄位的型別取自查詢讀的欄位，算出來的欄位沒有型別。
- 建表、建索引、改表都是交易的一部分，可以和資料一起回滾。

```sql
ALTER TABLE users ADD COLUMN note TEXT DEFAULT 'n/a';
ALTER TABLE users RENAME COLUMN note TO memo;
ALTER TABLE memberships RENAME TO clubs;
SELECT type, name FROM sqlite_master WHERE tbl_name IN ('users', 'clubs') ORDER BY type, name
```

```output
('index', 'sqlite_autoindex_clubs_1')
('index', 'sqlite_autoindex_users_1')
('index', 'users_age')
('table', 'clubs')
('table', 'users')
```

- `ALTER TABLE` 有 `ADD [COLUMN]`、`RENAME [COLUMN] 舊 TO 新`、`RENAME TO 新名稱`、`DROP [COLUMN]`，限制和 SQLite 相同：例如加上的欄位不能是 `PRIMARY KEY` 或 `UNIQUE`，`NOT NULL` 的欄位要有預設值，索引用到的欄位不能刪。
- `DROP TABLE [IF EXISTS]`、`DROP INDEX`、`DROP VIEW`、`DROP TRIGGER`。刪除資料表時，它的索引、觸發器與檢索索引一起刪掉。

### 外鍵

`REFERENCES` 與 `FOREIGN KEY` 照 SQLite 的規則檢查。`ON DELETE`／`ON UPDATE` 可以是 `CASCADE`、`SET NULL`、`SET DEFAULT`、`RESTRICT`、`NO ACTION`。`DEFERRABLE INITIALLY DEFERRED` 與 `PRAGMA defer_foreign_keys` 把檢查延到提交時。`PRAGMA foreign_key_check` 列出找不到對應的列，`PRAGMA foreign_key_list(資料表)` 列出定義。

**預設是開著的。** `qsql.connect`、Node.js、C 介面與 server 一開始就檢查外鍵。`qsql.dbapi2` 和 SQLite 一樣預設關閉，要先 `PRAGMA foreign_keys = ON`。

```sql
CREATE TABLE teams (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE players (id INTEGER PRIMARY KEY, team_id INTEGER REFERENCES teams (id) ON DELETE CASCADE);
INSERT INTO teams VALUES (1, '藍隊'), (2, '紅隊');
INSERT INTO players VALUES (10, 1), (11, 1), (12, 2);
DELETE FROM teams WHERE id = 1;
SELECT id, team_id FROM players
```

```output
(12, 2)
```

```sql error
INSERT INTO players VALUES (13, 7)
```

```output
IntegrityError: FOREIGN KEY constraint failed
```

### 檢視與觸發器

```text
CREATE [TEMP] VIEW [IF NOT EXISTS] 名稱 [(欄位, ...)] AS 查詢
CREATE [TEMP] TRIGGER [IF NOT EXISTS] 名稱 [BEFORE | AFTER | INSTEAD OF]
    INSERT | DELETE | UPDATE [OF 欄位, ...] ON 資料表或檢視 [FOR EACH ROW] [WHEN 條件]
BEGIN 敘述; ... END
```

- 檢視用起來就像資料表，可以再接 join、子查詢與其他檢視。檢視本身不能寫入，除非有 `INSTEAD OF` 觸發器。
- 觸發器裡可以寫 `INSERT`、`UPDATE`、`DELETE`、`SELECT`，用 `NEW.欄位`、`OLD.欄位` 讀這一列。`RAISE(IGNORE)`、`RAISE(ABORT, 訊息)`、`RAISE(FAIL, ...)`、`RAISE(ROLLBACK, ...)` 和 SQLite 相同。

```sql
CREATE VIEW club_sizes AS SELECT club, count(*) AS n FROM clubs GROUP BY club;
CREATE TABLE audit (who TEXT, old_age INTEGER, new_age INTEGER);
CREATE TRIGGER users_age_log AFTER UPDATE OF age ON users WHEN NEW.age <> OLD.age
BEGIN
    INSERT INTO audit VALUES (NEW.name, OLD.age, NEW.age);
END;
UPDATE users SET age = age + 1 WHERE name IN ('amy', 'bob');
SELECT * FROM audit ORDER BY who
```

```output
('amy', 30, 31)
('bob', 25, 26)
```

```sql
SELECT * FROM club_sizes ORDER BY club
```

```output
('登山社', 2)
('讀書會', 2)
```

## 索引

```text
CREATE [UNIQUE] INDEX [IF NOT EXISTS] 名稱 ON 資料表 (欄位或運算式 [COLLATE ...] [ASC | DESC], ...) [WHERE 條件]
```

- 索引的欄位可以是運算式（`lower(email)`），也可以只收部分的列（`WHERE`）。
- `UNIQUE` 與 `PRIMARY KEY` 會自動建一個索引，名稱和 SQLite 一樣是 `sqlite_autoindex_資料表_n`。
- 查詢用到 `=`、`IN` 或範圍條件時，自動選用主鍵或索引；`ORDER BY` 的順序和主鍵或索引相同時也會用到（見[排序與索引](#排序與索引)）。用 `EXPLAIN` 看選了哪一個。
- `ANALYZE` 與 `REINDEX` 可以寫，不做任何事：Qsql 的索引一直是最新的，讀法也不靠統計資料。

```sql
CREATE INDEX users_email_lower ON users (lower(email)) WHERE email IS NOT NULL;
EXPLAIN SELECT name FROM users WHERE lower(email) = 'amy@example.com' AND email IS NOT NULL
```

```output
('users: read by index users_email_lower (1 equal column(s))',)
('result: 1 row(s)',)
```

## 寫入

```text
[WITH ...] INSERT [OR 衝突處理] INTO 資料表 [(欄位, ...)] VALUES (...), ... | 查詢 | DEFAULT VALUES
    [ON CONFLICT [(欄位, ...) [WHERE ...]] DO NOTHING | DO UPDATE SET ... [WHERE ...]] ...
    [RETURNING ...]
REPLACE INTO ...（等於 INSERT OR REPLACE）
[WITH ...] UPDATE [OR 衝突處理] 資料表 SET 欄位 = 值, (a, b) = (...) [FROM ...] [WHERE ...] [RETURNING ...]
[WITH ...] DELETE FROM 資料表 [WHERE ...] [RETURNING ...]
```

衝突處理是 `ABORT`（預設）、`FAIL`、`ROLLBACK`、`IGNORE`、`REPLACE`，意思和 SQLite 相同。

```sql
INSERT INTO users (id, name, age) VALUES (1, 'amy', 40)
ON CONFLICT (id) DO UPDATE SET age = excluded.age, memo = '已更新'
RETURNING id, name, age, memo
```

```output
(1, 'amy', 40, '已更新')
```

`excluded.欄位` 是想寫入的值；直接寫欄位名稱是原本那一列的值。

```sql
UPDATE users SET score = score + o.total FROM orders o WHERE o.user_id = users.id RETURNING name, score
```

```output
('amy', 41.5)
('bob', 16.5)
```

```sql
DELETE FROM users WHERE age IS NULL RETURNING name
```

```output
('erin',)
```

- 沒有 `RETURNING` 時，`qsql.connect` 的 `INSERT`、`UPDATE`、`DELETE` 回傳一欄 `rows_affected`。`changes()`、`last_insert_rowid()` 和 SQLite 一樣，是上一個寫入敘述的數字；`qsql.connect` 的這兩個數字是每個執行緒各自的。
- 一個敘述是一次改動，最後才檢查唯一性：`UPDATE t SET id = id + 1` 這種讓列換到彼此號碼上的更新會成功。SQLite 一列一列檢查，可能在中途失敗。

## 交易

```python
db.execute("BEGIN")
db.execute("INSERT INTO users (name) VALUES ('暫時的')")
db.execute("SAVEPOINT s1")
db.execute("INSERT INTO users (name) VALUES ('也是暫時的')")
db.execute("ROLLBACK TO s1")
db.execute("RELEASE s1")
print(db.execute("SELECT name FROM users WHERE name LIKE '%暫時的'").rows)
db.execute("ROLLBACK")
print(db.execute("SELECT name FROM users WHERE name LIKE '%暫時的'").rows)
```

```output
[('暫時的',)]
[]
```

- `BEGIN [DEFERRED | IMMEDIATE | EXCLUSIVE] [TRANSACTION]`、`COMMIT`／`END`、`ROLLBACK`，以及 `SAVEPOINT 名稱`、`RELEASE [SAVEPOINT] 名稱`、`ROLLBACK [TRANSACTION] TO [SAVEPOINT] 名稱`。沒有交易時的 `SAVEPOINT` 會開始一筆交易，和 SQLite 相同。
- **`BEGIN` 一開始就拿到寫入權**，三種寫法都一樣，像 SQLite 的 `BEGIN IMMEDIATE`：交易期間，別的連線與行程的寫入會等它結束，查詢不必等。
- 不在交易裡的寫入敘述各自提交。
- 提交要等資料確實寫進磁碟。沒有改動任何資料的提交不必等，也不寫檔案：只有查詢的交易、沒有符合任何列的 `DELETE` 或 `UPDATE`、資料表已經存在的 `CREATE TABLE IF NOT EXISTS`。所以把查詢包在 `BEGIN … COMMIT` 裡不會變慢。
- 交易裡的敘述看得到自己還沒提交的資料（`retrieve()` 例外，它只讀已提交的資料）。
- 交易裡一個敘述失敗，只有那個敘述不算，交易維持開啟（`OR ROLLBACK` 與 `RAISE(ROLLBACK, ...)` 例外）。
- 交易屬於誰：`qsql.connect` 是開啟它的執行緒，`qsql.dbapi2` 是連線，server 是 session。見 [Python 介面](python.md#交易與執行緒)。

## PRAGMA

寫法是 `PRAGMA 名稱`、`PRAGMA 名稱 = 值`、`PRAGMA 名稱(值)`，以及放在 `FROM` 裡的 `pragma_名稱(值)`。

| 種類 | PRAGMA |
|---|---|
| 列出資料庫的內容，欄位和 SQLite 相同 | `table_info`、`table_xinfo`、`table_list`、`index_list`、`index_info`、`index_xinfo`、`foreign_key_list`、`foreign_key_check`、`database_list`、`collation_list` |
| 設定，有作用 | `foreign_keys`、`defer_foreign_keys`、`recursive_triggers`、`query_only`、`busy_timeout`（毫秒） |
| 存在檔案裡的數字 | `user_version`、`application_id` |
| 回報 Qsql 的狀態 | `journal_mode`（一律是 `wal`，記憶體資料庫是 `memory`）、`page_size`（16384）、`page_count`、`freelist_count`、`cache_size`（記憶體預算，以 KiB 計的負數）、`encoding`（`UTF-8`）、`data_version`、`schema_version` |
| 做事 | `integrity_check`、`quick_check`（執行 `check()`，正常時回傳 `ok`）、`wal_checkpoint`（寫一個 checkpoint）、`incremental_vacuum`（執行 `VACUUM`） |
| 接受，沒有作用 | 設定 `journal_mode`、`synchronous`、`cache_size`、`page_size`、`temp_store`、`mmap_size`、`locking_mode`、`auto_vacuum`，以及 `optimize`。不認得的 PRAGMA 和 SQLite 一樣不回傳任何東西 |
| 拒絕 | `case_sensitive_like = ON`、把 `encoding` 設成 UTF-8 以外的值：它們會改變查詢的答案 |

`qsql.connect` 的設定屬於開啟的資料庫：同一個行程裡用 `qsql.connect` 連到這個檔案的連線，共用同一組設定。`qsql.dbapi2` 的設定屬於連線，server 的屬於 session（`X-Qsql-Session`）。

```sql
PRAGMA user_version = 3;
SELECT name, type, pk, hidden FROM pragma_table_xinfo('orders') WHERE name IN ('id', 'item', 'total')
```

```output
('id', 'INTEGER', 1, 0)
('item', 'TEXT', 0, 0)
('total', 'REAL', 0, 2)
```

和 SQLite 一樣，`table_info` 不列產生的欄位，`table_xinfo` 列出它們（`hidden` 是 2 或 3）。

**`sqlite_master`**（也叫 `sqlite_schema`）列出資料表、索引、檢視與觸發器，`sql` 欄是建立它的敘述。暫存的列在 `sqlite_temp_master`。`sqlite_sequence` 是 `AUTOINCREMENT` 用過的最大號碼。

## 檢索

Qsql 自己的敘述：

```text
CREATE RETRIEVAL INDEX [IF NOT EXISTS] 名稱 ON 資料表 (文字欄位, ...)
    [CHUNK WHOLE | CHUNK 大小 [OVERLAP n]]
    [VECTOR 欄位 [MODEL '名稱'] | EMBED WITH '模型' [DIMENSION n] [ASYNC]]
    [FILTER (欄位, ...)] [TENANT 欄位] [ACL 欄位] [ANALYZER '名稱']
DROP RETRIEVAL INDEX [IF EXISTS] 名稱
REFRESH RETRIEVAL INDEX 名稱
ALTER RETRIEVAL INDEX 名稱 REBUILD [(文字欄位, ...)] [和 CREATE 相同的子句]
ALTER RETRIEVAL INDEX 名稱 SWITCH [FORCE]
ALTER RETRIEVAL INDEX 名稱 ROLLBACK
ALTER RETRIEVAL INDEX 名稱 DROP GENERATION n

SELECT ... FROM retrieve(索引, text => ..., vector => ..., mode => ..., fusion => ..., window => ..., model => ..., generation => ...) [別名]
    [JOIN ...] [WHERE ...] [AS PRINCIPAL '使用者']
    [LIMIT k | FETCH [APPROX [(召回)]] FIRST k ROWS ONLY]

SET MEMBERSHIP '使用者' GROUPS ('群組', ...)
SET FUSION PROFILE 'json' | NONE [ON 索引]
WHY NOT ROW (主鍵值, ...) [CHUNK n] 查詢
```

每一項的意思與範例在[檢索](retrieval.md)與 [embedding 模型](embedding.md)。

## 系統函式

這些是 Qsql 自己的，只能單獨寫成一個敘述 `SELECT 函式(常值, ...)`，不能放在 `FROM` 裡，也不能用參數：

| 敘述 | 回傳 |
|---|---|
| `SELECT tables()` | 每張資料表一列：名稱、列數、欄位、主鍵、索引、檢索索引 |
| `SELECT retrieval_indexes()` | 每個檢索索引的每個世代一列：文件數、段落數、向量的狀態、角色、建置進度 |
| `SELECT embeddings('索引')` | 每個段落的向量狀態：`current`、`pending`、`failed` |
| `SELECT embed_pending()` | 立刻把等待中的向量算完，回傳算了幾個 |
| `SELECT status()` | 整個資料庫的狀態（JSON）：格式、提交序號、大小、記憶體 |
| `SELECT analyzers()`、`SELECT analyze('zh_tw', '文字')` | 可用的斷詞方式；一段文字斷出來的詞 |
| `SELECT check()` | 檢查索引與資料是否一致 |
| `CHECKPOINT` | 立刻寫一個 checkpoint |
| `VACUUM` | 把檔案裡空出來的空間還給檔案系統，結果是一列 `freed_bytes`（檔案少了多少位元組）。見[維運](operations.md#檔案大小) |

```sql
SELECT analyze('zh_tw', '颱風假')
```

```output
('颱',)
('颱風',)
('風',)
('風假',)
('假',)
```

```python
for name, rows, columns, primary_key, indexes, retrieval in db.execute("SELECT tables()"):
    print(name, rows, primary_key, [ix["name"] for ix in indexes])
```

```output
audit 3 [] []
clubs 4 ['user_id', 'club'] []
orders 2 ['id'] []
players 1 ['id'] []
teams 1 ['id'] []
typed 1 [] []
users 4 ['id'] ['sqlite_autoindex_users_1', 'users_age', 'users_email_lower']
```

## 和 SQLite 不同的地方

查詢與運算的結果照 SQLite 計算。刻意不同的只有下面這些：

| 項目 | SQLite | Qsql | 為什麼 |
|---|---|---|---|
| 把不合型別的值存進欄位：`'12abc'` 或 `1.5` 存進 `INTEGER` 欄位、文字存進 `BLOB` 欄位 | 照存 | 錯誤，和 SQLite 的 `STRICT` 資料表相同 | 型別寫錯時當場知道，不會存進去以後才發現 |
| `ANY`、`DATE`、`DATETIME`、`TIMESTAMP` 等 SQLite 歸為 `NUMERIC` 的型別名稱 | `'12'` 存成整數 12 | 任何值原樣存 | 日期常存成文字，原樣存才不會被改掉 |
| `STRING` 型別 | `NUMERIC`：`'12'` 存成 12 | `TEXT` | 寫 `STRING` 的人要的是文字 |
| `BOOLEAN`、`JSON`、`VECTOR(n)` | 沒有這些型別 | 真正的型別，存入時檢查。`typeof()` 是 `'boolean'`、`'json'`、`'vector'`；`TRUE`、`FALSE` 與比較的結果也是 `BOOLEAN`（SQLite 的 `typeof(1 = 1)` 是 `'integer'`） | 檢索與應用程式需要它們 |
| `upper('é')`、`lower('É')` | 只轉換 A 到 Z | 轉換每個字母 | 英文以外的文字也要能轉大小寫 |
| 不是日期的值後面接 `'localtime'` 或 `'utc'`，例如少寫了 `'unixepoch'` 的 `datetime(1704067200.0, 'localtime')` | 從 2000-01-01 算起，回傳一個日期 | `NULL` | 不是日期的值不該變成看起來正常的日期 |
| JSON 物件裡重複的名稱 | 全部保留，取值時取第一個 | 只留最後一個 | 和大多數 JSON 程式庫相同 |
| JSON 裡的數字與跳脫 | 照原樣寫回（`1e3`、`-2.50`、`\u00e9`） | 重寫（`1000.0`、`-2.5`、`é`） | Qsql 解析後再寫出 JSON |
| JSON5（`{a:1}`、結尾的逗號） | 接受 | 錯誤 | 只接受標準的 JSON |
| 無限大放進 JSON：`json_array(9e999)` | `[9.0e+999]` | `[null]` | 標準的 JSON 沒有無限大 |
| `REAL` 欄位裡的 `-0.0` | 3.55 起保留負號 | 存成 `0.0`（沒有宣告型別的欄位原樣保留） | `REAL` 欄位只有一個零，索引與比較不必分兩種 |
| `json_each`、`json_tree` 的 `id` | 內部的位置 | 另一種編號 | 只保證每個節點不同 |
| 一段文字裡混用 `?`、`$1`、`:name` | 可以 | 錯誤 | 混用時哪個值給哪個參數很容易弄錯 |
| 雙引號寫的名稱不是任何欄位：`SELECT "abc"` | 當成文字 `'abc'` | 錯誤：`no such column` | SQLite 自己也建議不要依賴這個行為 |
| 主鍵不是 `INTEGER PRIMARY KEY` 時，主鍵欄位存 `NULL` | 可以 | 錯誤 | 主鍵要能找到唯一的一列 |
| 這種資料表的 `rowid` | 有 | 沒有，像 `WITHOUT ROWID` | 列直接照主鍵存 |
| 這種資料表沒有 `ORDER BY` 時的順序 | 寫入的先後 | 主鍵的順序 | 同上 |
| 讓列換到彼此鍵值上的 `UPDATE`（`SET id = id + 1`） | 可能失敗 | 成功 | 一個敘述是一次改動，最後才檢查唯一性 |
| 暫存資料表、檢視與觸發器 | 屬於一個連線；名稱可以和檔案裡的資料表相同，這時 `名稱` 指暫存的那一個 | 同一個行程連到同一個檔案的連線共用；名稱不能和檔案裡的資料表相同 | 同一個行程的連線共用同一個開啟的資料庫，一個名稱只對應一張資料表 |
| 外鍵的檢查 | 預設關閉 | `qsql.connect`、Node.js、C 與 server 預設開啟；`qsql.dbapi2` 照 SQLite 預設關閉 | 新程式不必記得打開；為 `sqlite3` 寫的程式行為不變 |
| `BEGIN`（`DEFERRED`） | 第一次寫入時才鎖 | 一開始就拿到寫入權 | 交易不會在中途因為別人先寫入而失敗 |
| 欄位宣告 `COLLATE RTRIM` 或程式註冊的排序規則 | 可以 | 錯誤；查詢裡每種排序規則都能用 | 檔案只記得欄位是不是 `NOCASE` |
| `PRAGMA case_sensitive_like = ON`、`PRAGMA encoding = 'UTF-16'` | 可以 | 錯誤 | 會改變查詢的答案；檔案一律是 UTF-8 |
| `PRAGMA page_size`、`cache_size`、`compile_options`、`function_list` 等 | SQLite 的數字與清單 | Qsql 自己的數字，或空的清單 | 兩者的儲存方式不同 |
| `EXPLAIN`、`EXPLAIN QUERY PLAN` | SQLite 的位元組碼或計畫 | Qsql 的執行步驟 | 兩者的執行方式不同 |
| `ATTACH`、`VACUUM INTO`、虛擬資料表（`CREATE VIRTUAL TABLE`）、擴充模組（`load_extension`） | 有 | 沒有 | 一個敘述只讀寫一個檔案：要搬資料就同時開兩個連線，複製檔案用 `backup()`。全文與向量檢索用檢索索引 |
| `sqlite_version()` 等 SQLite 自己的函式、`jsonb` 系列 | 有 | 沒有 | 見[函式](#函式) |

不支援的寫法會得到錯誤訊息，不會被悄悄忽略：

```sql error
ATTACH 'other.qsql' AS other
```

```output
InvalidError: invalid input: sql: ATTACH is not supported: a statement reads one file. Open the other file beside it and copy between the two connections (at byte 0)
```

## 上限

| 項目 | 上限 |
|---|---|
| 資料表、欄位、索引的名稱 | 128 位元組 |
| 主鍵或索引項目（編碼後） | 2,048 位元組 |
| `VECTOR(n)` 欄位 | 65,536 維 |
| 檢索索引的向量 | 4,096 維 |
| 一個查詢區塊的 `FROM` 項目 | 60 個 |
| 一次送給模型的文字 | 64 段 |

```python
db.close()
```
