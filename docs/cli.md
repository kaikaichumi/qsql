# 命令列工具 `qsql`

安裝 `qsql-db` 之後就有 `qsql` 這個指令（和 `python -m qsql` 一樣）。用法和 SQLite 的 `sqlite3` 相同：開一個資料庫檔案，在提示字元下打 SQL，或把 SQL 放在引數、從標準輸入交給它。點開頭的指令（`.tables`、`.mode csv`……）也和 `sqlite3` 一樣。

下面的範例都用這個資料庫：

```python
import qsql

with qsql.connect("shop.qsql") as db:
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL, note TEXT)")
    db.execute("CREATE INDEX items_price ON items (price)")
    db.execute(
        "INSERT INTO items VALUES (1, '筆記本', 45.0, 'A5 方格'), (2, '鉛筆', 15.0, NULL), (3, '鋼筆', 1280.0, '附墨水管'), (4, '橡皮擦', 12.0, '不留痕跡')"
    )
```

## 執行 SQL

檔名後面的引數是要執行的 SQL，一個接一個執行，印出結果後結束：

```console
$ qsql shop.qsql "SELECT id, name, price FROM items WHERE price < 50 ORDER BY id"
1|筆記本|45.0
2|鉛筆|15.0
4|橡皮擦|12.0
```

輸出接到另一個程式或檔案時，每一列印成一行、欄位用 `|` 分開（和 `sqlite3` 一樣）；在終端機裡則印成表格。要哪一種可以直接指定：

```console
$ qsql -table shop.qsql "SELECT id, name, price FROM items WHERE price < 50 ORDER BY id"
+----+--------+-------+
| id | name   | price |
+----+--------+-------+
|  1 | 筆記本 |  45.0 |
|  2 | 鉛筆   |  15.0 |
|  4 | 橡皮擦 |  12.0 |
+----+--------+-------+
```

中文字在終端機裡佔兩格，表格依此對齊。沒有引數時從標準輸入讀，一個敘述可以分成好幾行，以 `;` 結束：

```console
$ qsql shop.qsql <<'EOF'
UPDATE items SET price = price * 0.9
WHERE name = '鉛筆';
SELECT name, price FROM items WHERE id = 2;
EOF
鉛筆|13.5
```

`INSERT`、`UPDATE`、`DELETE` 和建表這類敘述不印東西（加上 `RETURNING` 或 `.changes on` 就會印）。標準輸入與檔案都當成 UTF-8 讀（開頭有 BOM 也可以）。

在 Windows 的 PowerShell 裡，把檔案用管線送給程式時中文會在半路變成問號（這是 PowerShell 轉碼造成的）。請改用 `.read`，或 `cmd` 的 `<`：

```powershell
qsql shop.qsql ".read script.sql"
cmd /c "qsql shop.qsql < script.sql"
```

## 提示字元

只給檔名、而且是在終端機裡執行時，會出現提示字元。敘述還沒以 `;` 結束時，下一行的提示字元是 `...>`：

```console
$ qsql shop.qsql
Qsql 0.14.0
Enter ".help" for usage hints.
qsql> .mode table
qsql> SELECT name, price
   ...> FROM items
   ...> WHERE price > 40;
+--------+--------+
| name   | price  |
+--------+--------+
| 筆記本 |   45.0 |
| 鋼筆   | 1280.0 |
+--------+--------+
qsql> .quit
```

- 按 Ctrl-C 取消正在打的敘述（或正在執行的查詢）；`.quit`、`.exit` 或 Ctrl-D（Windows 是 Ctrl-Z 再按 Enter）離開。
- 只執行 `qsql`、不給檔名時，用一個暫時的資料庫，離開時刪除。`.open 檔名` 改開一個檔案。
- 標準輸入不是終端機時沒有提示字元；`-interactive` 可以強制顯示，讀進來的每一行會印在提示字元後面，看起來就像在終端機裡打的一樣。

## 輸出格式

`.mode 格式` 或命令列的 `-格式` 選擇怎麼印：

| 格式 | 樣子 |
|---|---|
| `list` | 一列一行，欄位用 `|` 分開（`.separator` 可改）。輸出不是終端機時的預設 |
| `table` | 用 `+-|` 畫的表格。終端機裡的預設 |
| `box` | 用框線字元畫的表格 |
| `csv` | 逗號分隔，需要時加引號，行尾是 `\r\n` |
| `tabs` | 用 tab 分開 |
| `json` | 一個 JSON 陣列，每列一個物件 |
| `line` | 每個值一行：`欄位 = 值`，列與列之間空一行 |
| `markdown` | Markdown 表格 |

