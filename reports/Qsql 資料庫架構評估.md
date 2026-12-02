# 先擴充 SQLite，讓數據決定何時自寫引擎

**Qsql 最適合走分階段路線。第一階段以原版 SQLite（2026 年 10 月最新為 3.54.1）作為儲存與交易核心，也就是選項 (a)，再用 Rust 在上面實作自己的檢索核心**：一張仿照官方 vec1 影子表配置、但改用 RaBitQ 量化碼並內嵌分區與權限鍵的 IVF 向量虛擬表，一個掛在 FTS5 上的繁中自訂 tokenizer，以及一層把混合檢索與權限條件編譯成可下推計畫的 SQL 改寫層。不 fork SQLite 或 libSQL，不以 Turso 或 Lance 為底，也不直接採用現成產品。理由是截至 2026 年 10 月，沒有任何現成方案同時做到嵌入式單檔、標準 SQL、向量加 BM25 混合檢索、同交易索引一致、權限感知與好用的繁中全文。Qsql 能形成差異的四件事全部落在檢索層，而原版 SQLite 的虛擬表兩階段提交，已經能讓文件、chunk、embedding 與索引在同一筆交易裡原子提交。至於「能不能自己寫引擎、不必侷限 B-tree」，答案是**可以；不可變 segment 加 LSM 的設計本來就是搜尋與向量系統的業界常態。但這是以年計的工程，測試投入要和引擎本身一樣多**：DuckDB 從第一行程式碼到 1.0 花了約六年，Turso 的 Rust 重寫宣布近兩年仍未到 1.0，Qdrant 以 75 人以上的團隊花了約 13 個月才汰換 RocksDB，SQLite 的測試程式碼約是本體的 590 倍。因此自寫引擎應該放在第三階段，只在量測到觸發條件時才啟動，並以第一階段的 SQLite 版本作為差異測試的參照實作。元件層級的建議如下：每個檢索範圍約十萬筆以下直接精確掃描，十萬到兩百萬用 B-tree 內的 IVF-RaBitQ 加重排，更大時再加兩層中心點與 SPFresh 式維護；過濾採選擇率切換，並保證權限條件在截斷 top-k 之前下推；繁中全文以 NFKC 與 OpenCC 正規化加 unigram＋bigram 為預設；融合以 RRF 起步，累積約四十筆標註後改用正規化加權。最大的未知數是繁中檢索品質，以及 B-tree 內 IVF-RaBitQ 在過濾與異動下的實際表現，這兩項都沒有公開數據，必須在第零階段自建評測取得。

## 沒有現成產品六項全中，Qsql 的護城河在檢索層而非儲存層

