# SQL 語法參考

Qsql 的 SQL 是常見寫法的一個子集，再加上檢索用的敘述。這份文件列出支援的部分；最後一節列出不支援的部分。檢索索引與 `retrieve()` 的細節在[檢索](retrieval.md)。

範例都在同一個資料庫上執行：

```python
import qsql

db = qsql.connect("ref.qsql")
```

## 寫法

- **名稱**：英文字母、數字與底線，不分大小寫（一律轉成小寫）。要保留大小寫、用中文或用到保留字，就用雙引號：`"部門"`、`"select"`。
- **字串**：單引號；字串裡的單引號寫兩次：`'it''s'`。沒有反斜線跳脫。
- **數字**：`42`、`3.14`、`1e-3`。沒有小數點也沒有指數的是整數。
- **向量**：`[0.1, 0.2, 0.3]`，裡面只能是數字。
- **其他常值**：`TRUE`、`FALSE`、`NULL`。沒有 BLOB 與 JSON 的常值：BLOB 用參數傳，JSON 寫成字串。
- **參數**：`?`（依出現順序）或 `$1`、`$2`（指定第幾個）。一段文字裡只能用其中一種。
- **註解**：`-- 到行尾` 與 `/* 區塊 */`。
- **多個敘述**：用 `;` 分開，依序執行，遇到第一個錯誤就停。同一段文字的敘述共用同一組參數。

```python
print(db.execute("SELECT ? || '，' || ?, [1, 2.5], 7 / 2, 7 / 2.0", ("你好", "世界")).first())
```

```output
('你好，世界', [1.0, 2.5], 3, 3.5)
```

## 型別

| 寫法 | 型別 | 說明 |
|---|---|---|
| `INTEGER`、`INT`、`BIGINT`、`SMALLINT` | 整數 | 64 位元 |
| `REAL`、`FLOAT`、`DOUBLE`、`DOUBLE PRECISION` | 實數 | 64 位元浮點數；不能存 NaN |
| `TEXT`、`VARCHAR`、`CHAR`、`STRING` | 文字 | 可以寫 `VARCHAR(50)`，但長度不檢查 |
| `BOOLEAN`、`BOOL` | 布林 | |
| `BLOB`、`BYTEA` | 位元組 | |
| `JSON`、`JSONB` | JSON | 寫入文字時會解析；不是合法的 JSON 就拒絕 |
| `VECTOR(n)` | n 維向量 | 每個分量是 32 位元浮點數；寫入時檢查維度 |

沒有日期時間型別，也沒有 `NUMERIC`／`DECIMAL`。日期請存成文字（`'2025-07-01'` 這種寫法可以直接比大小）或整數。

寫入時只做不會失真的轉換：整數可以進實數欄位，沒有小數部分的實數可以進整數欄位。其他型別不合就是錯誤，不會悄悄轉換：

```sql error
CREATE TABLE typed (n INTEGER); INSERT INTO typed VALUES ('12')
```

```output
InvalidError: invalid input: sql: typed.n: a TEXT value for a INTEGER column
```

要轉型就明寫：`CAST(x AS 型別)` 或 `x::型別`。

```sql
SELECT CAST('12' AS INTEGER) + 1, 3.9::INTEGER, CAST(42 AS TEXT) || '號', '[1, 2]'::VECTOR(2), typeof(1.0)
```

```output
(13, 3, '42號', [1.0, 2.0], 'real')
```

比較時整數與實數可以互比；文字依位元組比較（分大小寫）；其他型別混著比是錯誤。`NULL` 參與的比較結果是 `NULL`。排序時 `NULL` 最小。

## 資料表

```sql
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    email TEXT UNIQUE,
    age INTEGER,
    score REAL DEFAULT 1.5,
    tags JSON
);
CREATE TABLE memberships (user_id INTEGER, club TEXT, since INTEGER, PRIMARY KEY (user_id, club));
CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY)
```

- 欄位的限制：`PRIMARY KEY`、`NOT NULL`、`UNIQUE`、`DEFAULT 常值`。資料表層級可以寫 `PRIMARY KEY (a, b)` 與 `UNIQUE (a, b)`。
- **自動編號**：單一欄位的 `INTEGER PRIMARY KEY` 沒給值時，自動取「用過的最大值加一」。沒有 `AUTOINCREMENT` 這個關鍵字。
- 沒有主鍵的資料表有一個隱藏的列號，可以用 `rowid` 讀到。
- `VECTOR` 與 `JSON` 欄位不能當主鍵，也不能建索引。
- 不支援外鍵、`CHECK`、`GENERATED`、`COLLATE`。