```console
$ qsql -json shop.qsql "SELECT id, name, note FROM items WHERE id <= 2"
[{"id":1,"name":"筆記本","note":"A5 方格"},
{"id":2,"name":"鉛筆","note":null}]
$ qsql -csv -header shop.qsql "SELECT name, price FROM items WHERE id IN (1, 3)"
name,price
筆記本,45.0
鋼筆,1280.0
$ qsql -line shop.qsql "SELECT id, name FROM items WHERE id = 3"
  id = 3
name = 鋼筆
```

- `.headers on` 在 `list`、`csv`、`tabs` 印出欄位名稱（`table`、`box`、`markdown` 一定會印）。`.nullvalue 文字` 設定 `NULL` 印成什麼（預設什麼都不印）。
- BLOB 印成 `x'00ff'`，布林是 `true`／`false`，JSON 是緊湊的 JSON 文字，向量是 `[0.1, 0.2]`（每個數字用能還原同一個 32 位元浮點數的最短寫法）。
- 只有 `table` 與 `box` 會縮短：寬過 60 格的值截斷並加上 `...`，向量只顯示前三個數字和維度，換行顯示成 `\n`。`.shorten 寬度` 調整，`.shorten off` 不縮短。其他格式一律輸出完整的值。

```python
with qsql.connect("shop.qsql") as db:
    db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT, emb VECTOR(384))")
    db.execute("INSERT INTO docs VALUES (1, ?, ?)", ["颱風來襲時，各縣市政府依照風雨情況宣布是否停止上班上課。" * 3, [0.125] * 384])
```

```console
$ qsql -table shop.qsql "SELECT id, body, emb FROM docs"
+----+-------------------------------------------------------------+----------------------------------+
| id | body                                                        | emb                              |
+----+-------------------------------------------------------------+----------------------------------+
|  1 | 颱風來襲時，各縣市政府依照風雨情況宣布是否停止上班上課。... | [0.125, 0.125, 0.125, ... (384)] |
+----+-------------------------------------------------------------+----------------------------------+
```

## 點指令

一行以 `.` 開頭（而且前面沒有還沒結束的敘述）就是點指令。`.help` 列出全部：

| 指令 | 作用 |
|---|---|
| `.tables [模式]`、`.indexes [資料表]` | 列出資料表與檢視、索引（模式用 SQL 的 `LIKE` 寫法：`%`、`_`） |
| `.schema [模式]` | 資料表、索引、檢視與觸發程序的 `CREATE` 敘述 |
| `.mode 格式`、`.headers on|off`、`.nullvalue 文字`、`.separator 分隔`、`.shorten 寬度|off` | 輸出格式，見上一節 |
| `.output [檔案]`、`.once 檔案` | 結果寫到檔案（UTF-8）；`.output` 不加檔名回到螢幕，`.once` 只寫下一個結果 |
| `.import [--skip N] 檔案 資料表` | 匯入 CSV，見下一節 |
| `.dump [資料表 ...]`、`.read 檔案` | 匯出成 SQL、執行一個檔案裡的敘述與點指令 |
| `.backup 檔案` | 把資料庫複製到另一個檔案 |
| `.open 檔案` | 關閉目前的資料庫，改開另一個 |
| `.timer on|off`、`.changes on|off`、`.echo on|off` | 印出每個敘述花的時間（印在標準錯誤）、改了幾列、執行前先印出敘述 |
| `.bail on|off` | 遇到第一個錯誤就停 |
| `.print 文字`、`.show`、`.help` | 印一段文字、目前的設定、說明 |
| `.quit`、`.exit [結束碼]` | 離開 |

```console
$ qsql shop.qsql .tables ".schema items" .indexes
docs   items
CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL, note TEXT);
CREATE INDEX items_price ON items (price);
items_price
```

`.schema` 印出建立時寫的敘述（引擎把它們記在 `sqlite_master` 裡），`DEFAULT`、`CHECK`、外鍵都在。檢索索引的建立敘述沒有記下來，只列出名稱。

## 匯入 CSV

`.import 檔案 資料表` 把 CSV 檔的每一列寫進資料表，全部在同一筆交易裡：任何一列有問題，整個檔案都不寫入，錯誤訊息指出是第幾行。

- 資料表不存在時，第一列是欄位名稱，每一欄依它的值決定型別：全是整數就是 `INTEGER`，全是數字就是 `REAL`，其他是 `TEXT`。開頭是 0 的數字（郵遞區號、編號 `007`）算文字，不會變成 7。數字欄位裡的空格是 `NULL`，文字欄位裡的空格是空字串。
- 資料表已經存在時，每一列都是資料（有標題列就加 `--skip 1`），值依欄位的型別轉換：`INTEGER`、`REAL` 要是數字，`BOOLEAN` 可以是 `true`／`false`／`1`／`0`，`VECTOR` 寫成 `[0.1, 0.2]`。

```python
with open("people.csv", "w", encoding="utf-8", newline="") as f:
    f.write("name,age,zip\n小陳,41,007\n\"Amy, Jr.\",,10001\n")
```

