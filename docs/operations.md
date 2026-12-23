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

- **好幾個行程可以同時開啟同一個檔案，像 SQLite 的 WAL 模式。** 每個行程都可以讀寫：查詢從不等別人寫入；寫入一次一個，別的行程正在交易中時，最多等 `busy_timeout` 秒，逾時丟 `BusyError`；等的行程依先後輪到。一個行程提交之後，任何行程的下一個敘述就讀得到。一個行程被強制結束（包含交易做到一半、提交做到一半），其他行程馬上繼續，它已經提交的都在，沒提交的都不在；不會留下要手動清的鎖定檔。`PRAGMA data_version` 在任何行程提交之後改變。
- 同一個行程裡，一個檔案只開一次：再開一次會得到 `BusyError`（Python、Node.js 與 C 介面會讓同一個行程的連線共用已經開著的那一個）。同一個行程裡的多個執行緒可以共用同一個連線，見 [Python 介面](python.md)。
- 共用靠作業系統的檔案鎖定與一小塊共用記憶體，兩者都只在同一台機器上有效：檔案放在網路磁碟（NFS、SMB 等）上時，一次只能被一個行程開啟（第二個開啟者得到 `BusyError`）；放在別的容器或別的 Windows 工作階段裡、不共用記憶體的行程會被拒絕。不同機器之間要共用，用 [server 模式](server.md)。0.14.0 以前的版本不會和新版同時開同一個檔案，會互相得到 `BusyError`。
- 唯讀開啟（`qsql.connect(..., read_only=True)`）：好幾個行程可以同時唯讀開啟同一個檔案，這時誰都不能開來寫入；有行程開來寫入時，也不能唯讀開啟。
- 每個行程各自在記憶體裡保留資料庫的狀態，並套用別的行程的提交：每個行程用的記憶體（`memory_budget`）是各自算的，別的行程每次提交，這邊的下一個敘述要先套用它（一筆一列的提交約 10 到 30 微秒）；別的行程寫了 checkpoint 之後，其他行程會在背景重新載入一次（大約是開啟檔案的時間）。
- 刪除或改寫資料釋出的空間先留在檔案裡，給之後的寫入重用；關閉檔案時或執行 `VACUUM` 時才還給檔案系統（見[檔案大小](#檔案大小)）。

## 提交與當機

- 提交返回時，資料已經寫進檔案並同步到磁碟。之後當機或斷電，重新開啟時這筆提交還在。
- 還沒提交的交易，當機後完全不存在；不會有「寫了一半」的列或索引。
- 重新開啟時會重播上一次 checkpoint 之後的日誌，不需要任何修復步驟。

## checkpoint

提交先寫進日誌。checkpoint 把日誌裡的變動整理進資料頁，之後開檔就不必重播那一段。

checkpoint 會自動發生：日誌累積 64 MiB 時、設了記憶體預算而未整理的變動超過預算的四分之一時、資料庫停下來時，以及最後一個連線關閉時。「停下來」是未整理的變動至少 4 MiB，而且 1 秒沒有提交、也沒有敘述在執行；一直有查詢的話，是 10 秒沒有提交。有行程替副本保留日誌（server 的 `--log-retain`）時，停下來不會做 checkpoint。通常不需要自己呼叫；要立刻做一次：

```python
db.checkpoint()          # SQL 的寫法是 CHECKPOINT
```

## 檔案大小

刪除的列、改寫前的舊內容、checkpoint 整理過的日誌，佔用的空間都會釋出，但先留在檔案裡給之後的寫入重用。把這些空間還給檔案系統有兩個時機：

- **關閉時自動做。** 這次開啟有寫入過資料，最後一個連線關閉時，如果檔案有十分之一以上是空的（而且至少 256 KiB），引擎會把檔尾的內容搬進前面的空位，再把檔案截短。日誌用過、不再需要的空間也算在「空的」裡面。只讀取、沒有寫入的那一次開啟不會做這件事：讀取不會改動檔案，空位留給下一次有寫入的關閉，或 `VACUUM`。一次關閉最多搬大約 500 MiB，沒搬完的留給下一次。
- **隨時自己要求。** `db.vacuum()` 一直做到沒有東西可搬為止，回傳檔案少了多少位元組（呼叫前後檔案長度的差，沒有變小就是 0）。SQL 的寫法是 `VACUUM`，結果是一列 `freed_bytes`。

小資料庫的檔案也小：新建的資料庫是 64 KiB，放進五十列短資料、關閉之後是 96 KiB。日誌一開始只佔一頁（16 KiB），寫滿了換到兩倍大的一段，最大 1 MiB；所以連線開著、持續寫入的時候，檔案會比資料多出日誌的長度，關閉或 `VACUUM` 之後收回。（0.13.0 的日誌每一段固定 1 MiB，空的資料庫就是 1 MiB。）

```python
big = qsql.connect("size.qsql")
big.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
big.executemany("INSERT INTO notes VALUES (?, ?)", [(i, "很長的一段文字" * 1500) for i in range(400)])
big.execute("DELETE FROM notes WHERE id % 4 > 0")
big.checkpoint()
before = os.path.getsize("size.qsql")

freed = big.vacuum()
after = os.path.getsize("size.qsql")
print(freed == before - after, after < before / 2)
print(big.execute("SELECT count(*) FROM notes").scalar())
print(big.execute("VACUUM").columns)
print(big.status()["storage"]["older_layouts"])
big.close()
```

```output
True True
100
['freed_bytes']
False
```

- 執行期間，其他的讀取與寫入會等它做完，和 checkpoint 一樣。時間和要搬的資料量成正比：1.1 GB、其中一半是空的檔案，`VACUUM` 花 1.4 秒，縮到 534 MB；同一個檔案改由關閉時處理是 1.5 秒，縮到 589 MB。沒有東西可搬時不到 0.1 秒。
- 任何時間點當機或斷電都不會損壞資料：重新開啟時，檔案不是原來的樣子，就是縮小之後的樣子，內容相同。
- 做完之後檔案裡還會留一點空位，是下一次 checkpoint 要用的：大約是檔案的 2%，再加十頁（160 KiB）以內。對已經縮小過的檔案再做一次，檔案不會變，回傳 0。
- 日誌不會把檔案撐大：`VACUUM` 與關閉時的縮小都把日誌換到只有一頁（16 KiB）的新區段，原來那一段整段收回。
- `VACUUM` 還會整理「只死了一部分」的頁（很多小筆資料共用一頁，其中幾筆被刪除或改寫），這是關閉時的自動縮小不做的。整理期間檔案會暫時變大，做完才縮小，所以磁碟要留餘裕：每隔一列刪除的 131 MB 檔案，過程中最大到 202 MB（原來的一倍半），做完是 81 MB。
- 剛寫入、還只在日誌裡的變更，`VACUUM` 會先寫進頁面（等於先做一次 checkpoint）。已經很小的檔案可能因此比呼叫前長一點，這時回傳 0。
- 日誌裡還有上一次沒有正常關閉留下的提交時（行程被結束、斷電），`VACUUM` 一樣先把它們寫進頁面再做。
- 不想在關閉時做這件事（例如檔案很大、內容一直在換、又希望關閉越快越好），開檔時加上 `keep_free_pages=True`：

```python no-run
db = qsql.connect("big.qsql", keep_free_pages=True)
```

- 行程開著不關的時候，檔案不會自己縮小。[server 模式](server.md)就是這種情況：請定期對資料庫送 `VACUUM`。

`VACUUM`、`vacuum()` 與 `keep_free_pages` 是 0.14.0 才有的；0.13.0 的檔案只會長大。

### 0.13.0 以前寫的檔案

0.14.0 把檢索索引、向量與很長的列存得比較省。最大的差別是同一份內容只存一次：檢索索引不再另外保存段落的文字與向量欄位的向量，而是記下它們在資料表的哪裡。同樣的 2 萬段文字（文字 16 MB、1024 維向量 82 MB），關閉之後的檔案大小：

| 內容 | 0.13.0 | 0.14.0 |
|---|---|---|
| 只有文字的資料表 | 42.0 MB | 17.7 MB |
| 文字 + 檢索索引（全文） | 191.6 MB | 87.2 MB |
| 文字 + 向量欄位 | 183.1 MB | 102.0 MB |
| 文字 + 向量欄位 + 檢索索引 | 523.4 MB | 201.8 MB |

- 舊版寫的檔案用 0.14.0 開啟之後照常讀寫，原有的內容維持舊的存法。之後新建的資料表與檢索索引（包含 `REBUILD` 出來的新世代）用新的存法。
- **對舊檔案執行一次 `VACUUM`，整個檔案就改成新的存法。** 不必重建索引，也不會再呼叫 embedding 模型；答案和之前相同。上表 0.13.0 寫的檔案實際做一次：523.4 MB 的花 1.4 秒，變成 203.4 MB；191.6 MB 的花 0.5 秒，變成 93.1 MB。
- `db.status()["storage"]["older_layouts"]` 是 `True`，表示檔案裡還有舊存法的內容；`VACUUM` 之後是 `False`。
- 轉換是在一次 checkpoint 裡完成的：中途當機或斷電，重新開啟時檔案不是轉換前的樣子，就是轉換後的樣子，再 `VACUUM` 一次即可。
- 轉換期間新舊兩份同時存在，檔案會暫時變大，磁碟要留餘裕：上面 523.4 MB 的檔案過程中最大到 552 MB；沒有什麼空頁的檔案比例更高，183 MB 的最大到 267 MB（原來的 1.5 倍），做完是 106 MB。
- 0.14.0 寫過的檔案，0.13.0 以前的版本打不開（見[版本與相容性](#版本與相容性)）。

## 備份

最單純的做法是關閉資料庫之後複製檔案。

不能關閉時，用 `db.raw.backup(新檔名)`（`qsql.dbapi2` 的連線則是 `backup(另一個連線)`，見[從 sqlite3 換過來](sqlite3.md#備份與複製)）。它在兩次提交之間把整個檔案複製出去，寫入不必停：別的執行緒照常查詢，它們的提交等複製完成再進行；還沒提交的交易不在複本裡。複本是一個完整的 Qsql 檔案，開啟時會重播其中的日誌。

```python
db.raw.backup("while-open.qsql")

copy = qsql.connect("while-open.qsql")
print(copy.execute("SELECT count(*) FROM logs").scalar())
copy.close()
```

```output
2000
```

也可以自己複製檔案：先讓寫入停下來，做一次 checkpoint，再複製。複製期間不能有寫入，包含背景補算向量的寫入。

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

每個開啟的資料庫有一個記憶體預算：引擎把自己的記憶體用量控制在這個數字以內，放不下的資料需要時再從檔案讀。不指定時，預算是 1 GiB；機器（或容器）的記憶體不到 4 GiB 時，取它的四分之一。0.13.0 以前的預設是不設上限。

```python
with qsql.connect("big.qsql") as big:                                # 預設
    print(big.status()["storage"]["memory_budget"] == qsql.default_memory_budget())
with qsql.connect("big.qsql", memory_budget="512M") as big:          # 也可以寫位元組數：512 * 1024**2
    print(big.status()["storage"]["memory_budget"])
with qsql.connect("big.qsql", memory_budget="unlimited") as big:     # 不設上限
    print(big.status()["storage"]["memory_budget"])
```

```output
True
536870912
None
```

大小可以寫成 `"512M"`、`"4G"`、`"1.5G"`（K、M、G 都是 1024 的次方），或直接給位元組數。server 用 `--memory-budget 4G`，每個資料庫各有一份。

怎麼選：

- **資料放得進預算**（大多數的情況）：不用調。速度和不設上限差不多（見下表），記憶體還比較少，因為不設上限時同一份資料在頁面快取和解開後的結構裡各有一份。
- **資料比預算大**：查詢與寫入會變慢，因為要從檔案讀頁。特別是邊寫邊查的時候：寫入會把查詢要用的頁擠出去。機器的記憶體有餘裕，就把預算調大。
- **`"unlimited"`**：讀過的資料都留在記憶體，最快；用量隨讀過的資料成長，全部讀過之後比檔案還大（1.6 GiB 的檔案，各種查詢都做過之後行程多用 1.8 到 1.9 GiB）。確定資料放得進記憶體時才用。

預算管什麼、不管什麼：

- 開檔很快，不會先把檔案讀進來。
- 預算只計算引擎自己的記憶體，不包含您的 Python 程式，也不包含查詢結果：一次取回很多列（尤其是帶向量的欄位）時，結果本身就佔記憶體。
- 行程實際佔用的比引擎的計數多 10 到 30 MiB。剛做完大量寫入、或剛取回很多列的那一秒內會高出很多：程式已經釋放的記憶體，Windows 要過幾百毫秒才收回去。6 萬段、每筆交易 5,000 列載入完的那一刻，行程多用 356 到 386 MiB，不到一秒後是 201 到 205 MiB（預算 192 MiB，引擎的計數 169 到 174）。用工作管理員看記憶體時，等一兩秒再看。
- 進行中的交易不在預算內。交易的內容在提交前都在記憶體裡，提交的當下需要多少看資料列的內容。向量為主的，大約是那筆交易資料量的 5 到 7 倍（資料列、由它產生的索引內容、寫進日誌的那一份）：5,000 列、每列一個 2048 維向量（44 MB）的交易，提交時多用約 300 MB；分成每筆 1,000 列就是約 60 MB。有全文索引的文字，大約是文字量的 18 倍：5,000 段、共 5.8 MiB 文字的交易，提交時多用約 100 MiB。大量載入時把交易切小，記憶體就貼近預算。
- 寫入的文字，它的全文索引在下一次 checkpoint 之前以可修改的形式留在記憶體，大約是文字量的 12 倍（8,000 段、共 9.6 MiB 的文字：121 MiB；寫進檔案之後是 64 MB）。未寫出的內容超過預算的四分之一、日誌累積 64 MiB，或資料庫停下來 1 秒時（見 [checkpoint](#checkpoint)）會自動 checkpoint，這些記憶體就放掉了。想在載入完立刻放掉，呼叫一次 `db.checkpoint()`：8,000 段加 256 維向量載入後行程多用 167 MiB，`checkpoint()`（0.3 到 0.7 秒）之後是 39 MiB，之後查詢用到的頁再讀回來（再問 400 個查詢之後 74 MiB）。

6 萬段文字加 2048 維向量（檔案 1.6 GiB），同一批查詢（全文、向量、混合、帶過濾條件的，各取 100 筆；向量檢索是精確的）問過三輪之後行程多用的記憶體，以及第三輪每次查詢的時間。這批查詢讀到檔案的三分之一左右：

| 預算 | 行程多用的記憶體 | 全文檢索 | 向量檢索 | 混合檢索 |
|---|---|---|---|---|
| `"unlimited"` | 950 MiB | 0.52 到 0.55 ms | 4.4 到 4.5 ms | 4.8 到 5.1 ms |
| `"4G"` | 552 MiB | 0.60 到 0.67 ms | 4.5 到 4.6 ms | 5.1 到 5.3 ms |
| 預設（1 GiB） | 552 MiB | 0.60 到 0.64 ms | 4.6 ms | 5.1 到 5.3 ms |
| `"512M"` | 484 到 492 MiB | 0.63 到 0.69 ms | 4.6 到 4.9 ms | 4.9 到 5.1 ms |
| `"192M"` | 222 到 228 MiB | 0.71 到 0.78 ms | 11 ms | 11 ms |

和不設上限相比，預設的預算下全文檢索慢 0.1 ms，向量與混合檢索慢 5% 左右，記憶體少四成。載入這個檔案（每筆交易 5,000 列）：預設 26 到 28 秒，不設上限 25 秒。數字來自 `harness/scripts/budget_compare.py`，兩天各跑兩次。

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

- 檔案格式的名稱在 `qsql.FORMAT`。0.14.0 寫的是 `qsql-e14/1`。0.11.0、0.12.0、0.13.0 寫的是 `qsql-e11/1`，這三個版本可以互相開啟對方的檔案。
- 0.6.0 以後寫的檔案 0.14.0 都可以直接開啟，並在下一次 checkpoint 時升級成目前的格式。
- 升級之後舊版程式打不開，也不會讀錯或改動檔案：0.13.0 開啟 0.14.0 寫過的檔案時會得到錯誤訊息 `this file's snapshot format is version 14; this Qsql reads up to version 11`。沒有降回舊格式的方法。
- 只開啟、查詢、關閉，不會寫 checkpoint，檔案每一個位元組都維持原樣，舊版還能開。兩種情況例外：上一次沒有正常關閉（開啟時重播了日誌，關閉時會寫一次 checkpoint），或這次用了[近似查詢](retrieval.md#近似查詢)（`FETCH APPROX`：引擎在背景量測召回率，關閉時把量測結果存進檔案，也是一次 checkpoint）。這兩種情況下檔案會升級。沒有改動任何資料的提交不算寫入：`BEGIN … COMMIT` 裡只有查詢、`DELETE` 或 `UPDATE` 沒有符合任何列、`CREATE TABLE IF NOT EXISTS` 的資料表已經存在，都不會寫檔案。
- 升級引擎之前先備份檔案。
- 舊檔案升級之後要變小，見[0.13.0 以前寫的檔案](#0130-以前寫的檔案)。

## 平台

每次修改，引擎的測試、Python 介面的測試與文件裡的範例都會在下面這些平台上由 CI 執行（`.github/workflows/wheels.yml`）：

| 平台 | wheel | 測試 |
|---|---|---|
| Windows x64 | 有 | 全部 |
| Linux x64（glibc 2.17 以上） | 有 | 全部 |
| Linux arm64（glibc 2.17 以上） | 有 | 全部 |
| macOS，Apple 晶片 | 有 | 全部 |
| macOS，Intel | 有 | 全部 |

一個 wheel 適用 Python 3.9 以上的所有版本。其他平台從原始碼安裝，需要 Rust 工具鏈。

## 已知的限制

- 同時只有一個寫入交易。寫入會排隊，查詢可以並行。
- 好幾個行程開著同一個檔案時：檔案只在最後一個行程關閉時縮小；一個被暫停很久的行程（例如停在除錯器裡）還在讀的那個 checkpoint，它的頁不會被重用，檔案最多多出那時候的大小，等它繼續或結束才收回；這樣的行程如果正佔著寫入交易，別的行程的寫入會等到逾時。0.14.0 與 0.13.0 不會同時開同一個檔案：一邊開著時，另一邊得到 `BusyError`（macOS、Linux、Windows 都是）。
- 行程 `fork` 之後，子行程不能使用 `fork` 之前開的連線，要在子行程裡自己 `qsql.connect`。Python 的 `multiprocessing` 用 `spawn` 或 `forkserver` 啟動方式時沒有這個問題；用 `fork` 時，在子行程的函式裡開啟，不要把連線從父行程帶進去。
- 檔案只在關閉時與執行 `VACUUM` 時縮小；一直開著的行程（包含 server）不會自己做，見[檔案大小](#檔案大小)。
- 一筆交易的內容在提交前都在記憶體裡，不受記憶體預算限制（見[記憶體預算](#記憶體預算)）。對很大的資料表建檢索索引是一筆提交；大表建議先建一個小的索引再用 `ALTER RETRIEVAL INDEX ... REBUILD`（背景分批），或用 `ASYNC`。
- server 沒有驗證與 TLS，也沒有自動的故障轉移。
- SQL 不支援的部分見 [SQL 語法參考](sql.md)。

更完整的清單與量測數字在 `engine/README.md`。