```sql
ALTER TABLE users ADD COLUMN note TEXT DEFAULT 'n/a';
CREATE INDEX users_age ON users (age);
CREATE UNIQUE INDEX memberships_club ON memberships (club, user_id)
```

- `ALTER TABLE` 只有 `ADD COLUMN`。舊的列讀到的是新欄位的預設值。
- 索引的名稱在整個資料庫裡不能重複。查詢用到 `=`、`IN` 或範圍條件時會自動選用主鍵或索引；`ORDER BY` 的順序和主鍵或索引相同時也會用到（見[排序與索引](#排序與索引)）。
- `DROP TABLE [IF EXISTS] 名稱`、`DROP INDEX [IF EXISTS] 名稱`。刪除資料表會連它的索引與檢索索引一起刪。
- 建表、建索引都是交易的一部分，可以和資料一起回滾。

## 寫入

```sql
INSERT INTO users (name, email, age) VALUES ('amy', 'amy@example.com', 30), ('bob', 'bob@example.com', 25), ('小陳', NULL, 41)
RETURNING id, name
```

```output
(1, 'amy')
(2, 'bob')
(3, '小陳')
```

`INSERT` 的來源可以是 `VALUES`、一個查詢（`INSERT INTO t SELECT ...`）或 `DEFAULT VALUES`。

主鍵或唯一索引衝突時：

```sql
INSERT INTO users (id, name, age) VALUES (1, 'amy', 31)
ON CONFLICT (id) DO UPDATE SET age = excluded.age, note = '已更新'
RETURNING id, name, age, note
```

```output
(1, 'amy', 31, '已更新')
```

| 寫法 | 衝突時 |
|---|---|
| （不寫） | 錯誤 |
| `ON CONFLICT DO NOTHING`、`INSERT OR IGNORE` | 略過這一列 |
| `ON CONFLICT (欄位) DO UPDATE SET ... [WHERE ...]` | 改成更新。`excluded.欄位` 是想寫入的值，`資料表.欄位` 是原本的值；兩邊都有的欄位名稱必須加上前綴 |
| `INSERT OR REPLACE` | 刪掉擋路的列再寫入 |

```sql
UPDATE users SET age = age + 1, note = NULL WHERE name = 'bob' RETURNING id, age;
```

```output
(2, 26)
```

```sql
DELETE FROM users WHERE age > 40 RETURNING name
```

```output
('小陳',)
```

`INSERT`、`UPDATE`、`DELETE` 沒有 `RETURNING` 時回傳一欄 `rows_affected`。

## 查詢

```sql
INSERT INTO users (name, age, score) VALUES ('carol', 35, 4.0), ('dave', 25, 2.5), ('erin', NULL, 3.0);
INSERT INTO memberships VALUES (1, '登山社', 2021), (2, '登山社', 2023), (1, '讀書會', 2022), (4, '讀書會', 2024);

SELECT u.name, m.club
FROM users u JOIN memberships m ON m.user_id = u.id
WHERE m.since >= 2022
ORDER BY u.name, m.club
```

```output
('amy', '讀書會')
('bob', '登山社')
('carol', '讀書會')
```

支援的部分：

- **join**：`JOIN`／`INNER JOIN ... ON`、`LEFT JOIN ... ON`、`CROSS JOIN`、逗號。沒有 `RIGHT`、`FULL`、`NATURAL`，也沒有 `USING`。
- **彙總**：`GROUP BY`（可以寫運算式、選取項目的編號或別名）、`HAVING`。
- **排序與筆數**：`ORDER BY ... [ASC|DESC] [NULLS FIRST|NULLS LAST]`、`LIMIT n`、`OFFSET n`，或標準寫法 `FETCH FIRST n ROWS ONLY`。
- **集合運算**：`UNION [ALL]`、`EXCEPT`、`INTERSECT`。
- **子查詢**：放在 `FROM`（要有別名）、當成一個值、`IN (SELECT ...)`、`EXISTS (SELECT ...)`，都可以引用外層的欄位。
- **`WITH`**：`WITH 名稱 AS (查詢) SELECT ...`；不支援遞迴。
- **`SELECT DISTINCT`**、沒有 `FROM` 的 `SELECT 1 + 2`、單獨的 `VALUES (...), (...)`。

```sql
SELECT age, count(*) AS n, group_concat(name, '、') AS names
FROM users
WHERE age IS NOT NULL
GROUP BY age
HAVING count(*) >= 1
ORDER BY n DESC, age
LIMIT 3
```

```output
(25, 1, 'dave')
(26, 1, 'bob')
(31, 1, 'amy')
```

```sql
WITH climbers AS (SELECT user_id FROM memberships WHERE club = '登山社')
SELECT name FROM users WHERE id IN (SELECT user_id FROM climbers)
UNION
SELECT name FROM users u WHERE NOT EXISTS (SELECT 1 FROM memberships m WHERE m.user_id = u.id)
ORDER BY 1
```

```output
('amy',)
('bob',)
('dave',)
('erin',)
```

`EXPLAIN 查詢` 回傳實際的執行步驟（它會真的執行這個查詢）：

```sql
EXPLAIN SELECT name FROM users WHERE age = 25
```

```output
('users: read by index users_age (1 equal column(s))',)
('result: 1 row(s)',)
```

### 排序與索引

主鍵和索引本身是排好的。`ORDER BY` 要的順序和其中一個相同時，Qsql 直接照那個順序讀，不另外排序；有 `LIMIT` 時讀到夠了就停，不管符合條件的列有多少：

```sql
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
('讀書會', 4)
('讀書會', 1)
('登山社', 2)
('登山社', 1)
```

有 join、`GROUP BY` 或 `DISTINCT` 的查詢沒有這個保證：要固定的順序，請把足以區分每一列的欄位寫進 `ORDER BY`。

## 交易

```sql
BEGIN;
INSERT INTO users (name) VALUES ('暫時的');
ROLLBACK;
SELECT count(*) FROM users WHERE name = '暫時的'
```

```output
(0,)
```

- `BEGIN`、`COMMIT`、`ROLLBACK`。沒有 `SAVEPOINT`。
- 不在交易裡的寫入敘述各自提交。
- 提交要等資料確實寫進磁碟。沒有改動任何資料的提交不必等，也不寫檔案：只有查詢的交易、沒有符合任何列的 `DELETE` 或 `UPDATE`、資料表已經存在的 `CREATE TABLE IF NOT EXISTS`。所以把查詢包在 `BEGIN … COMMIT` 裡不會變慢。
- 交易裡的敘述看得到自己還沒提交的資料（`retrieve()` 例外，它只讀已提交的資料）。
- 交易裡一個敘述失敗，只有那個敘述不算，交易維持開啟。
- 一次只有一個寫入交易。交易屬於開啟它的執行緒；其他執行緒的寫入會等待，查詢則直接讀已提交的資料。見 [Python 介面](python.md)。

## 運算式

優先順序由低到高：

| 運算子 | 說明 |
|---|---|
| `OR` | |
| `AND` | |
| `NOT` | |
| `=` `!=` `<>` `<` `<=` `>` `>=`、`IS [NOT] NULL`、`[NOT] IN (...)`、`[NOT] BETWEEN a AND b`、`[NOT] LIKE`、`[NOT] ILIKE` | `LIKE` 分大小寫，`ILIKE` 不分；`%` 是任意長度，`_` 是一個字。沒有 `ESCAPE` |
| `\|\|` | 接文字；兩邊都要是文字（其他型別用 `concat()` 或先轉型） |
| `+` `-` | |
| `*` `/` `%` | 整數相除得到整數（`7 / 2` 是 3）；除以零是錯誤；整數溢位是錯誤 |
| 負號 | |
| `::型別` | |

另外有 `CASE WHEN 條件 THEN ... [ELSE ...] END`、`CASE x WHEN 值 THEN ... END` 與 `CAST(x AS 型別)`。

```sql
SELECT name,
       CASE WHEN age >= 30 THEN '資深' WHEN age IS NULL THEN '未填' ELSE '新進' END AS level,
       coalesce(email, '（沒有信箱）') AS email
FROM users
WHERE name LIKE '%a%' OR name ILIKE 'ERIN'
ORDER BY name
```

```output
('amy', '資深', 'amy@example.com')
('carol', '資深', '（沒有信箱）')
('dave', '新進', '（沒有信箱）')
('erin', '未填', '（沒有信箱）')
```

## 函式

除了 `coalesce`、`ifnull`、`nullif`、`concat`、`typeof`、`now` 之外，參數有 `NULL` 時結果就是 `NULL`。

| 函式 | 說明 |
|---|---|
| `lower(t)`、`upper(t)` | 大小寫 |
| `length(x)` | 文字的字數、BLOB 的位元組數、向量的維度 |
| `substr(t, 起點[, 長度])` | 位置從 1 算起，以字為單位 |
| `trim(t[, 字元])`、`ltrim`、`rtrim` | 去掉頭尾的空白或指定的字元 |
| `replace(t, 舊, 新)`、`instr(t, 子字串)` | 取代；找位置（找不到是 0） |
| `concat(a, ...)` | 把各種型別接成文字，`NULL` 當成空字串 |
| `coalesce(a, ...)`、`ifnull(a, b)`、`nullif(a, b)` | |
| `abs`、`round(x[, 位數])`、`floor`、`ceil`、`sign` | `round` 一律回傳實數 |
| `least(a, ...)`、`greatest(a, ...)` | 多個參數的 `min`／`max` 也是這個意思 |
| `typeof(x)` | `null`、`boolean`、`integer`、`real`、`text`、`blob`、`vector`、`json` |
| `vector_distance(a, b[, 方式])` | 兩個向量的距離：`'l2'`（預設）、`'l1'`、`'cosine'`（1 減餘弦）、`'dot'`（內積的負值） |
| `vector_dims(v)` | 向量的維度 |
| `json_extract(j, 路徑)` | 路徑用 `$`、`.鍵`、`[n]`，例如 `'$.tags[0]'`；找不到是 `NULL` |
| `now()` | 目前時間的文字，UTC，`YYYY-MM-DD HH:MM:SS` |

彙總函式：`count(*)`、`count(x)`、`count(DISTINCT x)`、`sum`、`avg`、`min`、`max`、`group_concat(x[, 分隔])`（也可以寫 `string_agg`）。沒有視窗函式（`OVER`）。

```sql
UPDATE users SET tags = '{"level": 3, "clubs": ["登山社", "讀書會"]}' WHERE id = 1;
SELECT json_extract(tags, '$.clubs[1]'), json_extract(tags, '$.level') + 1,
       round(vector_distance([1, 0], [0, 1]), 3), vector_distance([1, 0], [0, 1], 'cosine'),
       substr('繁體中文檢索', 3, 2), length('繁體中文')
FROM users WHERE id = 1
```

```output
('讀書會', 4, 1.414, 1.0, '中文', 4)
```

## 檢索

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
EXPLAIN 查詢
```

每一項的意思與範例在[檢索](retrieval.md)與 [embedding 模型](embedding.md)。

## 系統函式

這些只能單獨寫成一個敘述 `SELECT 函式(常值, ...)`，不能放在 `FROM` 裡，也不能用參數：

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
memberships 4 ['user_id', 'club'] ['memberships_club']
typed 0 [] []
users 5 ['id'] ['users_email_key', 'users_age']
```

## 不支援的部分

| 寫法 | 替代做法 |
|---|---|
| `RIGHT JOIN`、`FULL JOIN`、`NATURAL JOIN`、`USING` | 改寫成 `LEFT JOIN` 或 inner join，條件寫在 `ON` |
| 外鍵、`CHECK`、`GENERATED`、`COLLATE`、`AUTOINCREMENT` | 在應用程式裡檢查；`INTEGER PRIMARY KEY` 本來就會自動編號 |
| `ALTER TABLE` 的 `DROP COLUMN`、`RENAME` | 建新表、`INSERT INTO ... SELECT` 搬過去 |
| 日期時間型別與運算 | 存成文字或整數 |
| 視窗函式（`OVER`）、遞迴 `WITH` | |
| `SAVEPOINT` | |
| `UPDATE ... FROM`、`DELETE ... USING` | 用子查詢：`WHERE id IN (SELECT ...)` |
| `LIKE ... ESCAPE`、`GLOB`、正規表示式 | |
| JSON 運算子（`->`、`->>`）、向量運算子（`<->`） | `json_extract()`、`vector_distance()` |
| `EXCEPT ALL`、`INTERSECT ALL` | |
| `CREATE VIEW`、`CREATE TRIGGER`、`TRUNCATE` | `TRUNCATE` 用 `DELETE FROM 表` |
| 系統函式放在 `FROM` 裡 | 用 Python 的 `db.retrieval_indexes()`、`db.status()` 取得後再處理 |

不支援的寫法會得到錯誤訊息，不會被悄悄忽略：

```sql error
SELECT * FROM users u RIGHT JOIN memberships m ON m.user_id = u.id
```

```output
InvalidError: invalid input: sql: RIGHT, FULL and NATURAL joins are not supported; write a LEFT JOIN or an inner join with ON (at byte 22)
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