```console
$ qsql shop.qsql ".import people.csv people" ".schema people" "SELECT * FROM people"
CREATE TABLE "people" ("name" TEXT, "age" INTEGER, "zip" TEXT);
小陳|41|007
Amy, Jr.||10001
```

## 匯出、還原與備份

`.dump` 把資料表、資料、索引、檢視與觸發程序寫成 SQL，`.read` 執行它，兩者合起來可以搬到另一個檔案：

```console
$ qsql shop.qsql ".output dump.sql" ".dump items"
$ qsql copy.qsql ".read dump.sql" "SELECT count(*), sum(price) FROM items"
4|1350.5
```

- 值都寫成能原樣讀回的常值：BLOB 是 `x'...'`，JSON 是它的文字，向量是 `[...]`，最小的整數也寫得出來。
- 沒有主鍵的資料表保留每一列的 rowid；`AUTOINCREMENT` 的計數器也在裡面。
- 觸發程序寫在資料後面，讀回資料時不會觸發；外鍵檢查在讀回期間先關掉（`PRAGMA foreign_keys = OFF`），所以資料表的順序不要緊；產生的欄位不寫值，讀回時重新計算。
- 檢索索引不在裡面：`.dump` 在標準錯誤提醒，讀回之後用 `CREATE RETRIEVAL INDEX` 重建。

`.backup 檔案` 把整個資料庫檔案複製一份，檢索索引與向量都在裡面。複製期間其他寫入會等待；複製完會打開副本確認它可以用。

```console
$ qsql shop.qsql ".backup shop-backup.qsql"
$ qsql shop-backup.qsql "SELECT count(*) FROM items"
4
```

## 錯誤與結束碼

錯誤印在標準錯誤，從檔案或標準輸入讀進來的敘述會註明是第幾行；之後的敘述照常執行（`-bail` 或 `.bail on` 讓它在第一個錯誤就停）：

```console
$ qsql shop.qsql <<'EOF'
SELECT count(*) FROM items;
SELECT nope FROM items;
SELECT 'still here';
EOF
4
Error: standard input:2: no such column: nope
still here
```

| 結束碼 | 意思 |
|---|---|
| 0 | 全部執行成功 |
| 1 | 有敘述或點指令失敗（或檔案打不開） |
| 2 | 命令列寫錯了（不認得的選項） |
| 3 | `qsql import --strict`：有東西沒有原樣搬過來（見[從 SQLite 搬過來](sqlite.md)） |
| 130 | 被 Ctrl-C 中斷 |

`.exit 結束碼` 用指定的結束碼離開。

## 命令列選項

```text
qsql [選項] [檔案] [SQL ...]
qsql import [選項] OLD.sqlite NEW.qsql
```

| 選項 | 作用 |
|---|---|
| `-table`、`-box`、`-list`、`-csv`、`-tabs`、`-json`、`-line`、`-markdown` | 輸出格式 |
| `-header`、`-noheader` | 印不印欄位名稱 |
| `-separator 分隔`、`-nullvalue 文字` | 同 `.separator`、`.nullvalue` |
| `-cmd 指令` | 先執行這個指令（SQL 或點指令），可以寫好幾次 |
| `-bail`、`-echo` | 同 `.bail on`、`.echo on` |
| `-interactive`、`-batch` | 一定有提示字元、一定沒有 |
| `-memory-budget 大小` | 資料庫的記憶體預算（見 [Python 介面](python.md)） |
| `-version`、`-help` | 版本、說明 |

選項寫一個或兩個 `-` 都可以。`qsql import` 見[從 SQLite 搬過來](sqlite.md)。

## 中文與 Windows

- 輸出一律是 UTF-8，不管終端機的字碼頁是什麼；輸出接到檔案或其他程式時也是。讀進來的檔案與標準輸入也當成 UTF-8。
- 欄寬依終端機的格數計算：中文、全形字佔兩格，組合用的符號不佔格。
- 檔名、SQL 引數裡的中文照常使用。

## 和 sqlite3 不同的地方

- 不給檔名時用暫時的資料庫檔案，而不是記憶體裡的資料庫。
- 輸出在終端機裡預設是表格，不在終端機時是 `list`（`sqlite3` 一律是 `list`）。
- `.import` 建新表時依資料決定型別（`sqlite3` 一律是 `TEXT`），寫進既有的資料表時依欄位型別轉換；有一列不合就整個檔案都不寫入。
- `.timer` 的時間印在標準錯誤，讓標準輸出只有資料。
- `.dump` 不含檢索索引。
- 打開 SQLite 的檔案會被拒絕，並提示用 `qsql import` 轉換。
- 沒有的點指令：`.restore`、`.clone`、`.eqp`、`.expert`、`.load`、`.shell` 等。
