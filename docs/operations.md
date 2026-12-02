# 維運

## 檔案

一個資料庫就是一個檔案。資料表、索引、向量與日誌都在裡面，沒有旁邊的附屬檔案。

```python
import os
import qsql

db = qsql.connect("ops.qsql")
db.execute("CREATE TABLE logs (id INTEGER PRIMARY KEY, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX logs_ri ON logs (body)")
db.executemany("INSERT INTO logs (body) VALUES (?)", [(f"第 {i} 筆紀錄：颱風警報解除",) for i in range(2000)])
print(sorted(f for f in os.listdir(".") if f.startswith("ops")))
```

```output
['ops.qsql']
```

- **一個檔案同時只能被一個行程開啟。** 第二個開啟者會得到 `BusyError`，不會有兩個行程互相覆寫。行程結束（包含當掉）時鎖定自動解除，不會留下要手動清的鎖定檔。
- 多個程式要共用，用 [server 模式](server.md)。同一個行程裡的多個執行緒可以共用同一個連線，見 [Python 介面](python.md)。
- 檔案不會自己縮小：刪除資料釋出的空間留在檔案裡，給之後的寫入重用。

## 提交與當機

- 提交返回時，資料已經寫進檔案並同步到磁碟。之後當機或斷電，重新開啟時這筆提交還在。
- 還沒提交的交易，當機後完全不存在；不會有「寫了一半」的列或索引。
- 重新開啟時會重播上一次 checkpoint 之後的日誌，不需要任何修復步驟。

## checkpoint

提交先寫進日誌。checkpoint 把日誌裡的變動整理進資料頁，之後開檔就不必重播那一段。

checkpoint 會自動發生：日誌累積 64 MiB 時、設了記憶體預算而未整理的變動超過預算的四分之一時，以及最後一個連線關閉時。通常不需要自己呼叫；要立刻做一次：

```python
db.checkpoint()          # SQL 的寫法是 CHECKPOINT
```

## 備份

最單純的做法是關閉資料庫之後複製檔案。

不能關閉時：先讓寫入停下來，做一次 checkpoint，再複製。複製期間不能有寫入，包含背景補算向量的寫入。

```python
import shutil

db.checkpoint()
shutil.copyfile("ops.qsql", "backup.qsql")

backup = qsql.connect("backup.qsql")
print(backup.execute("SELECT count(*) FROM logs").scalar())
backup.check()
backup.close()
```

```output
2000
```

複製的同時還有寫入在進行的話，複本可能混到不同時間點的內容，不能當成備份。

## 記憶體預算

預設（不設預算）時，讀過的資料都留在記憶體，查詢最快，記憶體用量會隨資料量成長。

設了預算之後，引擎把自己的記憶體用量控制在這個數字以內，其餘的資料需要時再從檔案讀：

```python no-run
db = qsql.connect("big.qsql", memory_budget=256 * 1024 * 1024)      # 256 MB
```

- 開檔很快，不會先把檔案讀進來。
- 預算小於資料的常用部分時，查詢與寫入都會變慢，因為要從檔案讀頁。特別是邊寫邊查的時候：寫入會把查詢要用的頁擠出去。
- 預算只計算引擎自己的記憶體，不包含您的 Python 程式。

目前的用量：

```python
storage = db.status()["storage"]
print(sorted(k for k in storage if "bytes" in k or "budget" in k))
```

```output
['dirty_bytes', 'estimated_resident_bytes', 'memory_budget', 'pool_budget_pages', 'resident_bytes', 'wal_bytes_since_checkpoint']
```

`resident_bytes` 是引擎目前佔用的記憶體（不含頁面快取），`dirty_bytes` 是其中要等下一次 checkpoint 才能釋放的部分。

## 檢查

```python
db.check()               # 索引與資料不一致時丟出例外；SQL 的寫法是 SELECT check()
print(db.execute("SELECT count(*) FROM logs").scalar())
db.close()
```

```output
2000
```

從檔案讀到的每一頁都會驗證檢查碼。讀到的內容和寫進去的不一樣時，得到的是 `CorruptError`，不會回傳錯的資料。

## 版本與相容性

- 檔案格式的名稱在 `qsql.FORMAT`。0.11.0、0.12.0、0.13.0 寫的檔案格式相同，可以互相開啟。
- 0.6.0 以後寫的檔案都可以直接開啟，並在下一次 checkpoint 時升級成目前的格式。升級之後舊版程式打不開。
- 升級引擎之前先備份檔案。

## 平台

每次修改，引擎的測試、Python 介面的測試與文件裡的範例都會在下面這些平台上由 CI 執行（`.github/workflows/wheels.yml`）：

| 平台 | wheel | 測試 |
|---|---|---|
| Windows x64 | 有 | 全部 |
| Linux x64（glibc 2.17 以上） | 有 | 全部 |
| Linux arm64（glibc 2.17 以上） | 有 | 全部 |
| macOS，Apple 晶片 | 有 | 全部 |
| macOS，Intel | 有 | 只建置，沒有執行（CI 沒有 Intel 的機器） |

一個 wheel 適用 Python 3.9 以上的所有版本。其他平台從原始碼安裝，需要 Rust 工具鏈。

## 已知的限制

- 同時只有一個寫入交易。寫入會排隊，查詢可以並行。
- 檔案不會縮小；沒有 `VACUUM`。
- 一筆交易的內容在提交前都在記憶體裡。對很大的資料表建檢索索引是一筆提交；大表建議先建一個小的索引再用 `ALTER RETRIEVAL INDEX ... REBUILD`（背景分批），或用 `ASYNC`。
- server 沒有驗證與 TLS，也沒有自動的故障轉移。
- SQL 不支援的部分見 [SQL 語法參考](sql.md)。

更完整的清單與量測數字在 `engine/README.md`。
