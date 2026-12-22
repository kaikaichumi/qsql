# Qsql

Qsql 是給 AI／RAG 應用用的嵌入式資料庫。它像 SQLite 一樣是一個檔案，不必另外架設服務；資料表、全文檢索（BM25，預設繁體中文斷詞）與向量檢索放在同一個檔案，在同一筆交易裡一起生效。

- **一個檔案、一筆交易**：寫入一列，它的全文索引、過濾欄位與向量在同一筆提交裡生效。查得到列，就查得到它的索引；列刪了，索引裡也沒有。
- **`retrieve()`**：在 SQL 裡用文字、向量或兩者混合檢索。對資料表欄位下的條件、權限與 join，都在挑出前 k 筆**之前**套用，不會「篩完只剩兩筆」。
- **預設精確**：沒有要求近似的查詢一律回傳精確答案；要近似必須明寫，結果會附上預估召回。
- **embedding 模型自己選**：一個 Python 函式，或一個 HTTP 端點（本機的 Ollama、雲端的服務都可以）。可以在提交時同步計算，也可以背景補算。換模型或換切塊方式不必停機。
- **嵌入式之外也有 server 模式**：同一個引擎、同一種檔案，多個程式經 HTTP 共用。

## 現在適合做什麼

**Qsql 還在早期（Beta），還不能完全取代 SQLite。** 先看看您的用途在哪一邊：

