# Qsql E2 重新評估：更好的做法與最新技術（2026-10-31）

來源：三份研究筆記（`research_notes\Qsql E2 重新評估\`，約 200 個連結，查證日期 2026-10-31）、本機實驗（`engine\experiments\exact_bench\RESULTS.md`）、E2 的驗收結果（`harness\runs\comparison-standard-e2.md`）。筆記裡每個說法都標了「已查證／推論／未查證」；本文只採用已查證的項目，例外會註明。

## 結論

1. **E2 的核心賭注到 2026-10 仍沒有對手。** 沒有任何嵌入式引擎把向量與全文索引放在同一筆交易裡（Turso 的 FTS 是交易式的，但向量只有精確掃描；seekdb 的 HNSW 預設非同步；DuckDB 的 vss 文件自承不耐當機；LanceDB 非同步建索引）。過濾後保證 k 筆、宣告式或可量測的召回，只有伺服器型產品有（SQL Server 2025、Oracle 26ai、turbopuffer、VectorChord）。每租戶的 BM25 統計沒有人做。
2. **但有五個地方，2025–2026 的研究與產品已經有更好的做法，而且都和 E2 的架構相容**：精確路徑改用 int8 有界誤差副本；近似查詢的重排改用多位元碼；規劃器改成事前成本模型；召回估計改用已發表並驗證過的幾何模型並持久化校正；全文改用 block-max MaxScore 加過濾視窗，並讓同一個 posting 引擎服務學習型稀疏向量。
3. **最重要的「更好的做法」是順序，不是技術。** E2 的所有門檻（β、對比度 0.9、ε0、校正分桶）都是在合成資料上調的。而繁中排行榜顯示 BM25 在維基類問答已接近天花板、在新聞類才需要融合。所以下一步應該先用真實繁中資料和開源 embedding 驗證，再決定每個升級的優先順序。

## 1. 本機實驗（Ryzen 5 5600、6 執行緒、10 萬筆 × 1024 維）

四種精確做法的答案都和 f32 全掃描逐筆比對相同：

| 資料 | k | f32 全掃描（E2 現況） | f32 + 部分距離剪枝 | **int8 有界誤差 + f32 重排** | int8 + 剪枝 |
|---|---|---|---|---|---|
| 群集 | 10 | 10.2 ms | 7.1 ms（讀 38%） | **3.9 ms**（重排 119 筆） | 3.8 ms |
| 群集 | 100 | 10.1 ms | 13.7 ms | **4.2 ms**（重排 192 筆） | 6.5 ms |
| 隨機 | 10 | 10.1 ms | 12.4 ms | **4.1 ms**（重排 735 筆） | 4.0 ms |
| 隨機 | 100 | 10.0 ms | 12.3 ms | **5.3 ms**（重排 4,038 筆） | 5.4 ms |

- **int8 有界誤差掃描**：每筆向量存一份對稱量化的 int8 碼、尺度、各區塊的 Σc²，以及量化誤差的範數 ‖x̂ − x‖（平均 0.0078）。三角不等式給出確定的界 |‖q − x̂‖ − ‖q − x‖| ≤ ‖x̂ − x‖，只把下界不超過「第 k 名上界」的候選用 f32 重算，答案就和全掃描完全相同。這是確定性的保證；RaBitQ 的誤差界是機率性的，不能用來保證精確。
- 讀的位元組少 4 倍，實測快 2.4–2.6 倍，在沒有結構的隨機資料上也成立。
- **部分距離剪枝**（PDX-BOND 的想法）只在 k 小、群集明顯時有效；k=100 或資料沒有結構時第 k 名和多數資料的距離差不多，剪不掉，反而多了逐區塊檢查的成本。PDX 作者自己的結論一致：「主要的損失在 OpenAI/1536 與 arXiv/768」，高維度時核心的增益消失（https://arxiv.org/abs/2503.04422）。
- AVX2 編譯旗標（`-C target-cpu=x86-64-v3`）對引擎的精確掃描沒有影響：瓶頸是記憶體頻寬（400 MB ÷ 10.9 ms ≈ 37 GB/s，就是這台機器的 DRAM 頻寬）。
- 1-bit 碼的評估：引擎的 byte LUT 54 ns／碼；論文的 4-bit 查詢 + popcount 24 ns／碼。但以每群 2,000 筆、不過濾、k=10 的近似查詢為例（p50 0.9 ms），碼的評估只佔約 0.24 ms，重排約 0.3 ms。大群集的瓶頸在重排。

## 2. 向量索引：逐項評估

| 元件 | E2 現況 | 2025–2026 的證據 | 建議 |
|---|---|---|---|
| 交易式 IVF + SPFresh LIRE | 分區佈局與資料同交易 | 沒有 ACID 向量索引的論文；CockroachDB C-SPANN（SPANN+SPFresh+1-bit RaBitQ）回填時阻塞寫入、沒有合併；Yi（2026-07）量到 IP-DiskANN 從 1 億筆刪 2 千萬要走訪約 40 億個向量；Quake 的 IVF 維護比圖索引的更新延遲低 4.5–126 倍 | **保留** |
| 1-bit RaBitQ 掃描 | 旋轉 + 1-bit 碼 + byte LUT | Faiss（2026-09 加入分階段 RaBitQ 儲存）、Milvus IVF_RABITQ、Weaviate RQ、LanceDB IVF_RQ、Elastic BBQ、CockroachDB 都是旋轉量化；RaBitQ 作者 2026-04 的比較認為 TurboQuant 多數情況較差、部分結果無法重現 | **保留**；查詢端 4–6 bit 量化是常見的省錢版，可選 |
| 重排 | 1-bit 存活者直接 f32 重算 | Extended RaBitQ：4/5/7 bit 不重排就有 >90/95/99% 召回，論文本身把碼拆成 MSB（= 1-bit 碼）與其餘位元；SAQ（SIGMOD 2026）4 bit 誤差再低 1.8–5.4 倍；Milvus 1-bit + SQ8 refine 召回 76.3→94.9%、QPS 4 倍；Weaviate 4-bit RQ（2026-09）rescore@20 ≈ 100%、記憶體 −45% | **升級為三階段：1-bit → int8 有界 → f32。** 選 int8 而不是 4-bit 的理由：確定性誤差界讓同一份副本也能保證精確；f32 之後移到磁碟時，記憶體只剩 9 bits／維。SAQ 4-bit 留作只省記憶體時的選項 |
| 精確掃描（預設路徑） | f32 全掃描，多執行緒 | 上表實驗；PDX（u8 版面 + 剪枝）作者預期 1024 維 ≤2 倍 | **升級為 int8 有界誤差掃描**（實測 2.4–2.6 倍）。不採用 PDX 版面 |
| 規劃器 | 先試索引，再視情況退回精確 | Elastic 9.6（2026-10）預設事前決定：選擇率 = 過濾成本／N，≥0.7 才後過濾，二項式過抽樣（Z=2.5），120 組測試有 104 組更快、召回差距 <0.01；FAVOR（2026-05）：暴力與圖索引的交叉點永遠落在 1–3% 選擇率，用 1% 抽樣估計；DiskBBQ（2026-05）用 doc→centroid 對應，每群 ≤1.25 筆符合時只看那些分區，快 3–5 倍 | **替換為事前成本模型**：材料都有了——roaring popcount、每分區可見數（掃一次 eligible bitmap 分桶，約 20 µs）、int8 精確成本 = 可見數 × 1 KB ÷ 頻寬。保證近似永遠不比精確慢 |
| 召回估計與停止規則 | 1 − 未掃比例 × ρ^k + patience/β + 影子校正 | Quake（OSDI 2025）：未掃部分以中心點平分面後的球冠體積估計，目標 80/90/99 實得 82.1/91.2/98.9，開銷約 0.2 ms；DARTH（SIGMOD 2026）：11 個執行中統計量的 GBDT，MAE 0.02–0.03，每次 0.03 ms；Elastic（2026-07）：幾何模型 R²=0.982，每個 segment 存（查詢位元、文件位元、重排深度），QPS +16.7% | **評估後替換**：用 Quake 的幾何估計（分區中心距離已算好）當逐查詢估計與停止條件，影子精確查詢改當校正資料，校正隨分區世代持久化 |
| 分區維護 | 依大小分裂／合併 | Quake 的存取頻率成本模型：ΔC < −250 ns 才做 | 之後加 |
| 中心點分派 | 暴力比對 | SPIRE（2025-12）各層用同樣的搜尋預算；SuperKMeans（2026-03）10M×1024 的階層式 k-means 快 250 倍；用 1-bit 碼分群離理想 <1%；CockroachDB 扇出約 100 | **10M 前做兩層中心索引**，分派用 1-bit 碼 |

## 3. 全文與混合檢索

- **過濾下的 BM25**：Lucene PR #16515（2026-09-15 合併，10.6.0 於 2026-10-29 釋出）把過濾 bitset 先 AND 進每個 doc-ID 視窗再做 block-max MaxScore：過濾密度 1% 時吞吐量 +160%、10% 時 +79%、100% 時 +1%；PR #14000 讓選擇性過濾定義 WAND 的區塊邊界（+52%）。業界已從 block-max WAND 轉向向量化 block-max MaxScore（Lucene 10.1+、turbopuffer FTS v2 2026-01：13 詞查詢 174→20 ms、57 詞 575→43 ms）。PISA 還沒有。
  → Qsql 應該建 **block-max MaxScore**（不是 WAND）：過濾 bitmap 比最短的必要 posting 小時當 lead iterator，上界仍然有效；再加一個「過濾優先」策略（從 forward index 逐筆計分），交給同一個規劃器選。
- **學習型稀疏**：BMP 是 rank-safe 的，和靜態剪枝相容（2.5 倍，ΔNDCG ≤ 0.003，2026-08）；LSP 比 BMP 快約 6 倍（0.425 vs 2.53 ms，2026-02）；沒有任何引擎處理過濾。中文證據：BGE-M3 的 sparse 弱（MIRACL zh nDCG@10 36.3 vs dense 61.7）；OpenSearch multilingual-v1（160M、Apache-2.0、查詢端免推論）0.562；**MILCO（ICLR 2026，560M，授權未標）65.5，高於 BGE-M3 dense 62.7 和 Qwen3-Embedding-8B 63.3**，每份文件約 30 個非零維，索引比 HNSW 小 10 倍。沒有 zh-TW 專門的證據。
  → 值得做稀疏向量通道：同一個 block-max 索引、量化後的 impact，BM25 與稀疏向量共用。
- **融合**：Bruch 等（TOIS 2023）：調過的凸組合勝過 RRF，正規化方式其次。繁中直接證據：DAT（2025）在 DRCD 上做 min-max 凸組合，固定 α=0.6 的 P@1 0.8113，逐查詢 α 0.8440；在 BM25 與 dense 不一致的 1,523 題從 0.651 升到 0.715。廠商預設：Weaviate relativeScoreFusion α=0.75、Elasticsearch rrf 或 linear、Qdrant rrf／dbsf／加權 RRF（1.17，2026-02）、Milvus RRF k=60、Azure 只有 RRF、Vespa rrf k=60。**Lucene 10.5（2026-06）新增 BayesianScoreQuery 與 LogOddsFusionQuery**：用語料統計把各通道分數校準成機率再融合，不需要逐查詢呼叫 LLM，而且用的統計 Qsql 每個租戶都有。
  → RRF 當零設定的預設；校準 log-odds 融合當推薦模式；每筆結果附各通道的名次、分數、貢獻（AT-3 W5）。
- **分詞**：Anserini 的中文基準就是 Lucene CJKAnalyzer 的雙字；BGE-M3 附錄：Lucene 分析器平均 38.5 vs XLM-R 子詞 31.9；沒有 2024–2026 同行評審的「雙字 vs jieba vs BPE」研究，實務 PR 顯示 jieba+雙字 MRR 0.927→0.950。
  → 保留單字+雙字；CKIP 詞當加權的附加欄位測試；BM25 不用 BPE。

## 4. 模型與評測資料（給繁中評測集）

- **ihower 排行榜（2026-10-28 重跑，DRCD+TWSE，5,081 題）**：BM25 Hit@5 96.77%、MRR@5 0.9096，34 個系統中第 8，勝過 bge-m3（93.80%）、Qwen3-Embedding-4B（95.93%）與所有 OpenAI 模型；但在 TWSE 新聞只有 93.14%（dense 模型 97–98%）。→ 評測集一定要有非維基的領域，融合在那裡才有感。
- **Embedding**：voyage-4-large 98.45%；開源的 **Nemotron-3.5-Embed-1B**（2026-10-20，OpenMDW-1.1，2048 維）98.35%；gemini-embedding-2 97.82%；Qwen3-Embedding-4B 95.93%、0.6B 91.87%；bge-m3 93.80%；jina v4/v5 非商用。harrier-oss-v1-27B（MIT）與 Qwen3-Embedding-8B 沒有 zh-TW 數字。→ 真實資料驗證與預設推薦：Nemotron-3.5-Embed-1B 或 Qwen3-Embedding-4B。
- **Reranker**：Qwen3-Reranker-4B（Apache-2.0）zh-TW MRR 0.9542 vs bge-reranker-v2-m3 0.9437；jina-reranker-v3.5 非商用。
- **多向量**：jina-colbert-v2 在 zh 52.3 低於 BGE-M3 dense；BGE-M3 的多向量只比 dense 多 1.0；MUVERA 讓 Weaviate 的 LoTTE 從約 12 GB 降到 <1 GB，但 ef ≥ 2048 才有 90% 召回且仍要存 token 向量；Milvus 3.0（2026-08）已內建。→ 延後。
- **資料與授權**：DRCD CC BY-SA 3.0；TMMLU+ MIT；TCEval-v2 沒有授權欄位；政府開放資料 OGDL-1.0 明文與 CC BY 4.0 相容；ASBC 只限研究。合成查詢：人與 LLM 的一致性 κ 0.21–0.37，LLM 與 LLM 0.79（2026-08）→ 分層抽樣人工驗證，加上所有 BM25 與 dense 不一致的題目。

## 5. 競品（2026-10-31 查證）

| 系統 | 索引與資料同交易 | 過濾後保證 k 筆 | 混合／BM25 | 召回宣告 | 嵌入式 | 繁中 |
|---|---|---|---|---|---|---|
| seekdb 1.4.0（08-27） | HNSW 預設非同步，`immediate` 可選 | 策略未公開 | SQL + DBMS_HYBRID_SEARCH | 無 | 「嵌入式」是背景 MySQL 協定程序；Win11 實驗性 | IK；繁中未查證 |
| Turso 0.8.3（10-12） | FTS 同交易；向量只有精確 | 精確，不會短缺 | fts_score BM25，手動混合 | 精確 | 單檔，Windows | 無 |
| SQLite vec1 0.8 | 影子表（推論） | 未查證 | 手動 + FTS5 | 無 | 單檔 | FTS5 無分詞 |
| DuckDB 2.0.0 LTS（10-21） | HNSW 持久化實驗性、無 WAL 復原 | 後過濾，會短缺 | match_bm25 手動 | 只有 ef_search | 單檔 | 無 |
| LanceDB 0.41 / Lance 14.0.2 | 非同步建索引 | 預過濾預設 | BM25 + RRF | 自動 nprobes | 目錄 | jieba/lindera/icu |
| pgvector 0.8.7（10-01） | 同交易（WAL） | 後過濾；迭代掃描上限 2 萬筆，會短缺 | 無 BM25 | 無 | 伺服器 | 第三方 |
| VectorChord 1.1.1 | PG AM | 預過濾可選 | vchord_bm25 | 有估計函式 | 伺服器 | 未查證 |
| Milvus 3.0.5 / Lite 3.2.2 | 無交易，非同步 | 預過濾 bitset | RRF／加權，BM25 函式；Lite 的 IDF 只在 segment 內 | 無 | Lite 純 Python beta | jieba + 繁中補充 |
| Qdrant 1.20 / Edge 0.9 beta | WAL，無交易 | 可過濾 HNSW + ACORN | FTS 上的 BM25 | 無 | Edge 只有 Linux | 未查證 |
| Weaviate 1.40.3 | LSM + commit log | ACORN 預設（1.34 起） | BM25 + hybrid | 無 | Embedded 僅 Linux/macOS 實驗性 | gse_ch |
| Elasticsearch 9.5.5 | NRT segment | 預過濾 + ACORN-1 自動 | BM25、RRF | 9.5 auto_calibrate | 伺服器 | smartcn/ICU |
| Oracle 26ai | HNSW journal，交易一致 | PRE/IN/POST 計畫 | hybrid vector index | TARGET ACCURACY % | 伺服器 | Oracle Text |
| SQL Server 2025 | v3 索引完整 DML | iterative filtering | 無 BM25 | 無 | 伺服器；Azure 09-29 GA | 繁中斷詞器 |
| SurrealDB 3.3（09-28） | 未查證 | bitmap 預過濾 HNSW 回傳 k 筆 | 有 FTS | 無 | 可嵌入（Rust） | 新增 CJK SEGMENT 分詞 |

其他動態：SQLite 的 vec1（IVFADC+OPQ，需訓練）於 2026-09-30 進入原始碼樹，但 3.54.0 未列、路線圖自承「測試不足」；Supabase 於 2026-10-02 收購 Turso；AgentDB（單檔 Rust，SQLite+HNSW+FTS5，2 顆星）規模很小。

## 6. 測試方法（給儲存里程碑）

- 成熟專案都在引擎的 I/O 層模擬「尚未 fsync 的寫入遺失／重排／撕裂」：SQLite 的 test VFS、TigerBeetle 的 VOPR（含誤導寫入與位元組損毀）、Turso 0.8 的模擬器加入斷電並接 Antithesis、FoundationDB 的 BUGGIFY。
- Rust crates：turmoil 0.7.1（`unstable-fs` 耐久性模擬）、powercut 0.1.1（2026-10-14，cargo test 用的斷電模擬，Windows 透過 FlushFileBuffers）、madsim（沒有磁碟模型）、shuttle、loom、antithesis_sdk。LazyFS 與 CrashMonkey 只有 Linux。
- → 自有儲存層一開始就把 I/O 放在 trait 後面，附一個會丟失、重排、撕裂寫入的模擬實作；AT-1 的 C2（斷電）改用模擬器在 Windows 跑，不必等 LazyFS。

## 7. 不採用或延後的項目

| 項目 | 原因 |
|---|---|
| TurboQuant | RaBitQ 作者 2026-04 的比較：多數情況較差、部分結果無法重現 |
| PDX 直式版面 | 作者承認高維度收益小；本機實驗剪枝只在 k 小時有用；int8 已拿走大半的頻寬收益 |
| 圖索引（HNSW/DiskANN）當主索引 | 更新與刪除成本（Yi 2026、FreshDiskANN）；交易一致性沒有解法；只適合當加速器 |
| 多向量（ColBERT/MUVERA） | 繁中證據顯示比 dense 差或只多 1 分；儲存成本高 |
| BPE 分詞做 BM25 | BGE-M3 附錄與 Anserini 基準都顯示雙字較好 |
| 逐查詢 LLM 決定融合權重（DAT） | 每次查詢多一次 LLM 呼叫；校準融合能拿到大半收益 |
| GPU | 嵌入式定位 |

## 8. 修正後的里程碑

| 里程碑 | 內容 | 驗收 |
|---|---|---|
| **E3 真實資料驗證 + 精確路徑升級** | (1) DRCD + 政府開放資料，用 Nemotron-3.5-Embed-1B 或 Qwen3-Embedding 產生真實 embedding，量 E2 的召回、預估誠實度、對比度與停止規則；(2) int8 有界誤差副本：精確路徑與近似第二階段共用；(3) 事前成本模型取代先試再退；(4) Quake 幾何估計與持久化校正（與現行規則對照後擇優） | AT-8 預設 p50 在 10 萬筆 ≤ 4.5 ms；近似永遠不慢於精確；真實資料上近似召回 ≥ 目標且預估誤差 ≤ 0.05 |
| **E4 混合檢索** | block-max MaxScore + 過濾視窗 + 過濾優先策略；稀疏向量通道（MILCO／OpenSearch multilingual）；RRF 預設 + 校準 log-odds 融合 + 分數組成；評測即資料（AT-5） | AT-3 W5 通過；過濾密度 1% 的 BM25 查詢比現在快 2 倍以上；融合在非維基領域優於單通道 |
| **E5 儲存** | 自有分頁儲存 + 模擬 I/O 的 DST；f32 移到磁碟，記憶體只留 1-bit + int8；開檔不重建；兩層中心索引 | AT-7 P5 記憶體預算；AT-1 C2 在模擬器下違規 0；100 萬筆開檔 < 1 秒 |
| **E6 SQL 與 server** | SQL 介面、server 模式、複寫 | AT-7 嵌入式與 server 一致 |

E3 需要先決定評測集的資料來源與授權（DRCD CC BY-SA 3.0 可用；政府開放資料 OGDL-1.0 可用），以及用哪個開源 embedding 模型。
