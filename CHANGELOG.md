# 版本紀錄

## 0.14.0（還沒有發布）

PyPI 上的版本仍是 0.13.0。下面是這個儲存庫 main 分支相對於 0.13.0 的改變。

### 新功能

- **查詢與運算照 SQLite。** 0.13.0 沒有的寫法大多補上了：檢視、觸發器、外鍵、`CHECK`、產生欄位、`AUTOINCREMENT`、`ALTER TABLE`（改名、加欄位、刪欄位）、暫存資料表、運算式索引與部分索引、`WITH RECURSIVE`、視窗函式、`RIGHT`／`FULL JOIN`、`USING`、`SAVEPOINT`、`UPDATE ... FROM`、`RETURNING`、upsert、日期與時間函式、JSON 函式、`printf`、`sqlite_master` 與常用的 `PRAGMA`。對照測試 2,871 個敘述裡 2,839 個和 SQLite 的答案相同，其餘每一個都有寫明原因。完整的說明在 [SQL 語法參考](docs/sql.md)。
- **好幾個程式可以同時開同一個檔案**，像 SQLite 的 WAL 模式：查詢不等寫入，寫入一次一個；任何一個程式被強制結束，其他程式照常。見[維運](docs/operations.md#檔案)。
- **`qsql.dbapi2`**：和 Python 的 `sqlite3` 模組相同的介面（`from qsql import dbapi2 as sqlite3`），包含 `Row`、`executescript`、`create_function`、`create_aggregate`、`create_collation`、`iterdump`、`backup`。見[從 sqlite3 模組換過來](docs/sqlite3.md)。
- **SQLAlchemy 與 pandas** 可以接在 `qsql.dbapi2` 上（`create_engine("sqlite:///檔名", module=qsql.dbapi2)`），結果和接 `sqlite3` 時相同；`retrieve()` 用 `text()` 送出。見 [SQLAlchemy 與 pandas](docs/sqlalchemy.md)。
- **命令列工具 `qsql`**：互動提示、輸出格式、匯入匯出 CSV、`.dump`。見[命令列工具](docs/cli.md)。
- **`qsql import`**：把現有的 SQLite 檔案整個搬過來（資料表、索引、檢視、資料），逐表核對。見[從 SQLite 搬過來](docs/sqlite.md)。
- **C 介面與 Node.js 套件**（要從原始碼建置，還沒有發行套件）。見 [C 介面](docs/c.md)、[Node.js 介面](docs/node.md)。
- **`VACUUM`**，以及關閉檔案時自動把空出來的空間還給檔案系統。
- **記憶體**：每個資料庫預設有 1 GiB 的記憶體預算（機器記憶體較少時是四分之一）；閒置時自動寫 checkpoint，把載入後暫留在記憶體的資料寫進檔案。
- **檔案變小**：向量與段落文字在檔案裡只存一份，見下面的數字。
- **server**：`PRAGMA` 設定、`changes()` 與 `last_insert_rowid()` 屬於各自的 session；`--memory-budget`。

### 變快、變小

和 SQLite 3.53.1（WAL 模式）比，20 萬筆訂單的關聯式基準（完整的表在[工作清單](ROADMAP.md#階段-11記憶體檔案大小與速度)）：

| 項目 | SQLite | 0.14.0 | 0.13.0 |
|---|---|---|---|
| 大量寫入（有兩個索引） | 每秒 24.6 萬列 | 每秒 24.7 萬列 | 每秒約 9 萬列 |
| 索引範圍加 `ORDER BY` 加 `LIMIT 50` | 每秒 2.9 萬次 | 每秒 2.5 萬次 | 每秒約 700 次 |
| join 加 `GROUP BY` | 79.9 ms | 71.7 ms | 202 ms |
| 檔案大小 | 22.7 MB | 28.2 MB | 61.5 MB |

大量寫入後來又改過（2026-12-25，表上的數字是之前量的）：提交時不再把每一列的索引條目重算一次，照順序來的列直接接在交易的暫存結構後面。同一台機器當天量，一次交易 5,000 列、有兩個索引：每秒 26 到 34 萬列（SQLite 17 到 21 萬列）；一次寫入 10 萬列：沒有索引每秒約 97 萬列（SQLite 約 135 萬列），有兩個索引每秒約 55 萬列（SQLite 約 50 萬列）。

`check()`（`PRAGMA integrity_check`）現在逐列核對資料表的每個索引。

2 萬段文字加 1,024 維向量與檢索索引的檔案：491.5 MB → 約 293 MB。新的資料庫是 64 KiB（0.13.0 是 1,072 KiB）。

### 不相容的地方

- **檔案格式改成 `qsql-e14/1`。** 0.14.0 可以直接開啟 0.6.0 以後寫的檔案；只讀不寫時檔案維持原樣，舊版還能開。一旦用 0.14.0 寫過，0.13.0 就打不開（會得到明確的錯誤訊息，不會讀錯），也沒有降回舊格式的方法。升級前先備份。舊檔案要變小、換成新的排列方式，執行一次 `VACUUM`。
- **原本會報錯的查詢，現在照 SQLite 回答。** 例如 `1/0` 是 `NULL`（原本是錯誤）、拿數字欄位和文字比較只是找不到資料、`CAST('12abc' AS INTEGER)` 是 12、`UPDATE t SET a = 1, a = 2` 取最後一個值。依賴那些錯誤的程式要改。把不合型別的值**存進**欄位仍然是錯誤。
- **SQLite 的版本之間答案不同的地方，照 SQLite 3.55。** 最容易看到的是實數轉成文字：`CAST(0.1 + 0.2 AS TEXT)` 是 `0.30000000000000004`（SQLite 3.49 以前是 `0.3`）。其餘是日期、`printf`、`round` 等的邊角情形，每一版 SQLite 的答案列在[工作清單](ROADMAP.md#和-sqlite-不同的地方)的表裡。手上的 SQLite 比 3.55 舊時，拿它來比對會在那些地方看到不同的答案。
- **第二個程式開同一個檔案不再得到 `BusyError`**，而是一起使用。用 `BusyError` 來確保只有一個程式在跑的做法要改用別的方式。
- **預設有記憶體預算。** 0.13.0 沒有上限；要回到沒有上限，用 `memory_budget="unlimited"`。
- **`retrieve()` 的 `LEFT JOIN` 加上排除空值列的 `WHERE`**（例如 `LEFT JOIN authors a ... WHERE a.country = 'TW'`）現在照 inner join 執行，條件在挑前 k 筆之前套用，回傳的列可能和 0.13.0 不同。見[檢索](docs/retrieval.md)。
- **副本和主要伺服器要用同一個版本。**

### 修正了 0.13.0 的問題

- 主要伺服器停止再啟動之後，只要資料庫寫過超過 1 MiB 的日誌，副本就再也收不到新的提交，也沒有任何訊息。
- 副本自己的埠被佔用時只印一行就繼續執行，沒有人能查詢它。現在會結束並回報。
- 主要伺服器替副本保留的日誌超過 `--log-retain` 之後沒有釋放，檔案一直變大。

### 和 SQLite 仍然不同的地方

完整的清單在 [SQL 語法參考](docs/sql.md#和-sqlite-不同的地方)。最容易遇到的：

- 把不是數字的文字存進整數欄位是錯誤（和 SQLite 的 `STRICT` 資料表相同）。
- 沒有 `ATTACH`、虛擬資料表與擴充模組（FTS5、sqlite-vec 等）；全文與向量檢索用檢索索引。
- 欄位或索引不能宣告成 `COLLATE RTRIM` 或程式自訂的排序規則（查詢裡可以用）。
- 暫存資料表由同一個行程的連線共用，名稱不能和檔案裡的資料表相同。
- 外鍵的檢查在 `qsql.connect`、Node.js、C 與 server 預設開啟（`qsql.dbapi2` 照 SQLite 預設關閉）。
- `REAL` 欄位裡的 `-0.0` 存成 `0.0`（SQLite 3.55 保留負號）；JSON 只接受標準寫法，不接受 JSON5，也沒有 `jsonb` 系列的函式。

### 還沒有做到的

- 多個程式同時開檔在 Windows 與 macOS（Apple 晶片）上實機測過；Linux 與 macOS Intel 的引擎測試、以及 macOS Intel 的 wheel 與 Python 測試由 CI 通過。程式 `fork` 之後，子行程要自己重新開檔。
- 沒有索引的資料表大量寫入比 SQLite 慢約 1.4 倍（每秒約 97 萬列對 135 萬列）；有索引時比 SQLite 快。
- 載入時用的記憶體比 SQLite 多（8,000 段文字加向量：約 210 MiB 對 26 MiB）。
- C 介面與 Node.js 套件還沒有發行到套件庫。
- 還沒有經過長時間的實際使用。