| 適合 | 還不適合 |
|---|---|
| 一個或多個程式（同一台機器上）使用一個檔案，像 SQLite 的 WAL 模式 | 多台機器透過網路磁碟共用一個檔案（要改用 [server 模式](docs/server.md)） |
| 資料表、全文檢索與向量檢索要放在一起，而且寫入後立刻查得到 | 依賴 SQLite 本身的程式：沒有 `ATTACH`、虛擬資料表與擴充模組（FTS5、sqlite-vec 等），檔案格式也不同（用 [`qsql import`](docs/sqlite.md) 轉換）。其他的 SQL 照 SQLite 計算，差異見[和 SQLite 不同的地方](docs/sql.md#和-sqlite-不同的地方) |
| 繁體中文的全文檢索；現有的 SQLite 程式改一行匯入就能用（[`qsql.dbapi2`](docs/sqlite3.md)，[SQLAlchemy 與 pandas](docs/sqlalchemy.md) 也可以接上），現有的 SQLite 檔案可以[整個匯入](docs/sqlite.md) | Python 以外的語言想直接安裝套件：[C 介面](docs/c.md)與 [Node.js 套件](docs/node.md)要從原始碼建置，還沒有發行；其他語言透過 C 介面或 HTTP |
| 試做 RAG、個人或內部工具，而且資料另有備份 | 資料不能遺失、又沒有備份的正式系統：它還沒有經過長時間的實際使用 |
| 幾十萬段以內的文字與向量 | 記憶體很少的機器：載入 8,000 段文字與向量約需要 210 MiB，SQLite 約 26 MiB |

還差什麼、依什麼順序補，寫在[工作清單](ROADMAP.md)。不支援的 SQL 會得到錯誤訊息；支援的部分見 [SQL 語法參考](docs/sql.md)。

PyPI 上的版本是 0.13.0，上表說的是這個儲存庫的 main 分支，也就是還沒有發行的 0.14.0：查詢與運算的結果照 SQLite、多個程式可以同時開一個檔案、有 `sqlite3` 相容的介面與命令列工具、檔案小很多、有 `VACUUM`、join 與 `ORDER BY ... LIMIT` 快很多。0.13.0 沒有這些（它的 SQL 少了檢視、觸發器、外鍵、視窗函式與日期函式，一個檔案只能一個程式開）；0.14.0 寫過的檔案 0.13.0 打不開（見[版本與相容性](docs/operations.md#版本與相容性)）。

## 安裝

需要 Python 3.9 以上：

```powershell
pip install qsql-db
```

- PyPI 上的名稱是 `qsql-db`（`qsql` 已經是別的專案），程式裡匯入的仍然是 `qsql`。
- 一個 wheel 適用所有 Python 版本。有 wheel 的平台：Windows x64、Linux x64 與 arm64（glibc 2.17 以上）、macOS（Apple 晶片與 Intel）。
- 其他平台，或想用還沒發佈的版本，從原始碼安裝（需要 Rust 工具鏈）：`pip install "git+https://github.com/kaikaichumi/qsql#subdirectory=engine/crates/qsql-py"`。
- [server 模式](docs/server.md)的執行檔附在 GitHub 的 [Releases](https://github.com/kaikaichumi/qsql/releases) 頁面。

## 五分鐘上手

### 1. 建表、建檢索索引、寫入、查詢

檢索索引建在資料表上：指定哪些文字欄位要能被搜尋，哪些欄位常用來過濾。

```python
import qsql

db = qsql.connect("notes.qsql")          # 檔案不存在就建立
db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, year INTEGER NOT NULL, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept, year)")

db.executemany("INSERT INTO notes VALUES (?, ?, ?, ?)", [
    (1, "人事", 2025, "颱風來襲時，各機關停班停課的標準與通報流程"),
    (2, "財務", 2025, "營業稅申報期限，以及申請延期的條件"),
    (3, "人事", 2024, "請假規則：事假、病假與颱風假的差別"),
    (4, "資訊", 2025, "遠距辦公的資安規範與 VPN 使用方式"),
    (5, "人事", 2025, "颱風過後的補班補課安排"),
])

for id, body, score in db.execute("SELECT id, body, round(score, 2) FROM retrieve(notes_ri, text => ?) LIMIT 3", ("颱風 停班",)):
    print(id, body, score)
```

```output
1 颱風來襲時，各機關停班停課的標準與通報流程 5.16
5 颱風過後的補班補課安排 2.8
3 請假規則：事假、病假與颱風假的差別 1.65
```

寫入的那筆交易一提交，資料就查得到，不需要另外「重建索引」。

### 2. 條件在挑前 k 筆之前套用

`WHERE` 寫在同一個查詢裡就好。Qsql 先找出符合條件的列，再從裡面挑分數最高的 k 筆：

```sql
SELECT id, body FROM retrieve(notes_ri, text => '颱風') WHERE dept = '人事' AND year = 2025 LIMIT 2
```

```output
(5, '颱風過後的補班補課安排')
(1, '颱風來襲時，各機關停班停課的標準與通報流程')
```

符合條件的列有幾筆，結果的 `eligible` 會告訴您：

```python
found = db.execute("SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE dept = '人事' AND year = 2025 LIMIT 2")
print(found.eligible, "列符合條件；回傳", len(found), "列")
```

```output
2 列符合條件；回傳 2 列
```

### 3. 加上向量，做混合檢索

向量由 embedding 模型產生。下面用本機的 Ollama（`bge-m3`，1024 維）；任何提供 OpenAI 相容 embeddings 介面的端點都可以，也可以註冊一個 Python 函式（見 [embedding 模型](docs/embedding.md)）。

```python
db.register_http_embedder("bge-m3", 1024, "http://127.0.0.1:11434/v1/embeddings")

# 用新的設定替這個索引建一個新世代；建置期間查詢照舊
db.execute("ALTER RETRIEVAL INDEX notes_ri REBUILD EMBED WITH 'bge-m3'")
db.embed_pending()                                        # 等背景建完（平常不必呼叫，背景會自己做）
db.execute("ALTER RETRIEVAL INDEX notes_ri SWITCH")       # 一筆提交，從這裡起由新世代回答

# 只給文字：模型把問句轉成向量，全文與向量兩邊的結果融合成一個排序
for id, body in db.execute("SELECT id, body FROM retrieve(notes_ri, text => ?) LIMIT 3", ("放颱風假的規定",)):
    print(id, body)
```

之後寫入的列，會在提交時由模型算好向量，和列一起生效。

### 4. 交易

沒有開交易時，每個敘述各自提交。要讓幾個敘述一起成功或一起取消：

```python
with db.transaction():
    db.execute("INSERT INTO notes VALUES (?, ?, ?, ?)", (6, "財務", 2025, "差旅費報支要點"))
    db.execute("UPDATE notes SET year = 2026 WHERE id = 2")

print(db.execute("SELECT count(*) FROM notes").scalar())
db.close()
```

```output
6
```

## 文件

| 文件 | 內容 |
|---|---|
| [檢索](docs/retrieval.md) | 檢索索引、`retrieve()` 的參數與結果、過濾與 join、權限、混合檢索、近似、為什麼查不到 |
| [embedding 模型](docs/embedding.md) | Python 函式與 HTTP 端點（https、代理、自訂憑證）、同步與背景、換模型不停機 |
| [SQL 語法參考](docs/sql.md) | 型別、敘述、運算式、函式、PRAGMA，以及和 SQLite 不同的地方 |
| [Python 介面](docs/python.md) | `connect`、`Connection`、`Result`、交易與執行緒、例外 |
| [從 sqlite3 模組換過來](docs/sqlite3.md) | `from qsql import dbapi2 as sqlite3`：一樣的地方、不一樣的地方 |
| [SQLAlchemy 與 pandas](docs/sqlalchemy.md) | 把 `qsql.dbapi2` 交給 SQLAlchemy 的 SQLite 方言；ORM、`retrieve()`、`to_sql` 與 `read_sql` |
| [Node.js 介面](docs/node.md) | 從原始碼建置、`Database`、`prepare` 與 `run`／`get`／`all`、交易、非同步、worker thread（還沒有發行到 npm） |
| [C 介面](docs/c.md) | 給 C 與其他語言的綁定：建置與連結、回傳碼、記憶體歸誰、執行緒與交易 |
| [命令列工具](docs/cli.md) | `qsql` 指令：提示字元、輸出格式、點指令、匯入 CSV、`.dump` 與備份 |
| [從 SQLite 搬過來](docs/sqlite.md) | `qsql import`：型別怎麼決定、搬不過來的東西、驗證、建議的型別 |
| [server 模式](docs/server.md) | `qsql-server`、HTTP 介面、session 與交易、副本 |
| [維運](docs/operations.md) | 檔案與鎖定、記憶體預算、checkpoint、備份、版本相容、檢查 |

工程紀錄（各里程碑做了什麼、量測數字、已知限制）在 `engine/README.md` 與 `reports/`。

## 和常見方案比較

同一份繁中語料（36.7 萬段、1024 維向量、2,000 題），和 SQLite（FTS5 + sqlite-vec）、DuckDB、LanceDB、Chroma 比較，完整數字與量法見[比較報告](reports/Qsql%200.13.0%20和常見方案的比較.md)：

- **繁中全文檢索**：Qsql 預設設定的 Hit@5 是 0.772。其他系統用預設設定幾乎查不到中文（0.10 以下）；改用 jieba、trigram 或 ICU 斷詞後是 0.68 到 0.76。
- **帶過濾條件的向量檢索**：Qsql 一律回傳精確答案，0.5 到 10 ms。其他系統要精確就得逐筆掃描（一題 0.1 到 1 秒）；用近似索引的不保證精確。
- **寫入後立即查詢**：新增、修改、刪除、回滾之後，全文與向量都立刻反映。DuckDB 的全文索引不會更新，LanceDB 與 Chroma 沒有交易。
- **混合檢索**：品質和調校過的 LanceDB 相當，其他系統較低。
- **Qsql 目前的弱點**：
  - 檔案是 SQLite 或 LanceDB 的 3.5 倍左右。（這是 0.13.0 的數字。0.14.0 用這份資料重跑是 5.7 GB，比 0.13.0 的 6.6 GB 小 14%，仍是 SQLite 的 3 倍；小的資料庫差得多：2 萬段帶向量與檢索索引 491.5 → 293.9 MB，純關聯式的資料 61.5 → 28.2 MB，是 SQLite 的 1.2 倍。見[檔案大小](docs/operations.md#檔案大小)。）
  - 查詢期間記憶體用量大：這份資料是 8.6 GB。（這是 0.13.0 的數字，當時預設不設上限，而且量法把測試程式自己映射的向量檔也算了進去。0.14.0 起每個資料庫預設有 1 GiB 的記憶體預算，見[記憶體預算](docs/operations.md#記憶體預算)；改正量法後用 0.14.0 重跑，查詢期間行程多用 1.08 GB，就是預算本身，不設上限則是 7.7 GB。其他系統還沒有用新的量法重跑，數字在報告第 6 節的更正。）
  - 寫入比 DuckDB、LanceDB 慢。
  - join 加分組比 SQLite 慢約 2.5 倍，「索引範圍加排序加 `LIMIT`」慢 29 倍。（這兩個是 0.13.0 的數字。0.14.0 的 join 改成一列一列流過、由引擎決定 join 的順序，join 加分組是 72 ms，SQLite 是 80 ms；排序照索引的順序讀、讀夠就停，和 SQLite 相近。還明顯比 SQLite 慢的是沒有索引的資料表大量寫入（約 2.4 倍；有索引時看資料，從快一些到慢約 1.6 倍），各項數字在[工作清單](ROADMAP.md#階段-11記憶體檔案大小與速度)。）

## 授權

Apache License 2.0，見 [LICENSE](LICENSE) 與 [NOTICE](NOTICE)。發佈的 wheel 與執行檔用到的第三方套件及其授權全文在 [engine/THIRD-PARTY.md](engine/THIRD-PARTY.md)。

## 驗證文件裡的範例

文件裡每個標成 `python` 或 `sql` 的範例都會被實際執行，`output` 區塊會和實際輸出逐行比對：

```powershell
python docs\check_examples.py
```
