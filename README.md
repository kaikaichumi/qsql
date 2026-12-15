# Qsql

Qsql 是給 AI／RAG 應用用的嵌入式資料庫。它像 SQLite 一樣是一個檔案，不必另外架設服務；資料表、全文檢索（BM25，預設繁體中文斷詞）與向量檢索放在同一個檔案，在同一筆交易裡一起生效。

- **一個檔案、一筆交易**：寫入一列，它的全文索引、過濾欄位與向量在同一筆提交裡生效。查得到列，就查得到它的索引；列刪了，索引裡也沒有。
- **`retrieve()`**：在 SQL 裡用文字、向量或兩者混合檢索。對資料表欄位下的條件、權限與 join，都在挑出前 k 筆**之前**套用，不會「篩完只剩兩筆」。
- **預設精確**：沒有要求近似的查詢一律回傳精確答案；要近似必須明寫，結果會附上預估召回。
- **embedding 模型自己選**：一個 Python 函式，或一個 HTTP 端點（本機的 Ollama、雲端的服務都可以）。可以在提交時同步計算，也可以背景補算。換模型或換切塊方式不必停機。
- **嵌入式之外也有 server 模式**：同一個引擎、同一種檔案，多個程式經 HTTP 共用。

PyPI 上的版本是 0.13.0。這個儲存庫的 main 分支是還沒有發行的 0.14.0：檔案小很多、有 `VACUUM`、`ORDER BY ... LIMIT` 快很多；它寫過的檔案 0.13.0 打不開（見[版本與相容性](docs/operations.md#版本與相容性)）。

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
| [SQL 語法參考](docs/sql.md) | 型別、敘述、運算式、函式，以及不支援的部分 |
| [Python 介面](docs/python.md) | `connect`、`Connection`、`Result`、交易與執行緒、例外 |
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
  - 檔案是 SQLite 或 LanceDB 的 3.5 倍左右。（這是 0.13.0 的數字。0.14.0 用這份資料重跑是 5.7 GB，比 0.13.0 的 6.6 GB 小 14%，仍是 SQLite 的 3 倍；小的資料庫差得多：2 萬段帶向量與檢索索引 491.5 → 293.9 MB，純關聯式的資料 61.5 → 29.2 MB，是 SQLite 的 1.3 倍。見[檔案大小](docs/operations.md#檔案大小)。）
  - 查詢期間記憶體用量大：這份資料是 8.6 GB。（這是 0.13.0 的數字，當時預設不設上限，而且量法把測試程式自己映射的向量檔也算了進去。0.14.0 起每個資料庫預設有 1 GiB 的記憶體預算，見[記憶體預算](docs/operations.md#記憶體預算)；改正量法後用 0.14.0 重跑，查詢期間行程多用 1.08 GB，就是預算本身，不設上限則是 7.7 GB。其他系統還沒有用新的量法重跑，數字在報告第 6 節的更正。）
  - 寫入比 DuckDB、LanceDB 慢。
  - join 加分組比 SQLite 慢約 2.5 倍。（報告裡「索引範圍加排序加 `LIMIT`」慢 29 倍是 0.13.0 的數字；之後的版本照索引的順序讀、讀夠就停，見[排序與索引](docs/sql.md#排序與索引)。）

## 授權

Apache License 2.0，見 [LICENSE](LICENSE) 與 [NOTICE](NOTICE)。發佈的 wheel 與執行檔用到的第三方套件及其授權全文在 [engine/THIRD-PARTY.md](engine/THIRD-PARTY.md)。

## 驗證文件裡的範例

文件裡每個標成 `python` 或 `sql` 的範例都會被實際執行，`output` 區塊會和實際輸出逐行比對：

```powershell
python docs\check_examples.py
```