本報告用六項需求檢驗 2026 年 10 月的主要候選：嵌入式單檔輕量（R1）、標準 SQL（R2）、向量加 BM25 加內建混合（R3）、列與索引同交易一致（R4）、過濾與權限感知（R5）、繁中全文（R6）。**九個主要產品沒有一個六項全中，每一個至少缺兩項**，最接近的兩個也各有致命傷。OceanBase seekdb 功能最完整，但 **v1.4.0（2026-08-27）把嵌入模式從宿主行程內執行改成透過 MySQL 協定溝通的獨立背景行程**，執行檔 132.4 MiB、穩態記憶體 166.3 MiB（廠商自測）([seekdb v1.4.0](https://github.com/oceanbase/seekdb/releases/tag/v1.4.0))。它的 HNSW 自 v1.3.0 起預設為非同步、最終一致；廠商自己的數據顯示，在 Cohere-10M 上同步模式只有 69 QPS、非同步 1,523 QPS，而且召回率僅約 0.74 ([seekdb v1.3.0](https://github.com/oceanbase/seekdb/releases/tag/v1.3.0))。它的 jieba 斷詞外掛被官方標示為實驗性、不建議用於正式環境，文件也完全沒提繁體 ([seekdb 全文索引](http://docs.seekdb.ai/seekdb/full-text-index/))。SurrealDB 3.3 在 R3、R4、R5 最接近：索引更新在文件操作的同一交易內同步完成 ([SurrealDB DEFINE INDEX](https://surrealdb.com/docs/surrealql/statements/define/indexes))，2026 年 9 月的 3.3.0 新增宣稱同時支援簡繁的 `segment(chinese)` 斷詞器 ([SurrealDB DEFINE ANALYZER](https://surrealdb.com/docs/surrealql/statements/define/analyzer))。但它用的是 SurrealQL 而非標準 SQL，核心採 **Business Source License 1.1** ([SurrealDB GitHub](https://github.com/surrealdb/surrealdb))；4.0 之前的 BM25 還會把出現在半數以上文件的詞權重歸零，小語料可能整批得零分 ([SurrealDB 混合檢索](https://surrealdb.com/docs/learn/data-models/vector-search/hybrid-search.md))。

其餘候選缺得更多。LanceDB OSS 的資料是目錄而非單檔，新寫入的列在手動執行 `optimize()` 之前不會進索引，只能靠對未索引列暴力搜尋來維持結果完整 ([LanceDB 重建索引](https://docs.lancedb.com/indexing/reindexing))。PGlite 只在 JS 執行環境運作、單一連線、標示 Alpha，也沒有 zhparser 或 pg_jieba ([PGlite](https://github.com/electric-sql/pglite)；[PGlite 擴充](https://pglite.dev/extensions/))。DuckDB 2.0 的 HNSW 持久化仍是實驗功能，自訂索引的 WAL 復原尚未實作，官方建議勿用於正式環境 ([DuckDB vss](https://duckdb.org/docs/2.0/core_extensions/vss.html))；它的全文擴充預設忽略規則甚至會丟掉所有非 a–z 字元 ([DuckDB fts](https://duckdb.org/docs/2.0/core_extensions/full_text_search.html))。Milvus Lite 3.x 是純 Python 重寫，沒有任何認證或 RBAC，BM25 的 IDF 只在 segment 內計算 ([milvus-lite](https://github.com/milvus-io/milvus-lite))。Zvec 內建 Jieba，但沒有 SQL，也沒有記載交易 ([Zvec](https://github.com/alibaba/zvec))。Chroma 的 RRF 混合檢索 API 只在雲端提供 ([Chroma Search API](https://docs.trychroma.com/cloud/search-api/overview))。就連 Infinity 標榜繁體的 `traditional` 分析器，也只是把 Jieba 的輸出轉成繁體字 ([Infinity 搜尋指南](https://infiniflow.org/docs/search_guide))。**沒有任何產品公布過繁中全文檢索的品質評測。**

市場上的空缺因此很具體，共有四項：一套以繁中為先的全文處理鏈；把權限述詞推進 ANN 與 BM25 掃描、保證 top-k 完整且不外洩的檢索；在行程內、單檔、標準 SQL 的引擎裡同交易維護向量與 BM25 索引；以及在 SQL 中直接可用的融合運算子。值得注意的是，以規模為導向的引擎正在主動放棄 R4：seekdb 預設非同步，LanceDB 的索引會落後，DuckDB 缺 WAL 復原。只有 Turso 的實驗性 FTS 與 SurrealDB 堅持同交易 ([Turso：Beyond FTS5](https://turso.tech/blog/beyond-fts5))。**這四項空缺沒有一項需要新的儲存引擎；它們需要的是斷詞器、懂過濾的規劃器、可交易的 IVF 索引與融合運算子。**這是選擇底層時最關鍵的判斷。下表用同一把尺比較七條路線，後兩節說明各項判定的依據。

| 選項 | 嵌入式／單檔 | 列＋向量＋全文同交易 | 繁中與權限的可控性 | 成熟度與主要風險 | 判定 |
|---|---|---|---|---|---|
| (a) 原版 SQLite＋虛擬表／影子表＋Rust 層＋改寫層 | 是（單檔＋`-wal`/`-shm`） | 是：影子表與資料同交易，虛擬表兩階段提交 | 高：FTS5 tokenizer v2，自寫虛擬表可內嵌權限鍵 | 核心極成熟；vec1 未達 1.0；規劃器下推受限 | **第一階段採用** |
| (b) fork SQLite／libSQL | 是 | 是（libSQL 的 DiskANN 存在影子表） | 中 | libSQL 停在 SQLite 3.47.0、進入維護模式；TH3 測試不公開 | 不建議 |
| (c) Turso Rust 引擎 | 是 | FTS 同交易，但交易內讀不到自己的寫入；沒有 ANN 索引 | 中：Index Method API 仍是實驗功能，沒有 CJK 斷詞 | v0.8.3 未達 1.0；手冊稱 MVCC 不可用於關鍵資料；不能載入 SQLite C 擴充 | 持續觀察，保留移植路徑 |
| (d) Lance／LanceDB | 否，資料集是目錄 | 單表樂觀提交；OSS 版索引要手動 `optimize()` | 中：jieba／ICU／ngram | crate 約每 3 週一個大版本；MemWAL 仍是實驗功能 | 只當元件或分析層 |
| (e) 自寫 segment／LSM＋欄式＋DataFusion | 可設計成單檔 | 可自行設計 | 最高 | 需多人多年；測試投入與引擎等量 | 條件式第三階段 |
| (f) 現成 LSM／KV＋自建索引 | redb 是單檔；RocksDB、fjall 是目錄 | KV 交易可涵蓋所有結構 | 高 | 圖索引放進通用 KV 屢遭挫敗；fjall 只有一位維護者 | 不當主底座，redb 可當元件 |
| (g) 直接採用現成產品 | 多數否 | 只有 SurrealDB 與 Turso FTS 堅持同交易 | 低：都沒有繁中評測 | SurrealDB 非標準 SQL 且採 BSL；seekdb 已不在行程內執行 | 當基準對照與退場選項 |

## 原版 SQLite 的影子表免費給出交易一致，查詢規劃器的限制則逼出改寫層

原版 SQLite 官方開放的擴充面是應用程式定義的 SQL 函式、排序規則、虛擬表與 VFS ([SQLite 可載入擴充](https://sqlite.org/loadext.html))，這已足夠把向量與 BM25 做成虛擬表。資料存在同一檔案裡的普通 B-tree「影子表」中，寫入與其他所有寫入在同一筆交易提交。**虛擬表採兩階段提交：所有虛擬表的 xSync 都先於任何 xCommit 執行，任一個 xSync 失敗，整筆交易就回滾**；另有 xSavepoint 系列支援巢狀與敘述層級的回滾 ([SQLite 虛擬表文件](https://sqlite.org/vtab.html))。虛擬表本身不能掛觸發器，但普通資料表上的觸發器可以寫入虛擬表 ([SQLite 虛擬表文件](https://sqlite.org/vtab.html))。所以「刪掉一份文件，連帶刪除 chunk，再同步刪除全文與向量索引項」可以在一筆交易內原子完成，不需要 Oracle 式的日誌、墓碑標記或事後整併。FTS5、vec1 與 sqlite-vec 都是這樣運作的。

最有力的證據是 SQLite 官方自己的選擇。Dan Kennedy 撰寫的 **vec1（0.8 版，公有領域）採用 IVFADC，可搭配 none、PQ、OPQ 或 BQ 量化。它把每個 IVF bucket 存成影子表 `%_idx(bucket, first, last)` 上的一段 B-tree 鍵範圍，裡面是打包好的 rowid 與量化碼** ([vec1 原始碼](https://sqlite.org/src/file?name=ext/vec1/vec1.c&ci=tip))。中繼資料欄位上的比較條件會在 ANN 搜尋內、取 top-K 之前執行；串流模式則讓來自 join 的過濾條件仍能填滿 LIMIT ([vec1 使用手冊](https://sqlite.org/vec1doc.html))。官方基準在 AMD 5950X 上以單執行緒、含重排序的條件測試：**128 萬筆 512 維 CLIP 向量以 2,684 QPS 達到 recall@10 0.955；76.9 萬筆 1024 維 mxbai 向量以 2,251 QPS 達到 0.930，放寬參數後以 883 QPS 達到 0.983；訓練與建索引（16 執行緒）都只要秒級（25.9 秒與 4.75 秒）**。不重排時，recall@10 只剩 0.618–0.626 ([vec1 基準](https://sqlite.org/vec1bench.html))。這證明 B-tree 很適合承載 IVF 倒排串列。

問題在 vec1 本身。作者在 2026 年 3 月仍說「測試嚴重不足」([SQLite 論壇：vec1 更新](https://sqlite.org/forum/info/c9d69d74c6644dd19614851e46e2bd29615b922407fdb730529a755e2630d652))，論壇使用者回報過多個記憶體安全錯誤 ([SQLite 論壇](https://sqlite.org/forum/info/a09b103d9d41ed25a357a42aa22ca32a93d4a5fb9b10eb40ab3e14cde508e8f1?t=c))。它只支援 float32，分區鍵與多執行緒查詢都還在路線圖上 ([vec1](https://sqlite.org/vec1))。它也沒有實作 xShadowName，所以影子表在 DEFENSIVE 模式下不受寫入保護 ([vec1 原始碼](https://sqlite.org/src/file?name=ext/vec1/vec1.c&ci=tip))。**建議第零階段直接用 vec1 做原型與基準，正式版則用 Rust 自寫 IVF-RaBitQ 虛擬表。**新虛擬表沿用 vec1 已驗證的影子表配置，再補上分區與權限鍵、多位元量化碼、int8/f16 重排副本、影子表保護，以及決定性的向量分派；vec1 則保留為差異測試的參照。

同一批證據也說明 B-tree 不適合什麼。sqlite-vec 作者在 M4 MacBook Pro 上測試 100 萬筆 1024 維向量，**DiskANN 圖索引插入花了 55 分 21 秒、占 11.94 GB，查詢 33.6 ms、recall 0.980；IVF（nlist=1024、nprobe=32）查詢 37 ms、recall 0.988** ([sqlite-vec PR #278](https://github.com/asg017/sqlite-vec/pull/278)；[PR #277](https://github.com/asg017/sqlite-vec/pull/277))。作者把 DiskANN「非常慢的插入」歸因於 B-tree 走訪與大型 blob 的溢位頁 ([sqlite-vec PR #278](https://github.com/asg017/sqlite-vec/pull/278))。libSQL 也有應用程式遷移後，向量資料從 3.5 MB 膨脹到 50 MB 的案例 ([Turso：向量索引的空間複雜度](https://turso.tech/blog/the-space-complexity-of-vector-indexes-in-libsql))。結論是**在 SQLite 裡用 IVF，不用圖索引**。重排用的完整向量應放在以 rowid 為鍵的獨立表，讓重排變成一連串 B-tree 查找，而不是讀取溢位頁；sqlite-vec 的 rescore 索引這樣做之後，讀取快了約 10–15% ([sqlite-vec PR #276](https://github.com/asg017/sqlite-vec/pull/276))。

SQLite 真正的限制在查詢規劃器。xBestIndex 只看得到以 AND 串接、形如「虛擬表欄位 運算子 運算式」的條件，而且**只有當 ORDER BY 的每一項都是虛擬表的普通欄位時才會傳入，所以 `ORDER BY distance(embedding, ?)` 永遠不會下推**；LIMIT 也只在少數查詢形狀下看得到 ([SQLite 虛擬表文件](https://sqlite.org/vtab.html)；[vec1 參考](https://sqlite.org/vec1ref.html))。vec1 手冊舉的例子很傳神：把 `WHERE in_stock = 1` 寫成 `WHERE in_stock`，下推就會靜默停止，過濾改在選出 top-K 之後才執行，「等同於靜默地調小 K」([vec1 使用手冊](https://sqlite.org/vec1doc.html))。對權限感知檢索而言，靜默調小 K 就是結果不完整，改寫出錯就是資料外洩。此外，新型別、`CREATE INDEX … USING ivf` 這類新 DDL，以及普通資料表上的自訂索引存取方法，都非 fork 不可；向量只能存成 BLOB ([SQLite 資料型別](https://sqlite.org/datatype3.html))。**因此 SQL 改寫層是必要元件，不是選配。**它把 Qsql 的混合查詢編譯成明確的 CTE 與表值函式計畫，保證權限與過濾條件以虛擬表接受的形式下推；做不到時就改走精確路徑，不交給規劃器碰運氣。

單一寫入者是另一個常被高估的限制。WAL 模式下同一時間只能有一個寫入者 ([SQLite WAL](https://sqlite.org/wal.html))，但 Turso 的實測顯示，**原版 SQLite 在每批 100 列、synchronous FULL 的設定下可達約每秒 15 萬列，且不隨執行緒數改變；只有每筆交易內含 1 ms 運算時，才掉到約每秒 8 萬列** ([Turso 並行寫入](https://turso.tech/blog/beyond-the-single-writer-limitation-with-tursos-concurrent-writes))。RAG 的寫入以匯入為主，只要在開交易前算好 embedding 並批次寫入，單一寫入者就夠用。真正的危險是長時間的索引維護占住寫鎖：sqlite-vec 內建的 IVF k-means「可能占住寫鎖數分鐘」([sqlite-vec PR #277](https://github.com/asg017/sqlite-vec/pull/277))。Qsql 應在交易外訓練中心點，再用短交易套用結果；vec1 已經示範過，模型可以在別台主機訓練後當成 blob 套用 ([vec1 使用手冊](https://sqlite.org/vec1doc.html))。至於 begin-concurrent 與 HC-tree，兩者都只存在於分支上，HC-tree 甚至不支援斷電或作業系統當機後的復原 ([HC-tree 文件](https://sqlite.org/hctree/doc/hctree/doc/hctree/index.html))，所以不列入考慮。

### fork、Turso、Lance 與現成 KV 為何不當底座

fork 的代價已經有人替我們付過。libSQL 的 SQLite 基底仍是 3.47.0（2024 年 10 月），上游已到 3.54.1 ([libSQL VERSION](https://github.com/tursodatabase/libsql/blob/main/libsql-sqlite3/VERSION))，README 也明說新功能都在 Turso 開發 ([libSQL README](https://github.com/tursodatabase/libsql))。Turso 列出放棄 fork 的理由：**SQLite 的測試套件是專有的，很難有信心做大幅修改；C 不是記憶體安全的語言；向量搜尋需要侵入式的位元組碼修改** ([Introducing Limbo](https://turso.tech/blog/introducing-limbo-a-complete-rewrite-of-sqlite-in-rust))。libSQL 的 LM-DiskANN 從隨機挑選的影子列開始搜尋 ([vectordiskann.c](https://github.com/tursodatabase/libsql/blob/main/libsql-sqlite3/src/vectordiskann.c))，索引內容因此不具決定性，日後也會破壞以敘述為單位的複寫。Qsql 若 fork，等於繼承這些成本，卻拿不到 SQLite 的測試資產。

Turso 的 Rust 引擎（MIT 授權）是最值得觀察的替代者，但現在還不適合當底座。它在 2026-10-12 發布 v0.8.3，仍未到 1.0。v0.8.0 的發布紀錄雖然不再稱 MVCC 為實驗功能 ([Turso 版本](https://github.com/tursodatabase/turso/releases))，手冊仍註明 MVCC「尚未達正式環境水準，請勿用於關鍵資料」([Turso 手冊](https://github.com/tursodatabase/turso/blob/main/docs/manual.md))。它不提供 SQLite 的虛擬表 C API，也不能載入 SQLite 的 `.so`/`.dll` 擴充，vec1 與 FTS5 都無法在上面執行，WITH RECURSIVE 也還不支援 ([Turso COMPAT.md](https://github.com/tursodatabase/turso/blob/main/COMPAT.md))。向量只有精確搜尋，ANN 索引仍在路線圖上 ([Turso README](https://github.com/tursodatabase/turso))；以 tantivy 實作的 FTS 在交易內讀不到自己的寫入，也沒有 CJK 斷詞器 ([Turso FTS 文件](https://docs.turso.tech/sql-reference/functions/fts))。它的亮點是實驗中的 Index Method API：**背後的 B-tree 由核心負責；在 MVCC 模式下，經由這個介面寫入的列會像普通資料表一樣做版本控制，擴充本身不需要任何 MVCC 專屬程式碼**。不過它的規劃器很保守，查詢多一個 `WHERE user = ?` 就會退回預設計畫 ([Turso 手冊](https://github.com/tursodatabase/turso/blob/main/docs/manual.md))。務實的避險做法有兩項：讓 Qsql 的檔案維持標準 SQLite B-tree 格式，因為 Turso 原生可讀，且承諾「永遠可以回到 SQLite」([Turso COMPAT.md](https://github.com/tursodatabase/turso/blob/main/COMPAT.md))；同時讓檢索核心與宿主引擎解耦，日後 Turso 若成熟，就能移植到 Index Method 上。

Lance 是最強的 AI 原生欄式格式，卻不適合當交易核心。一個資料集是由資料檔、刪除檔、交易檔與 manifest 組成的目錄樹，規格沒有單檔模式 ([Lance 規格：配置](https://lance.org/format/table/layout/))。每次提交都是單表樂觀提交，並產生一份新 manifest，因此小型 OLTP 寫入會不斷累積 fragment；Lance 自己對此的解法 MemWAL 仍標示為實驗性 ([Lance 規格：MemWAL](https://lance.org/format/table/mem_wal/))。`lance` crate 從 2026 年 7 月 1 日的 8.0.0 到 10 月 29 日的 14.0.2，發了七個大版本 ([docs.rs lance](https://docs.rs/crate/lance/latest))。2026 年 7 月的 PR #7722 更是警訊：**一次條件式 PUT 實際成功，卻回傳模糊的錯誤，失敗處理路徑於是刪掉了已提交 manifest 所引用的檔案，「毀損了一個正式環境的資料表」** ([Lance PR #7722](https://github.com/lance-format/lance/pull/7722))。Lance 的價值在於可以借鏡的設計：2.1 檔案格式、IVF_RQ 索引、MemWAL 的分片單一寫入者，以及作為分析層或匯出層的互通格式。

現成 KV 的證據則指向一個有趣的結論。redb 是純 Rust、單檔的 copy-on-write B+tree，具 ACID 與 MVCC，檔案格式也已穩定 ([redb](https://github.com/cberner/redb))，最貼近 SQLite 的部署模型。fjall 是能力最強的純 Rust LSM，但幾乎只有一位維護者，3.0.0 到 3.1.5 版都被撤回（yanked），也不支援多行程存取 ([fjall 3](https://fjall-rs.github.io/post/fjall-3)；[docs.rs fjall](https://docs.rs/crate/fjall/latest))。更關鍵的是，**把圖索引放進通用 KV 一再失敗**。Qdrant 以壓實造成隨機延遲尖峰、調校困難、C++ 互通拖慢開發為由離開 RocksDB ([Qdrant Gridstore](https://qdrant.tech/articles/gridstore-key-value-storage/))；Weaviate 刻意把 HNSW 留在 LSM 之外 ([Weaviate 儲存](https://docs.weaviate.io/weaviate/concepts/storage))；TiDB 只在 TiFlash 欄式 Stable 層建向量索引 ([TiDB 向量索引](https://docs.pingcap.com/tidbcloud/vector-search-index))；SurrealDB 3.0 在 KV 後端上建全文索引反而慢了 28.6–46.8% ([SurrealDB 3.0 基準](https://dev.to/surrealdb/surrealdb-30-benchmarks-a-new-foundation-for-performance-4ofm))。反過來，倒排 posting 與 IVF 式 posting 很適合放在 KV。換個角度看，**選項 (a) 本質上就是選項 (f)：把 SQLite 的 B-tree 當成有序 KV，存放 IVF 與倒排 posting，同時免費附上 SQL、交易，以及業界測試最徹底的儲存層**。代價是單筆寫入較慢：redb 作者的測試中，逐筆寫入 SQLite 要 7,040 ms，redb 只要 920 ms ([redb README](https://github.com/cberner/redb))。在寫入吞吐成為瓶頸之前，這個代價都值得付。

### 三種主張的分歧：資料結構有共識，只差寄放在哪裡

研究過程中出現三種互相拉扯的主張。第一種是把 IVF-RaBitQ 放進 SQLite 的 B-tree 鍵範圍（vec1 式），不可變 segment 只留給選配的圖索引。第二種是自寫一個刻意收窄的 v1 引擎：單一寫入者、CSN 快照、單檔 extent、segment 位元組直接當成物件，並且先建決定性模擬、再寫功能。第三種是自寫具 block-max WAND 的原生倒排索引，而不是用 FTS5 或嵌入 Tantivy。三者的分歧比表面上小：**它們對資料結構完全同意**，包括帶 RaBitQ 碼與重排的 IVF 倒排串列、LSM 式且帶區塊最大值的倒排 segment、單一寫入者的快照，以及對小型新鮮尾段與小型過濾集合做精確搜尋。**分歧只在於這些結構要寄放在 SQLite 的頁上，還是自己的 extent 上。**

調和方式是：用 Rust 把這些結構實作在與宿主無關的介面之後，先寄放在 SQLite 影子表上。這是最便宜又正確的宿主，原子性、當機復原、備份與複寫工具全部免費。等觸發條件成立，再搬到自己的 segment。

全文索引的分歧也照此處理。FTS5 本身就是「寄放在宿主頁裡的原生 segment 索引」：每筆提交在同一檔案的影子表寫入一棵新 b-tree，之後再增量合併 ([FTS5 文件](https://sqlite.org/fts5.html))。所以第三種主張反對 Tantivy 的理由成立，反對 FTS5 的理由只部分成立。第一階段用 FTS5 加自訂 tokenizer。出現以下任一需求時，再參考 pg_textsearch 的設計，自寫 BMW 倒排虛擬表：需要儲存浮點權重以支援學習式稀疏向量；需要 BM25F 或可調參數（FTS5 的 k1=1.2、b=0.75 是寫死的）；需要跨分片的全域統計。把 Tantivy 寄放在頁中則是最後的選項。Turso 為此必須關閉自動合併、改用手動 `OPTIMIZE INDEX`，而且交易內讀不到自己的寫入 ([Turso：Beyond FTS5](https://turso.tech/blog/beyond-fts5))。ParadeDB 遇到更新密集的負載時，segment 數量爆炸，也失去了 mmap 零拷貝，最後 fork 了 Tantivy ([ParadeDB 區塊儲存](https://paradedb.com/blog/block-storage-part-one))。此外，Tantivy 37 次發布中有 21 次破壞相容 ([lib.rs tantivy](https://lib.rs/crates/tantivy))。

## 自寫引擎可以做、也不必侷限 B-tree，但它以年計、測試與引擎等重

直接回答這個問題：**可以自己寫，也不必侷限 B-tree。**這套設計包括 WAL 加 memtable、不可變的欄式 segment、每個 segment 各自的 ANN 與 BM25 posting 及刪除位元圖、以提交序號（CSN）作為快照，以及背景合併整理。它正是 Lucene、Milvus、Qdrant、turbopuffer 與 Lance MemWAL 共同採用的模式，在伺服器與分散式系統中已被充分驗證。但有兩個事實要先擺上桌。第一，Qsql 選定的索引（IVF 倒排串列與文字倒排 posting）都是適合範圍掃描的結構，上一節的證據顯示它們在 B-tree 鍵範圍裡運作良好，所以**第一階段真正卡住 Qsql 的不是 B-tree**。第二，這套設計的成功案例集中在伺服器與分散式系統，**嵌入式、單檔、跨多表交易的 segment 引擎沒有現成的成功先例**；最接近的 LanceDB OSS 仍是目錄配置、單表提交，它的 LSM 寫入路徑 MemWAL 也還是實驗功能。B-tree 真正的天花板在別處：單一寫入者、列式儲存不利分析、segment 無法一對一對應物件儲存，以及 xBestIndex 的下推限制。這些正是第三階段的觸發條件。

工程量的證據相當一致：

| 專案 | 規模與歷時 | 對 Qsql 的意義 |
|---|---|---|
| DuckDB | 2018 年寫下第一行程式碼，2024 年 6 月才發布 1.0，約六年；儲存格式穩定是主要阻礙 ([DuckDB 1.0](https://duckdb.org/2024/06/03/announcing-duckdb-100.html)) | 檔案格式的相容承諾是嵌入式資料庫最難的部分 |
| Turso Rust 重寫 | 2024 年 12 月宣布 ([Introducing Limbo](https://turso.tech/blog/introducing-limbo-a-complete-rewrite-of-sqlite-in-rust))，2026 年 7 月的 v0.7.0 才拿掉 beta 警告 ([Turso 0.7.0](https://turso.tech/blog/turso-0.7.0))，10 月仍是 v0.8.3 | 有資金、有 DST 與 Antithesis 的團隊也要兩年以上 |
| Qdrant | 75 人以上的團隊 ([Qdrant 關於我們](https://qdrant.tech/about-us))；從 1.13（2025 年 1 月）導入 Gridstore，到宣布在 1.17.x 完全移除 RocksDB，約 13 個月 ([Qdrant v1.17.0](https://github.com/qdrant/qdrant/releases/tag/v1.17.0)) | 光是汰換 KV 層就要一年以上 |
| SQLite | 測試程式碼 92,053.1 KSLOC，約為本體 155.8 KSLOC 的 590 倍，分支與 MC/DC 覆蓋率皆 100% ([SQLite 測試](https://www.sqlite.org/testing.html)) | 可信度來自測試 |
| TigerBeetle | VOPR 模擬器在 1,024 核上全天候執行，時間加速 1000 倍 ([TigerBeetle 安全性](https://docs.tigerbeetle.com/concepts/safety/)) | 決定性模擬需要長期投入算力 |
| Tantivy | 2017 年以單人專案起家，後來需要 Quickwit 這家公司支撐 ([ParadeDB 訪談](https://www.paradedb.com/blog/tantivy-interview)) | 單人維護的引擎難以長期營運 |
| fjall | 單一作者寫了約 4.2 萬行；3.0.0–3.1.5 皆遭撤回 ([fjall 3](https://fjall-rs.github.io/post/fjall-3)；[docs.rs fjall](https://docs.rs/crate/fjall/latest)) | 新格式初期的資料安全風險 |

風險的證據同樣具體。耐久性與平台相關，而且極易出錯。Linux 只回報一次回寫錯誤，**重試 fsync 並不安全，PostgreSQL 因此改成 fsync 一失敗就 PANIC** ([PostgreSQL wiki](https://wiki.postgresql.org/wiki/Fsync_Errors))。USENIX ATC 2020 的研究發現，PostgreSQL、LMDB、LevelDB、SQLite 與 Redis 沒有一個能完全正確處理 fsync 失敗 ([Rebello 等](https://www.usenix.org/conference/atc20/presentation/rebello))。macOS 的 `fsync()` 不會清空硬碟快取，必須用 `F_FULLFSYNC`，而 SQLite 預設不開 ([SQLite PRAGMA](https://www.sqlite.org/pragma.html))。Windows 則要靠 `FlushFileBuffers` 或直寫控制代碼 ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-flushfilebuffers))。CIDR 2022 的研究則建議，可寫入的引擎不要用 mmap ([Crotty 等](https://db.cs.cmu.edu/papers/2022/cidr2022-p13-crotty.pdf))。

查詢層也不是免費的午餐。DataFusion 沒有交易層，每個查詢都要付固定的實體規劃與最佳化成本，小查詢反而比手寫程式慢 ([Polar Signals](https://www.polarsignals.com/blog/posts/2026/07/07/loading-lakes))。以它為底的 GreptimeDB 在「最後一點」查詢上，被 TimescaleDB 快了 8.7 倍 ([Greptime 基準](https://greptime.com/blogs/2025-12-09-greptimedb-vs-timescaledb-benchmark))；DataFusion 本身至今已有約 37 次破壞相容的大版本 ([lib.rs datafusion](https://www.lib.rs/crates/datafusion))。自寫引擎若採用 DataFusion，就必須為主鍵查詢、單列 DML 與簡單 top-k 另建繞過 DataFusion 的快速路徑。segment 內的索引也不宜用 HNSW：Lucene 歷經三代最佳化，到 10.2 版的 HNSW 合併也只快了 1.3–1.7 倍 ([Elastic：加速 HNSW 合併](https://www.elastic.co/search-labs/blog/hnsw-graphs-speed-up-merging))。

綜合起來，自寫引擎要同時滿足四個條件才值得做。第一，在真實工作負載上量到 SQLite 結構上無法滿足的瓶頸，也就是〈落地路線〉一節列出的 T1–T5。第二，團隊能承擔多人、多年、而且測試投入與引擎本身一樣多的工程。第三，第一階段已經把檢索語意與 API 定型，新引擎的範圍可以收窄。第四，Turso 這個更便宜的宿主屆時仍不成熟。

轉向的方法也有證據可循。引擎 v1 必須刻意收窄：單一寫入者加群組提交與 CSN 快照；一個使用者可見的檔案，搭配 WAL 附檔、extent 配置器與兩份帶檢查碼的檔頭，redb 以兩個提交槽和一個「god byte」切換，就是這種設計 ([redb 設計](https://github.com/cberner/redb/blob/master/docs/design.md))；不可變 segment 的位元組與上傳到物件儲存的物件完全相同；每個 segment 各帶 IVF-RaBitQ、BMW posting 與刪除位元圖；memtable 以約一萬筆向量為上限，用精確搜尋服務新鮮資料；fsync 一失敗就停止服務；而且**決定性模擬要在功能之前完成**。

最重要的一步是**讓第一階段的 SQLite 版本當裁判**：同一套 API、同一批查詢，新引擎的結果在精確層必須與 SQLite 後端逐筆一致，在 ANN 層必須達到召回下限。Turso 的模擬器就以差異模式對照 SQLite ([Turso 模擬器說明](https://git.joshthomas.dev/mirrors/limbo/src/branch/main/simulator/README.md))。資料遷移則走帶版本號的邏輯匯出與匯入。DuckDB 自 0.10 起保證向下相容，但 2.0 寫出的檔案舊版讀不了 ([DuckDB 儲存](https://duckdb.org/docs/2.0/internals/storage.html))，可見格式版本策略必須從第一天就寫進規格。

## 檢索元件：IVF-RaBitQ 分三級、選擇率切換、bigram 打底的繁中全文

先把所有元件的決策放在一張表上，再逐項說明依據（交易、檔案配置、測試、分散式與協定在下一節說明）：

| 元件 | 第一階段建議 | 條件式升級 |
|---|---|---|
| ANN 索引 | 每個範圍約 10 萬筆以下精確掃描；超過則用 B-tree 內的 IVF-RaBitQ 加重排 | 兩層中心點、SPFresh 式維護；選配衍生快照 HNSW |
| 量化 | ≥768 維用 1-bit RaBitQ；384 維或 MRL 截短後用 2–4 bit；以 int8/f16 重排 2–5 倍 k | 4–5 bit Extended RaBitQ 免重排 |
| 過濾與權限 | 依選擇率切換；IVF posting 內嵌分區鍵與權限標籤；權限條件在截斷前下推 | 圖索引採 ACORN-1 式兩跳擴展 |
| 全文引擎 | FTS5 加自訂 tokenizer（v2 API） | 自寫 BMW 倒排虛擬表（支援浮點權重、BM25F、全域統計） |
| 繁中處理 | NFKC 寬度折疊、小寫、OpenCC 字元折疊；漢字 unigram＋bigram；拉丁字串用 UAX#29；地區詞彙以同位 token 擴充 | jieba-rs（dict.txt.big 加使用者詞典）詞欄位；CKIP 只做離線評測 |
| 融合 | 內建 RRF（k=60、每通道 100–200 個候選）；各通道分數可在 SQL 中取用 | 累積 40–100 筆標註後改用正規化凸組合（α≈0.6–0.8，偏向向量） |
| Rerank | 提供選配掛點，CPU 裝置預設關閉 | bge-reranker-v2-m3；伺服器端用 Qwen3-Reranker-4B |
| Embedding | 模型可抽換；需要稀疏通道選 bge-m3，重視稠密品質選 Qwen3-Embedding-0.6B | 評測 harrier-oss-v1-0.6b、EmbeddingGemma-300M；避開 jina v3/v4 |
| 交易 | WAL 單一寫入者；embedding 與訓練在交易外完成；以短交易批次寫入 | 自寫引擎：CSN 加群組提交，之後才加快照隔離的樂觀多寫入者 |
| 檔案配置 | 單檔加 `-wal`/`-shm`；提供 VACUUM INTO 與線上備份 | 本機單檔 extent，遠端存不可變物件 |
| 測試 | 檢索 oracle、差異測試、模糊測試、故障注入 VFS | 決定性模擬先行，加上 Antithesis 級系統測試 |
| 分散式 | Litestream 備份與 PITR；每租戶一個資料庫 | 唯讀副本 → Raft HA → 物件儲存分層 → 分片（DFS 式全域 BM25 加協調節點 RRF） |
| 協定 | 原生 HTTP（JSON 加 Arrow IPC）加 MCP | pgwire（BI 與工具相容） |

### ANN 與量化依每個檢索範圍的規模分三級

在記憶體有限、持續寫入、資料放在磁碟上的條件下，2025–2026 年的證據一致偏向「分區式索引加 RaBitQ 家族量化碼，再做重排」，而不是 HNSW。Elastic 用同一套資料（100 萬筆 E5-small、1-bit BBQ、召回約 0.89）在 Docker 中限制記憶體做對照：**記憶體上限 150 MB 時，IVF 式的 DiskBBQ 查詢 12.13 ms，HNSW-BBQ 要 289.7 ms；101 MB 時，HNSW 根本跑不出結果** ([Elastic 低記憶體基準](https://www.elastic.co/search-labs/blog/elasticsearch-latency-low-memory-diskbbq-hnswbbq-benchmark))。DiskBBQ 建索引比 HNSW-BBQ 快約 10 倍；但 Elastic 也承認它在 99% 以上召回與最低延遲的區間不如 HNSW，建議用在可接受 95% 以下召回的場景 ([DiskBBQ 介紹](https://www.elastic.co/search-labs/blog/diskbbq-elasticsearch-introduction))。Weaviate 的 SPFresh 式索引 HFresh 處理 100 萬筆只用 239 MB 堆積記憶體，未壓縮的 HNSW 則要 6.67 GB ([Weaviate HFresh](https://weaviate.io/blog/hfresh))。這兩家都同時提供 HNSW 與 IVF，沒有貶低 HNSW 的動機。

圖索引在交易型資料庫裡還有維護問題。hnswlib 在反覆刪改後，有 3–4% 的點變得不可達，召回下降約 3% ([HNSW 即時更新研究](https://arxiv.org/html/2407.07871v2))。Oracle 與 SQL Server 都把圖索引移出同步提交路徑：Oracle 在查詢時合併私有與共享日誌 ([Oracle 26ai](https://docs.oracle.com/en/database/oracle/oracle-database/26/vecse/transaction-support-hnsw-indexes.html))，SQL Server 改為非同步的背景維護 ([SQL Server CREATE VECTOR INDEX](https://learn.microsoft.com/en-us/sql/t-sql/statements/create-vector-index-transact-sql))。RAG 管線通常會在 ANN 之後重排，很少需要超過 95% 的 ANN 召回，所以 IVF 在高召回區間的劣勢可以吸收。分級的關鍵是以「每個檢索範圍」（租戶、語料或過濾後的子集）計算規模，而不是以整個資料庫計算：

| 每個檢索範圍的向量數 | 預設 | 選配 | 過濾時的行為 |
|---|---|---|---|
| 約 10 萬筆以下 | 不建 ANN 索引，以 SIMD 精確掃描 f16/int8 向量（或 1-bit 加重排） | 預先建好 IVF，跨過門檻時線上切換 | 一律對過濾後的 rowid 集合精確搜尋，召回 100%，交易語意自然正確 |
| 約 10 萬–200 萬筆 | B-tree 鍵範圍內的 IVF-RaBitQ；nlist 約為列數除以 1000，或取 1k–4k；≥768 維用 1-bit，384 維用 2–4 bit；以 int8/f16 副本重排 2–5 倍 k | 延遲敏感、讀多寫少、需要 ≥98% 召回時，以「衍生快照、精確掃描的增量、刪除集合」的組合提供 HNSW 或 Vamana | 先估計符合的列數；低於門檻（起點 1–5 萬筆）走精確搜尋，否則在 IVF 內嵌過濾並逐步擴大 nprobe，超過造訪上限就退回精確搜尋 |
| 約 200 萬–1,000 萬筆 | 兩層中心點（DiskBBQ 式）、選配 SOAR 式的溢出指派，並以背景交易執行 SPFresh/HFresh 式的分裂、合併與重新指派；考慮用 4–5 bit Extended RaBitQ 省下重排的 I/O | 只有在需要 ≥98–99% 召回、且能接受 1.5–4 倍磁碟空間時，才用磁碟圖索引 | 同上；以租戶或語料分區鍵叢集 posting，限定範圍的查詢只碰自己的鍵範圍 |
| 單一範圍超過約 1,000 萬筆 | 視為觸發條件 T2，評估自寫 segment 引擎或在 server 端分片 | — | 精確搜尋只用於預先過濾後的子集 |

精確掃描的門檻來自實測。sqlite-vec 在磁碟上掃描 10 萬筆 1536 維浮點向量約 105 ms，1024 維以下都低於 75 ms，3072 維二值碼只要 11 ms；但 100 萬筆 3072 維浮點向量要 8.52 秒 ([sqlite-vec v0.1.0](https://alexgarcia.xyz/blog/2024/sqlite-vec-stable-release/index.html))。Weaviate 預設在 1 萬筆時從 flat 切換到 HNSW ([Weaviate 向量索引設定](https://docs.weaviate.io/weaviate/config-refs/indexing/vector-index))。Qsql 作為想避免索引維護的嵌入式資料庫，把門檻放在 5–10 萬筆比較划算。nlist 的經驗法則採自 pgvector ([pgvector](https://github.com/pgvector/pgvector))。磁碟圖索引的代價也有數據：LM-DiskANN 在 SIFT1M 上的磁碟占用約為 Vamana 的 3.8 倍 ([LM-DiskANN](https://par.nsf.gov/servlets/purl/10539353))。

量化方面，RaBitQ（SIGMOD 2024）以具有理論誤差界的 D 位元碼取代 PQ ([RaBitQ](https://arxiv.org/abs/2405.12497))。**Extended RaBitQ 在 4、5、7 位元時，不重排就能分別達到 90%、95%、99% 以上的召回** ([Extended RaBitQ](https://arxiv.org/abs/2409.09913))；Elasticsearch、Milvus、LanceDB、VectorChord、Weaviate 等都已採用相關技術 ([RaBitQ-Library](https://github.com/VectorDB-NTU/RaBitQ-Library))。1-bit 碼對維度與模型都很敏感。BBQ 在 384 維的 E5-small 上只有 74% 召回，在 1024 維的 Cohere 上以 3 倍過量取樣就超過 90% ([Elastic BBQ](https://www.elastic.co/search-labs/blog/better-binary-quantization-lucene-elasticsearch))；二值量化在 mxbai 上保留 92.5% 的品質，在 e5-base-v2 上只剩 74.77% ([Hugging Face 量化](https://huggingface.co/blog/embedding-quantization))。因此 1-bit 只用於 768–1536 維，而且一律重排 2–5 倍 k；384 維、或以 MRL 截短到 256–512 維的向量，改用 2–4 位元。vec1 手冊建議神經網路 embedding 用 OPQ 而非 BQ，卻沒有公布 BQ 的結果 ([vec1 使用手冊](https://sqlite.org/vec1doc.html))，所以 RaBitQ 與 OPQ 在 Qsql 自己的繁中 embedding 上孰優孰劣，是必須自測的項目。RaBitQ 除了 IVF 中心點之外不需要訓練，比需要碼簿的 PQ 更適合持續追加的資料。

IVF 的生命週期是這樣的：範圍還小時不建索引；跨過門檻時，在交易外以樣本訓練中心點，vec1 用 10 萬筆樣本訓練只花 1–26 秒 ([vec1 基準](https://sqlite.org/vec1bench.html))；之後的新向量直接指派到最近的中心點，再以 SPFresh 的 LIRE 協定在背景短交易中分裂、合併 bucket 並重新指派邊界向量 ([SPFresh](https://arxiv.org/abs/2410.14452))；大量重新 embedding 之後則整體重建，這也是 SQL Server 的官方建議 ([SQL Server CREATE VECTOR INDEX](https://learn.microsoft.com/en-us/sql/t-sql/statements/create-vector-index-transact-sql))。所有指派都必須是決定性的：固定亂數種子，不從隨機挑選的列開始搜尋。日後以敘述為單位的複寫與決定性模擬測試，都依賴這一點。

### 過濾與權限：選擇率切換是共識，權限必須在截斷前下推

只對固定的候選集做後過濾，在選擇率低時必然失敗。pgvector 文件指出，符合比例 10%、`ef_search` 為 40 時，最後只會剩約 4 列 ([pgvector](https://github.com/pgvector/pgvector))。成熟的系統都改成依選擇率切換。Lucene 在過濾成本小於 k 時直接精確搜尋，kNN 造訪過多節點仍未完成時也退回精確搜尋 ([Lucene KnnByteVectorQuery](https://lucene.apache.org/core/9_6_0/core/org/apache/lucene/search/KnnByteVectorQuery.html))；Weaviate 預設在符合數低於 40,000 時暴力搜尋 ([Weaviate 向量索引設定](https://docs.weaviate.io/weaviate/config-refs/indexing/vector-index))；Qdrant 以約 10,000 KB 的向量資料量為門檻 ([Qdrant 過濾](https://qdrant.tech/articles/vector-search-filtering/))。

選擇率低時，IVF 比圖索引穩健。2025 年一項涵蓋 10 種演算法的實驗研究發現，**Faiss-HNSW 與 ACORN 在 0.1% 選擇率下表現吃力，Faiss-IVFPQ 則在所有資料集上都能處理 0.1% 的選擇率** ([屬性過濾實驗研究](https://arxiv.org/html/2508.16263v2))。NeurIPS'23 Big-ANN 過濾賽道的冠軍 ParlayANN 為每個標籤建倒排結構、對罕見標籤直接循序掃描，跑出 37,902 QPS，是基準的 11 倍以上 ([Big-ANN'23 報告](https://arxiv.org/html/2409.17424v1))。

因此 Qsql 的規劃器應以成本為基礎運作。它先用 B-tree、FTS 或位元圖的統計估計符合條件的列數；數量低於精確門檻（起點 1–5 萬筆，依維度與碼長調整）時，直接對符合的 rowid 精確計算；否則掃描 IVF，在每個 posting 項目上檢查與量化碼存在一起的分區鍵與權限標籤，並逐步擴大 nprobe 直到湊滿 k 筆；掃描另設造訪上限，超過就退回精確路徑。分區鍵（租戶、語料）是把低選擇率的全域查詢轉成小範圍查詢最便宜的方法，但要避免切得過細。sqlite-vec 的經驗是，每個分區值至少要有數百筆向量 ([sqlite-vec metadata 發布](https://alexgarcia.xyz/blog/2024/sqlite-vec-metadata-release/index.html))。

SQLite 沒有列層級安全性，權限模型必須由 Qsql 自己定義。租戶用分區鍵區隔，或乾脆每個租戶一個檔案。文件層級的權限用小型群組位元圖，內嵌在 posting 項目中；vec1 的中繼資料欄位正是為約 8 位元組的小值而最佳化 ([vec1 使用手冊](https://sqlite.org/vec1doc.html))。複雜的列述詞則走精確路徑。**唯一不可妥協的不變式是：任何通道（向量或 BM25）都不得在套用權限條件之前截斷 top-k。**改寫層遇到無法下推權限條件的計畫時，必須拒絕或改走精確路徑。影子表也要以 xShadowName 搭配 DEFENSIVE 設定設為唯讀 ([SQLite 虛擬表文件](https://sqlite.org/vtab.html))，避免應用程式的 SQL 直接讀到其他租戶的原始向量。日後若加入選配的圖索引，就採用 ACORN-1 式的兩跳擴展：它保留原本的 HNSW 建構方式，只在搜尋時擴展鄰居 ([ACORN](https://arxiv.org/abs/2403.04871))。

### 全文與繁中：FTS5 自訂 tokenizer 起步，bigram 打底、jieba 加值

FTS5 的索引存放在同一檔案的影子表中，每筆提交寫入一棵新的 segment b-tree，之後再增量合併。自 3.47.0 起，FTS5 提供可感知 locale 的 `fts5_tokenizer_v2` 自訂 tokenizer API，`FTS5_TOKEN_COLOCATED` 則能在同一位置索引同義詞 ([FTS5 文件](https://sqlite.org/fts5.html)；[SQLite 版本紀錄](https://sqlite.org/changes.html))。這讓繁中處理完全可以在不 fork 的前提下實作。內建的 trigram 不能當中文的主索引：**FTS5 明文規定，少於 3 個字元的子字串不會比對到任何列** ([FTS5 文件](https://sqlite.org/fts5.html))。中文有大量兩字詞，「資料」「銀行」這類查詢永遠比對不到。LanceDB 的 ngram 預設最小長度也是 3，有同樣的陷阱 ([LanceDB 全文檢索](https://docs.lancedb.com/search/full-text-search))。

斷詞器的證據指向「以不依賴字典的方法為主，字典為輔」。在中研院平衡語料庫上，**CkipTagger 的斷詞 F1 為 97.33%，Jieba 繁中版只有 89.80%** ([CkipTagger](https://github.com/ckiplab/ckiptagger))。但 CKIP 的程式與模型都是 GPL-3.0，並依賴 TensorFlow 與約 2 GB 的模型資料，放進寬鬆授權的引擎並不可行，只適合用於離線評測或協助整理詞典。可嵌入的選項是 MIT 授權的 jieba-rs ([jieba-rs](https://github.com/messense/jieba-rs))，搭配官方標示繁體支援較好的 `dict.txt.big` ([jieba](https://github.com/fxsjy/jieba))。

資訊檢索的經典研究則顯示，斷詞精確度不必追求極致。在 TREC 中文語料上，**以詞為索引的平均精確率為 0.502，bigram 為 0.494，幾乎相同；但 bigram 索引 285 MB、詞索引 117 MB，查詢時間是 188 秒對 57 秒** ([Vines & Zobel](https://people.eng.unimelb.edu.au/jzobel/fulltext/iral99.pdf))。斷詞精確率超過約 70% 之後，檢索效果並不會跟著單調提升 ([Peng 等，COLING 2002](https://aclanthology.org/C02-1148/))。因此預設欄位對漢字採用重疊的 unigram 加 bigram：不需要字典，對台灣新詞與人名、地名都穩健，也與字形無關。另外以 jieba-rs 的搜尋模式產生一個選配的詞欄位，用來提升精確度並縮小 posting。要注意的是，bigram 要靠片語比對才能做到「兩字以上的精確子字串」，這需要位置資訊，必須用 `detail=full`。FTS5 實測同一份語料在 `full`、`column`、`none` 下的索引分別是 743、340、134 MiB ([FTS5 文件](https://sqlite.org/fts5.html))，詞欄位可以考慮用較省空間的模式。

正規化在索引端與查詢端都要做。第一步是用 NFKC 做**寬度折疊**，把「ＡＩ」「２０２６」統一成 ASCII，這正是 Elasticsearch `cjk_width` 所做的 NFKC 子集 ([Elastic cjk_width](https://www.elastic.co/guide/en/elasticsearch/reference/current/analysis-cjk-width-tokenfilter.html))；接著小寫化，再用 OpenCC 做字元層級的**繁簡折疊**。折疊方向建議朝簡體（`t2s`/`tw2s`），因為簡轉繁是一對多（例如「文丑」可能對應「文丑」或「文醜」），朝多對一的方向折疊比較安全，原文則另外保存供顯示使用。數據庫與資料庫、連接池與連線池這類**地區用語**差異是詞彙問題而非字形問題，要用 OpenCC 的 `s2twp`/`tw2sp` 片語表產生同位 token ([OpenCC](https://github.com/BYVoid/OpenCC))。拉丁字母與數字則以 Unicode 斷詞規則（UAX#29）切分、小寫化並保持識別碼完整，這與 `cjk_bigram` 讓非 CJK 輸入原樣通過的做法一致 ([Elastic cjk_bigram](https://www.elastic.co/guide/en/elasticsearch/reference/current/analysis-cjk-bigram-tokenfilter.html))。

期望也要校準。在 MIRACL 中文集上，**BM25 的 nDCG@10 只有 0.180，mDPR 稠密檢索則是 0.512** ([MIRACL](https://arxiv.org/abs/2210.09984))。中文 RAG 的主力是稠密向量，BM25 的價值在識別碼、產品型號、法條編號與專有名詞。Anthropic 的實驗顯示，在情境化 embedding 之上再加情境化 BM25，前 20 筆的失敗率仍從 3.7% 降到 2.9% ([Anthropic Contextual Retrieval](https://www.anthropic.com/news/contextual-retrieval))。

學習式稀疏向量是值得預留的升級。BGE-M3 的稀疏輸出在 MIRACL 中文上得 36.1，BM25 為 17.5；在長文件的 MLDR 中文上得 40.5，BM25 為 34.6；稠密加稀疏更達到 42.0，遠高於純稠密的 26.0 ([BGE-M3 論文](https://arxiv.org/abs/2402.03216))。FTS5 無法儲存浮點權重，這正是第二階段自寫倒排索引最強的理由。屆時可參考 TigerData 的 pg_textsearch 1.0：memtable 溢寫為不可變的 L0 segment，每層 8 個 segment 分層合併，每 128 份文件組成一個 block-max WAND 區塊，並採差值編碼加位元打包。在競爭對手自行執行的測試中，它的加權 p50 延遲為 40.6 ms，以 Tantivy 為底的 ParadeDB 為 94.4 ms；16 個並行用戶端時是 198.7 對 22.8 TPS。不過 1.0 版沒有片語查詢 ([TigerData pg_textsearch](https://www.tigerdata.com/blog/pg-textsearch-bm25-full-text-search-postgres))。

### 融合、rerank 與 embedding：RRF 零設定起步，四十筆標註後換加權

融合的證據相當一致。Bruch 等人在 ACM TOIS 發表的分析中，**正規化後的凸組合（TM2C2）在所有資料集上都勝過 RRF；RRF 的效果會隨參數 k「劇烈擺盪」，調好的 k 也無法移轉到別的資料集；凸組合的權重 α 只需不到 5% 的訓練資料就會收斂** ([Bruch 等](https://arxiv.org/abs/2210.11934))。Elastic 的 BEIR 實驗也發現，約 40 筆標註查詢就足以讓調校過的線性組合勝過 RRF；但 RRF 不需調校，就比單用 BM25 好 18% ([Elastic 混合檢索](https://www.elastic.co/search-labs/blog/improving-information-retrieval-elastic-stack-hybrid))。

所以 Qsql 應內建 RRF（k 預設 60，每個通道取 100–200 個候選）作為不需標註的預設，同時提供凸組合。凸組合中，餘弦相似度用理論上下界正規化，BM25 用候選集的 min-max 正規化，中文預設 α≈0.7、偏向稠密向量。另外附一個用 40–100 筆標註自動調整 α 的評估工具，並讓每個通道的原始分數能在 SQL 中取用，方便使用者自行設計融合。融合以表值函式提供，回傳 rowid、各通道分數與融合後的分數。

Rerank 是 Anthropic 研究中效果最大的單一槓桿：在混合檢索之上加入 Cohere 重排，失敗率從 2.9% 降到 1.9%，相對基準總共降低 67% ([Anthropic Contextual Retrieval](https://www.anthropic.com/news/contextual-retrieval))。在中文上，大型重排器的效益最明顯。以 Qwen3-Embedding-0.6B 取前 100 筆為基準（CMTEB-R 71.02），Qwen3-Reranker-4B 提升到 75.94，0.6B 版只到 71.31；bge-reranker-v2-m3 在 MMTEB-R 上甚至低於基準（58.36 對 64.64，此為 Qwen 提供的廠商數據）([Qwen3-Reranker](https://huggingface.co/Qwen/Qwen3-Reranker-0.6B))。不過在獨立的繁中測試裡，bge-reranker-v2-m3 僅次於 Voyage 的 API 重排器，只是 top-100 重排需要 GPU ([ihower 重排評測](https://ihower.tw/blog/archives/12227))。Qsql 應把 rerank 做成選配掛點：對融合後的前 50–150 筆重排，回傳 10–20 筆。CPU 邊緣裝置預設關閉，或縮小候選數；伺服器端可用 Qwen3-Reranker-4B。

Contextual Retrieval 屬於匯入流程：由 LLM 為每個 chunk 產生 50–100 token 的情境說明，與 chunk 一起做 embedding 並建 BM25 索引。搭配提示快取，一次性成本約每百萬文件 token 1.02 美元 ([Anthropic Contextual Retrieval](https://www.anthropic.com/news/contextual-retrieval))。引擎只需要允許「被索引的文字」與「儲存的文字」不同，例如以 generated column 實作。

Embedding 模型應可抽換（本機 ONNX/GGUF 推論或外部 API），但要提供經過評測的預設。**bge-m3** 為 MIT 授權、1024 維、8K context，一次推論就同時產出稠密、稀疏與多向量表示 ([bge-m3](https://huggingface.co/BAAI/bge-m3))，在 MKQA 繁中（zh_tw）查詢上的 Recall@100 為 73.5，高於 OpenAI text-embedding-3-large 的 69.7 ([BGE-M3 論文](https://arxiv.org/abs/2402.03216))。**Qwen3-Embedding-0.6B** 為 Apache-2.0 授權、32K context，支援 MRL 截短到 32–1024 維，MMTEB 檢索 64.64、C-MTEB 檢索 71.03，都高於 bge-m3 的 MMTEB 檢索 54.60 ([Qwen3-Embedding](https://huggingface.co/Qwen/Qwen3-Embedding-0.6B))。2026 年 4 月開源、MIT 授權的 harrier-oss-v1-0.6b 自報 MTEB v2 為 69.0，但沒有中文分數 ([harrier-oss-v1](https://huggingface.co/microsoft/harrier-oss-v1-270m))；EmbeddingGemma-300M 適合記憶體有限的裝置，但受 Gemma 使用條款約束 ([EmbeddingGemma](https://ai.google.dev/gemma/docs/embeddinggemma/model_card))；jina-embeddings-v3 為 CC BY-NC、v4 為 Qwen Research License ([jina-embeddings-v4](https://huggingface.co/jinaai/jina-embeddings-v4))，不應作為可商用資料庫的預設。選擇規則是：需要稀疏通道時用 bge-m3，追求稠密品質與儲存彈性時用 Qwen3-Embedding-0.6B。目前唯一找到的繁中 embedding 評測（以 DRCD 為基礎）已接近飽和 ([ihower embedding 評測](https://ihower.tw/blog/archives/12167))，因此預設模型要在 Qsql 自己的繁中評測集上決定。模型選擇也會反過來影響量化：用 MRL 截短維度後，就要改用多位元碼。

## 系統元件：單一寫入者、單檔、測試先行，分散式從日誌複寫往上爬

### 交易與 MVCC：先單一寫入者，多寫入者要等證據

第一階段直接沿用 SQLite 的模型。**SQLite 以實際序列化寫入的方式實作可序列化交易，WAL 模式下的讀取者則享有快照隔離**；讀取交易若在別人提交之後才試圖寫入，會得到 `SQLITE_BUSY_SNAPSHOT`，以 `BEGIN IMMEDIATE` 開始交易就能避免 ([SQLite 隔離](https://www.sqlite.org/isolation.html))。Qsql 的匯入 API 應固定為以下流程：在交易外算好 embedding，以 `BEGIN IMMEDIATE` 開始交易，批次寫入文件、chunk、全文與向量，然後提交。還沒有 embedding 的 chunk 一律只出現在全文通道，取得 embedding 後再用短交易補上。

有兩個 SQLite 特有的陷阱要處理。第一，讀取者不斷重疊時，**WAL 檔會無上限地成長** ([SQLite WAL](https://www.sqlite.org/wal.html))，而長時間持有讀取交易的 AI agent 正是這種情境，所以必須為快照設定存活時間上限並加以監控。第二，WAL 模式下的 `synchronous=NORMAL` 雖然能維持一致，但斷電時可能遺失最後幾筆已提交的交易；macOS 上的 `fullfsync` 也預設關閉 ([SQLite PRAGMA](https://www.sqlite.org/pragma.html))。因此 Qsql 應提供明確的耐久性設定檔，「FULL」等級在 macOS 上要開啟 `F_FULLFSYNC`。

自寫引擎階段的交易設計也有清楚的順序。先做 RocksDB 式的提交序號（CSN）快照、單一寫入者與群組提交：寫入可序列化，讀取為快照隔離，不需要任何驗證邏輯。多寫入者的效益其實有限。Turso 的 Hekaton 式 MVCC 只有在每筆交易內含 1 ms 運算、8 個執行緒時，才達到 SQLite 的約 4 倍；沒有運算時只多 16%，而且當時 MVCC 模式還不支援 `CREATE INDEX` ([Turso 並行寫入](https://turso.tech/blog/beyond-the-single-writer-limitation-with-tursos-concurrent-writes))。只要 embedding 在交易外計算，單一寫入者加上批次寫入就涵蓋了大多數 RAG 匯入情境。

日後若要加入多寫入者，應採列層級、「先提交者勝」的樂觀並行控制，提供快照隔離，並沿用 DuckDB 的規則讓追加寫入永不衝突 ([DuckDB 並行](https://duckdb.org/docs/2.0/connect/concurrency.html))。可序列化需要驗證讀取集或述詞，但「依相似度取 top-k」或 BM25 這類述詞並沒有良好的定義。因此改為提供類似 RocksDB `GetForUpdate()` 的明確鎖定 API（在 RocksDB 中，這是建立讀寫衝突的唯一方法 ([RocksDB 交易](https://github.com/facebook/rocksdb/wiki/Transactions))），並在文件中說明寫入偏斜（write skew）的風險。MVCC 由並行控制協定、版本儲存、垃圾回收與索引管理四個互相牽動的決策構成 ([Wu 等，PVLDB 2017](https://www.vldb.org/pvldb/vol10/p781-Wu.pdf))，這也是它應該放到後期的原因。

### 單檔還是目錄：本機單檔、遠端不可變物件

第一階段的檔案就是 SQLite 的單一檔案加上 `-wal`/`-shm` 附檔。WAL 檔是資料庫持久狀態的一部分，複製或搬移時必須一起帶走，而且 WAL 不能用在網路檔案系統上 ([SQLite WAL](https://sqlite.org/wal.html))。單檔引擎普遍不擅長回收空間：SQLite 的 `VACUUM` 最多需要原檔兩倍大小的空閒空間 ([SQLite VACUUM](https://www.sqlite.org/lang_vacuum.html))，DuckDB 2.0 至今仍建議以 `COPY FROM DATABASE` 重建一份副本來壓縮 ([DuckDB 回收空間](https://duckdb.org/docs/2.0/operations_manual/footprint_of_duckdb/reclaiming_space.html))。因此 Qsql 從第一天就要提供 `VACUUM INTO` 與線上備份 API。

自寫引擎階段建議採用「本機單檔、遠端不可變物件」的混合配置。使用者看到的是一個 `.qsql` 檔，內部以 extent 存放不可變 segment，兩份帶檢查碼的檔頭指向當前的 manifest；上傳到物件儲存的 segment 與檔內 extent 是同一份位元組。物件儲存端以 S3 的 `If-None-Match`／`If-Match` 條件寫入，對 manifest 做比較並交換 ([AWS S3 條件寫入](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html))，加上單一寫入者的 epoch 隔離令牌。模糊的結果一律視為「可能已提交」，清理前要重新讀取確認，這是 Lance PR #7722 留下的教訓。目錄式配置只有在雲端層成為主體時才值得採用，因為它會破壞「複製一個檔案就好」的使用體驗。

### 測試：第一階段測檢索語意，自寫引擎先建決定性模擬

站在 SQLite 上的最大好處，是儲存層的可信度已經建立起來：測試程式碼是本體的約 590 倍、MC/DC 覆蓋率 100%，還有會隨機重排並毀損未同步寫入的當機測試 VFS ([SQLite 測試](https://www.sqlite.org/testing.html))。Qsql 可以把測試預算集中在自己的那一層，具體分為五類。第一是**檢索 oracle**：以精確 kNN 為準為每個測試設定召回下限，以參考 BM25 實作驗證分數在不同 segment 配置之間、以及合併前後都一致，並驗證 RRF 的結果不受重新切分影響。第二是**差異測試**：改寫後的混合查詢，必須與同一個資料庫上「全表暴力排序」的原始 SQL 在精確層逐筆一致；Qsql 的 IVF 與 vec1 相互對照；以 sqllogictest-rs 執行 SQL 回歸測試 ([sqllogictest-rs](https://github.com/risinglightdb/sqllogictest-rs))，並加入 NoREC 等變形 oracle，NoREC 曾在五個月內找到 159 個未知錯誤 ([NoREC](https://arxiv.org/pdf/2007.08292.pdf))。第三是**模糊測試**：tokenizer、改寫層、虛擬表參數與毀損的影子表都不得導致 panic，並透過 xIntegrity 讓 `PRAGMA integrity_check` 涵蓋虛擬表的內容 ([SQLite 版本紀錄](https://sqlite.org/changes.html))。第四是**故障注入**：仿照 SQLite 以 VFS 丟棄、重排未同步的寫入並在第 N 次 I/O 注入錯誤，再加上 DuckDB 用過的隨機 SIGKILL 與會丟棄未同步寫入的 LazyFS ([DuckDB 交易部落格](https://duckdb.org/2024/10/30/analytics-optimized-concurrent-transactions.html))，驗證任何當機之後資料列、全文索引與向量索引都完全等價。第五是**權限屬性測試**：隨機產生 ACL 與查詢，斷言零外洩且 top-k 完整。

進入自寫引擎階段時，測試架構要整個升級。所有檔案、時鐘、亂數與執行緒都要經過可替換的介面，讓核心能在單執行緒的決定性模式下執行。模擬檔案系統要能重現：遺失或重排的未同步寫入、撕裂的磁區寫入、fsync 回傳 `EIO`、`ENOSPC`，以及目錄未同步造成的目錄項遺失。這些做法的成效有據可查：S2 以 Tokio 暫停時鐘加 turmoil 做決定性模擬，找到 17 個重大錯誤 ([S2 DST](https://s2.dev/blog/dst))；Turso 的合作夥伴用 AI 形式化驗證工具，在「幾分鐘內」找到 WAL 提交路徑中的 fsync 錯誤，而 DST 估計要花數小時 ([Turso 可靠性](https://turso.tech/blog/the-final-boss-of-reliability))；AWS 用 shuttle 驗證 S3 的儲存節點 ShardStore ([AWS 儲存部落格](https://aws.amazon.com/blogs/storage/how-automated-reasoning-helps-us-innovate-at-s3-scale))；etcd 維護者則以 Antithesis 找到一個既有測試漏掉、影響所有穩定版本的 watch 錯誤 ([etcd 部落格](https://etcd.io/blog/2025/autonomus_testing_with_antithesis/))。

### 分散式：先日誌複寫與每租戶一庫，分片放最後

維持 SQLite 檔案格式，第一階段就能借用兩類現成的複寫工具。第一類是實體（頁或 WAL）複寫器，例如 Litestream、LiteFS、dqlite。它們複製的是頁面，不在乎擴充，也不在乎敘述是否具決定性，會把 Qsql 的影子表逐位元組帶過去；副本只在查詢時才需要載入 Qsql。Litestream v0.5 改用以交易為單位的 LTX 格式，提供 30 秒、5 分鐘、1 小時三層壓縮與時間點還原 ([Litestream v0.5](https://fly.io/blog/litestream-v050-is-here/))，最新版 v0.5.17 於 2026-08-31 發布 ([Litestream 版本](https://github.com/benbjohnson/litestream/releases))。LiteFS 是非同步複寫，仍標示為 beta ([LiteFS 運作方式](https://docs.fly.io/litefs/how-it-works))。

第二類是邏輯複寫器，要求比較多。rqlite 以 Raft 做敘述層級的複寫，要求每個節點載入完全相同的擴充設定 ([rqlite 擴充](https://rqlite.io/docs/guides/extensions/))；它不會改寫出現在觸發器、generated column 等處的非決定性函式 ([rqlite 非決定性函式](https://rqlite.io/docs/api/non-deterministic/))；而且因為每筆 Raft 日誌都要 fsync，未批次時每秒只能處理 10 到數百筆寫入 ([rqlite 效能](https://rqlite.io/docs/guides/performance))。dqlite 則把交易的 WAL 頁編進 Raft 日誌，授權為修改版的 LGPLv3 ([dqlite 複寫](https://canonical.com/dqlite/docs/explanation/replication))。Rust 的 Raft 函式庫也還不成熟：openraft 最新版是 0.10.0-alpha.37（2026-10-10），API 尚未穩定 ([openraft](https://lib.rs/crates/openraft))；raft-rs 自 2023 年之後就沒有新版 ([raft-rs](https://github.com/tikv/raft-rs/releases))。

因此分散式路線是一道梯子。第一階用 Litestream 做備份與時間點還原，第二階提供延遲有上限的唯讀副本。第三階的 server 模式採每租戶一個資料庫：Turso 已把「無限資料庫、每租戶一個或多個」當成產品主軸 ([Turso 多租戶](https://turso.tech/multi-tenancy))，turbopuffer 也是每個命名空間對應一個物件儲存前綴 ([turbopuffer 架構](https://turbopuffer.com/docs/architecture))；這對 Qsql 還有額外的好處，大多數租戶會停在精確掃描或小型 IVF 那一級。第四階的高可用以批次化的 Raft 複寫同一份日誌；Turso 正從頁層級複寫轉向邏輯 CDC 同步，並宣稱頻寬與延遲都顯著降低 ([Turso Python SDK](https://docs.turso.tech/sdk/python/reference.md))，這提示 Qsql 長期應複寫依 CSN 排序的邏輯日誌，而不是頁面。物件儲存分層的經濟性很誘人，turbopuffer 估計 S3 每 GB 每月 0.02 美元、加 SSD 快取 0.07 美元，三副本 SSD 則是 0.60 美元、記憶體加 SSD 是 3.60 美元 ([turbopuffer 部落格](https://turbopuffer.com/blog/turbopuffer))；但寫入延遲在 50–100 ms 以上 ([SlateDB 介紹](https://slatedb.io/docs/get-started/introduction/))，適合 server 層，不適合嵌入式的提交路徑。分片放在最後一階，而且只在單節點加每租戶的上限真的被打到時才做。

分片時，各分片若用各自的詞頻統計，BM25 分數會偏斜；Elasticsearch 用 `dfs_query_then_fetch` 先蒐集分散的詞頻，得到與單一分片相同的分數 ([Elastic BM25 與分片](https://www.elastic.co/es/blog/practical-bm25-part-1-how-shards-affect-relevance-scoring-in-elasticsearch))。RRF 則由協調節點融合各分片、每個檢索器的前 `rank_window_size` 筆，視窗越大越準，但也越慢 ([Elastic RRF](https://www.elastic.co/docs/reference/elasticsearch/rest-apis/reciprocal-rank-fusion))。同樣的全域統計問題，在單機的多個 segment 之間就已存在，所以統計的彙整邏輯應該一次設計好，讓單機與分片共用。另外要記住，上述 SQLite 工具都不提供 PostgreSQL 或 MongoDB 式的分片。這部分無論底層選什麼都得自己做，所以不構成提早自寫引擎的理由。

### Server 協定：原生 HTTP/Arrow 與 MCP 為主，pgwire 為輔

DuckDB 在 2026 年推出的 Quack 協定是最接近的先例。它選擇 HTTP，以便利用既有的代理、負載平衡與驗證基礎設施，並以實測說明理由：**讀取 1,000 萬列時，Quack 花 0.89 秒，Arrow Flight 花 2.90 秒，PostgreSQL 協定花 25.64 秒** ([DuckDB Quack](https://duckdb.org/2026/05/12/quack-remote-protocol.html))。Qsql 的主要介面應是原生 HTTP API：小請求用 JSON，大量資料用 Arrow IPC，混合檢索是一級端點，直接接受查詢文字、向量、過濾條件、融合參數與 `rank_window_size`。MCP 伺服器則是原生 API 上的一層薄殼，提供 schema 探索、唯讀 SQL 與混合檢索工具，並逐一設定各工具的權限。這與 Google 的 MCP Toolbox for Databases ([Analytics Vidhya](https://www.analyticsvidhya.com/blog/2026/01/mcptoolbox-for-databases/)) 以及 DuckDB 的 duckdb_mcp 擴充 ([duckdb_mcp](https://www.duckdb.org/community_extensions/extensions/duckdb_mcp)) 走的是同一方向。

pgwire 的傳輸層很便宜，Rust 已有 pgwire 0.40.5 ([pgwire](https://docs.rs/crate/pgwire/latest))，真正的成本在中繼資料與語意相容。GreptimeDB 的 CTO 指出，工具依賴 `pg_catalog` 的程度遠高於協定本身，DataGrip 一啟動就會送出非常複雜的 `pg_catalog` 查詢；延伸查詢還需要在不執行敘述的情況下推斷參數型別，而 **「SQLite 與 DuckDB 缺乏實作這項能力的 API」** ([GreptimeDB PostgreSQL 相容](https://greptime.com/blogs/2026-04-01-greptimedb-postgresql-compatibility))。這代表在 SQLite 底座上，pgwire 只能以簡單查詢加有限的延伸查詢，服務 BI 工具與 psql。完整的 ORM 相容一旦成為硬需求，就是第三階段的觸發條件之一。MySQL 協定在 AI/RAG 領域找不到需求證據，優先順序最低。

## 落地路線：從評測先行到分散式的五道關卡，與轉向自寫引擎的六個觸發條件

現有證據不足以支撐日曆時程，所以下表以「出關條件」而非月份來界定階段。表中的數值門檻是本報告依前述證據提出的建議起點，需要在第零階段校準。

| 階段 | 範圍 | 出關驗證條件 | 往下一步或轉向的條件 |
|---|---|---|---|
| 0：評測先行與原型 | 建立繁中評測集（DRCD／TCEval-v2、MKQA zh_tw，以及含台灣用語、中英混雜的領域文件，附分級標註），以及提交後立即查詢、1–50% 選擇率過濾、10–20% 刪改的測試腳本；用 SQLite＋vec1＋FTS5 自訂 tokenizer＋SQL 中的 RRF 做原型；擴充 VectorDBBench ([VectorDBBench](https://github.com/zilliztech/VectorDBBench))，以同一套測試跑 SurrealDB 3.3、seekdb 1.4、LanceDB 0.41 | 原型的繁中混合檢索 nDCG@10 與 Recall@100 不低於最佳基準產品；提交後立即可查的比例為 100%；完成 RaBitQ 對 OPQ、bigram 對 jieba 的比較 | 若有現成產品在可接受的授權下六項全中，改走選項 (g) |
| 1：嵌入式 v1 | 鎖定並靜態連結 SQLite 3.54.x；自寫 Rust IVF-RaBitQ 虛擬表（含分區與權限鍵、int8/f16 重排、精確層）；FTS5 繁中 tokenizer；SQL 改寫層與混合檢索表值函式；RRF 與凸組合；權限模型；耐久性設定檔；VACUUM INTO 與線上備份；C ABI 與各語言綁定 | 任一模擬當機後，資料列、全文、向量 100% 等價；100 萬筆 768/1024 維向量在 1–50% 選擇率下 recall@10 ≥ 0.95，且 QPS 不劣於 vec1 在同資料、同召回下的數字；有 k 筆以上符合時必回 k 筆；權限屬性測試零外洩；模糊測試無 panic；資源占用持續量測（以 seekdb 嵌入模式的 132 MiB 執行檔、166 MiB 記憶體作為「不像 SQLite」的對照點） | 出現 server 或多租戶需求時進入第 2 階段 |
| 2：server 與複寫（同一底座） | 原生 HTTP/Arrow API 加 MCP；每租戶一個資料庫；Litestream 備份與 PITR；唯讀副本；pgwire（簡單查詢）；必要時自寫 BMW 倒排虛擬表 | 副本與主庫的查詢結果等價；容錯移轉演練的資料遺失量在宣告上限內；租戶隔離屬性測試零外洩；複寫路徑通過 Jepsen 或 Antithesis 級的故障測試 | 自寫倒排索引的觸發條件：M3 稀疏向量在繁中評測上顯著優於 bigram BM25，或需要 BM25F、跨分片全域統計 |
| 3（條件式）：自寫引擎或移植到 Turso | 窄版 v1 引擎：CSN 單一寫入者加群組提交、單檔 extent、segment 位元組即物件、每個 segment 帶 IVF-RaBitQ、BMW posting 與刪除位元圖；DataFusion 加快速路徑；決定性模擬先行；新引擎先作為 server 與雲端的儲存層上線 | 決定性模擬下沒有已知的耐久性錯誤；在全部既有測試語料上，與第 1 階段後端的差異測試結果等價；達成觸發本階段的那項指標 | 見下方 T1–T6 |
| 4：分散式 | 以 Raft 做 HA（openraft 穩定後）或以物件儲存作為複寫層；分片、DFS 式全域 BM25、協調節點 RRF | 分片結果與單節點等價：DFS 後 BM25 分數一致，RRF 召回達標 | 單節點加每租戶的上限真的被打到 |

「轉向自寫引擎」的觸發條件必須是量測結果，而不是預感。**T1 寫入吞吐**：已經批次化、也把運算移到交易外，單一寫入者仍是匯入瓶頸，而且交易內必須含有運算；Turso 的數據顯示，沒有運算時多寫入者只多 16%。**T2 單一範圍規模**：某個檢索範圍超過約一千萬筆向量，用了兩層中心點加 4–5 位元碼，仍達不到 p99 延遲或召回目標。**T3 分析負載**：欄式掃描與聚合成為核心工作負載，列式 B-tree 不再適合。**T4 雲端原生**：需要 segment 與物件一對一對應的分層儲存，頁層級或 LTX 層級的複寫不敷使用。**T5 SQL 表面**：改寫層與 xBestIndex 的限制成為錯誤或效能懸崖的主要來源，或者完整的 pgwire 延伸查詢與 ORM 相容成為硬需求。**T6 替代宿主**：如果屆時 Turso 已達 1.0、MVCC 可用於正式環境、Index Method 能下推任意述詞且具備 ANN，就把 Qsql 的檢索核心移植到 Turso，而不是自寫引擎。

啟動第三階段的規則是：T1–T5 至少一項在真實工作負載上成立、T6 不成立，而且團隊能承擔與引擎等量的測試投入。

## 主要風險與必須自己量的證據缺口

最大的風險是**上游與競品都在快速變動**。Qsql 會碰到的幾個元件都還不穩定：vec1 0.8、Turso 0.8、Lance 約每三週一個大版本、DataFusion 已有約 37 次破壞性大版本、openraft 仍是 alpha。對手的關鍵功能也幾乎都是半年內才出現：SurrealDB 的中文斷詞是 2026 年 9 月，seekdb 改成背景行程是 2026 年 8 月，Zvec 的全文與混合檢索是 2026 年 6 月 ([Zvec 版本](https://github.com/alibaba/zvec/releases))。對策是只把 SQLite 核心當作硬相依，其餘元件以自有程式碼或可替換的介面隔離，並每半年重跑一次第零階段的基準對照。第二個風險是**改寫層的正確性等於安全性**：vec1 文件已經示範，一個寫法上的差異就能讓過濾靜默地退到 top-K 之後，對權限檢索而言這就是結果不完整、甚至外洩；防守方式是「無法下推就拒絕」的設計加上權限屬性測試。第三是**繁中品質沒有任何公開驗證**：jieba 繁中只有 89.80% F1 這一個數字，CKIP 受 GPL 限制，OpenCC 簡轉繁有一對多的歧義，主流詞典又偏向簡體；bigram 作為預設正是為了對沖這項不確定性，但最終要靠自建評測驗證。

其餘風險比較容易管理，但同樣不能忽略。**SQLite 特有的營運風險**包括長時間的讀取交易會讓 WAL 無上限成長、長時間的索引維護會占住寫鎖，以及 macOS 預設不做完整 fsync。**IVF 的資料漂移**意味著大量重新 embedding 之後必須重建索引，列表大小的傾斜也要持續監控。**授權**方面，CKIP 為 GPL-3.0、jina v3 限制商用、SurrealDB 採 BSL、dqlite 為修改版 LGPL，任何一項誤用都會影響 Qsql 的散布。最後，**自寫引擎一旦觸發，風險等級會整個上升**：它意味著多年的工程、檔案格式的長期承諾、平台耐久性的陷阱，以及像 Lance 那樣因物件儲存回傳模糊錯誤而引發的資料毀損。

以下項目目前沒有足以下決定的公開證據，必須由 Qsql 自己做原型基準測試：

| 待驗證項目 | 為何證據不足 | 建議的原型測法 |
|---|---|---|
| B-tree 內 IVF-RaBitQ 在過濾與異動下的表現 | 沒有任何已發表的系統同時具備嵌入式單檔交易、B-tree 頁內 IVF-RaBitQ 與內嵌 SQL 過濾 | 100 萬筆 768/1024 維 RAG 向量，搭配 1–50% 選擇率的過濾，以及 10–20% 刪改的 Big-ANN streaming 式腳本 |
| 精確與 ANN 的切換門檻、nlist 與 nprobe 預設值 | 業界門檻（2,500–40,000 筆）都是經驗值，沒有依維度、碼長與 SSD 或記憶體推導的公式 | 對 384、1024、1536 維分別在 SSD 與記憶體上掃描，建立對照表 |
| 1-bit、多位元 RaBitQ 與 OPQ 在繁中 embedding 上的比較 | 沒有同一資料集上的比較；vec1 未公布 BQ 結果 | 在 bge-m3 與 Qwen3-Embedding-0.6B（含 MRL 256 與 512 維）上測召回與延遲 |
| 繁中斷詞與正規化 | 沒有 2024–2026 年的繁中 BM25 tokenizer 對照研究；jieba 繁中只有 89.80% F1 一個數字 | 比較 unigram＋bigram、jieba（dict.txt.big）與兩者並用，以及 OpenCC 折疊的開關；量測 nDCG@10、Recall@100、索引大小與延遲 |
| BM25 對 M3 稀疏向量、RRF 對凸組合 | 沒有在繁中語料上量測的混合增益與融合方法比較 | 使用第零階段的繁中評測集 |
| Rerank 的 CPU 延遲與繁中品質 | 沒有長中文段落的 CPU 延遲數據；Qwen3-Reranker 沒有獨立的繁中評測 | 在 CPU 與 GPU 上量測 top-20、50、100 的 p50、p99 與品質 |
| 繁中 embedding 模型 | 唯一的繁中評測數值表是圖片，且接近飽和；harrier 沒有中文分數 | 在同一份繁中評測集上比較 bge-m3、Qwen3、harrier、EmbeddingGemma |
| 競品與 Qsql 的資源占用 | 除了 seekdb 與 PGlite，多數產品沒有公布執行檔大小、閒置記憶體與冷啟動時間 | 在同一台機器上量測 |
| FTS5、寄放在頁中的 Tantivy、原生 BMW 三者的比較 | 嵌入式情境沒有任何對照數據 | 用同一份語料比較寫入、查詢、索引大小與交易語意 |
| 單一範圍千萬級的上限（T2） | 沒有在一般 CPU 上對 1,000 萬筆二值或 int8 向量暴力掃描的實測，現有數字都是外推 | 量測兩層中心點加 4–5 位元碼在 1,000 萬筆上的 p99 |
| pgwire 延伸查詢在 SQLite 上的可行性 | GreptimeDB 指出 SQLite 缺少所需的 API；DataFusion 是否可行也未驗證 | 以 psql、DBeaver、SQLAlchemy、Prisma 建立相容矩陣 |
| 自寫引擎的關鍵假設（僅在觸發後） | DataFusion 點查詢的規劃延遲沒有微秒級數據；單檔 extent 與目錄式 LSM 在向量與 BM25 情境下沒有比較；嵌入式群組提交沒有量測數據 | 在第三階段開工前做微基準測試 |

## 結論

這份評估真正改變的是問題的問法。Qsql 的核心決策其實不是「B-tree 還是 LSM」，而是**可靠性預算要花在哪裡**。站在 SQLite 上，Qsql 可以把幾乎全部的測試與工程預算，花在目前沒有人做好的三件事：繁中檢索、權限感知且完整的 top-k、同交易一致。自寫引擎則會先把大半預算花在重新取得 SQLite 早已具備的耐久性。分級證據還揭露一件常被忽略的事：在每租戶一個資料庫的部署下，絕大多數嵌入式 RAG 的檢索範圍會停在精確掃描或中型 IVF，永遠用不到圖索引或新引擎。因此觸發條件最可能先在 server 與雲端情境成立。這意味著 Qsql 長期最可能的樣貌是「兩種宿主、一套檢索核心」：嵌入式檔案留在 SQLite 上，自寫的 segment 引擎則以雲端儲存層的身分出現，而不是取代那個單一檔案。

整條路線中最便宜、也最難被複製的資產，是第零階段那套繁中評測集。目前沒有任何資料庫產品公布過繁中檢索品質，所以這套評測集既是 Qsql 對外證明差異化的證據，也是決定 tokenizer、量化位元數、融合權重，乃至是否更換引擎的同一把尺。換句話說，Qsql 最先該寫的不是儲存引擎，而是衡量它的工具。
