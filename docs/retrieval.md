# 檢索

這份文件說明檢索索引怎麼建、`retrieve()` 怎麼用，以及條件、權限、混合檢索、近似與「為什麼查不到」。SQL 的其他部分見 [SQL 語法參考](sql.md)，模型的設定見 [embedding 模型](embedding.md)。

範例共用下面這個資料庫：

```python
import qsql

db = qsql.connect("library.qsql")
db.execute("""
    CREATE TABLE articles (
        id INTEGER PRIMARY KEY, title TEXT, body TEXT,
        dept TEXT NOT NULL, year INTEGER NOT NULL,
        org TEXT NOT NULL, groups JSON,
        price REAL, author INTEGER)
""")
db.execute("CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT, country TEXT)")
db.execute("CREATE INDEX articles_author ON articles (author)")
db.executemany("INSERT INTO authors VALUES (?, ?, ?)", [(1, "林", "TW"), (2, "佐藤", "JP"), (3, "陳", "TW")])
```

## 檢索索引

```sql
CREATE RETRIEVAL INDEX art ON articles (title, body)
    FILTER (dept, year) TENANT org ACL groups
```

括號裡是要能被搜尋的文字欄位；一列的這些欄位接在一起，就是這一列的文字。從這一刻起，寫入 `articles` 的每一筆交易在提交時，會一起更新這個索引。建立時表裡已有的列也會全部進索引。

```python
db.executemany("INSERT INTO articles VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", [
    (1, "颱風假規定", "颱風來襲時停班停課的標準，由各縣市政府宣布。", "人事", 2025, "總部", '["員工"]', 0, 1),
    (2, "營業稅申報", "營業稅每兩個月申報一次，逾期會有滯納金。", "財務", 2025, "總部", '["財務組"]', 120, 2),
    (3, "請假規則", "事假、病假與颱風假的差別，以及請假流程。", "人事", 2024, "總部", '["員工"]', 0, 1),
    (4, "所得稅申報", "綜合所得稅每年五月申報，可以申請延期。", "財務", 2024, "分公司", '["財務組", "主管"]', 300, 3),
    (5, "颱風後補班", "颱風過後的補班補課安排與加班費計算。", "人事", 2025, "分公司", '["員工"]', 50, 3),
    (6, "遠距辦公", "遠距辦公的資安規範，颱風期間也適用。", "資訊", 2025, "總部", None, 80, 2),
])
```

各個子句（順序不拘，每個最多一次）：

| 子句 | 作用 |
|---|---|
| `(欄位, ...)` | 要搜尋的文字欄位，必須是 `TEXT`，至少一個 |
| `CHUNK 大小 [OVERLAP n]` | 把一列的文字切成最多「大小」個字的段落，相鄰段落重疊 n 個字（最多一半）。切點優先選空行、換行、句尾。不寫就是整列一段（`CHUNK WHOLE`） |
| `VECTOR 欄位 [MODEL '名稱']` | 向量由列自己帶（一個 `VECTOR(n)` 欄位）。欄位是 NULL 表示還沒有向量。不能和 `CHUNK 大小` 併用 |
| `EMBED WITH '模型' [DIMENSION n] [ASYNC]` | 向量由註冊的模型產生：提交時同步計算，加 `ASYNC` 則提交後由背景補算 |
| `FILTER (欄位, ...)` | 常用來過濾的欄位，`INTEGER`、`BOOLEAN` 或 `TEXT`。這些欄位的條件不必讀資料表就能套用 |
| `TENANT 欄位` | 租戶欄位（`TEXT` 或 `INTEGER`）。加了之後，BM25 的統計值各租戶分開計算 |
| `ACL 欄位` | 這一列允許哪些群組讀取：`JSON`（群組名稱的陣列）或 `TEXT`（一個群組）。NULL 表示沒有群組 |
| `ANALYZER '名稱'` | 斷詞方式：`zh_tw`（預設；簡繁與異體字歸一、轉小寫）或 `cjk_bigram` |

沒有 `VECTOR` 也沒有 `EMBED` 的索引只有全文檢索。

`FILTER` 欄位每一列都要有值，所以請宣告成 `NOT NULL` 或給預設值。這張表的 `dept` 是 `NOT NULL`，少給它的寫入會被拒絕：

```sql error
INSERT INTO articles (id, title, body, year, org) VALUES (99, 'x', 'y', 2025, '總部')
```

```output
IntegrityError: NOT NULL constraint failed: articles.dept
```

查看索引的狀態：

```python
for ix in db.retrieval_indexes():
    print(ix["name"], ix["table"], ix["documents"], ix["chunks"], ix["vectors"], ix["role"])
```

```output
art articles 6 6 none serving
```

在 SQL 裡是 `SELECT retrieval_indexes()`。這類系統函式只能單獨寫成一個敘述，不能放在 `FROM` 裡再挑欄位。

刪除索引是 `DROP RETRIEVAL INDEX art`；刪除資料表會連它的檢索索引一起刪。換模型、換切塊或換斷詞方式不必刪掉重建，見 [embedding 模型](embedding.md) 的「換模型不停機」。

## retrieve()

`retrieve()` 寫在 `FROM` 裡，而且必須是第一個項目。第一個參數是索引名稱，其餘用 `名稱 => 值`：

```sql
SELECT id, title, round(score, 2) AS score FROM retrieve(art, text => '颱風 停班') LIMIT 3
```

```output
(1, '颱風假規定', 5.29)
(5, '颱風後補班', 3.94)
(6, '遠距辦公', 1.12)
```

`LIMIT`（或 `FETCH FIRST n ROWS ONLY`）就是 k；不寫是 10。

| 參數 | 值 | 說明 |
|---|---|---|
| `text => ` | 文字 | 問句 |
| `vector => ` | 向量 | 查詢向量；索引宣告了模型時要同時寫 `model =>` |
| `mode => ` | `'lexical'`、`'dense'`、`'hybrid'` | 只用全文、只用向量、或兩者融合。不寫時由給了什麼決定（見下） |
| `fusion => ` | `linear`、`linear(0.7)`、`rrf`、`rrf(60)`、`calibrated` | 混合檢索的融合方式，預設 `linear`（全文權重 0.5） |
| `window => ` | 整數 | 混合檢索時每一邊先取幾名再融合，預設 50，至少是 k |
| `model => ` | 模型名稱 | 確認自帶的查詢向量出自索引宣告的模型 |
| `generation => ` | 整數 | 指定索引的某個世代（見 embedding 模型） |

不寫 `mode` 時：

- 索引沒有向量：全文檢索。
- 給了文字和向量：混合。只給向量：向量檢索。
- 只給文字，而索引的模型已經註冊：混合，由模型把問句轉成向量。模型這次沒有回應時（連不上、逾時、被限流、拒絕這段文字）改用全文檢索，結果的 `fallback` 說明原因；之後的一小段時間查詢不會再去問它（見 [embedding 模型](embedding.md)）。
- 只給文字，索引的向量是列自帶的（沒有模型可以呼叫）：全文檢索。

明寫了 `mode` 的查詢只會照寫的方式回答；做不到就是錯誤。

`retrieve()` 回傳的欄位，除了資料表的所有欄位之外：

| 欄位 | 說明 |
|---|---|
| `rank` | 名次，從 1 開始 |
| `score` | 全文：BM25，越大越好。向量：L2 距離，**越小越好**。混合：融合分數，越大越好 |
| `text` | 這個段落的文字 |
| `chunk_id`、`doc_id`、`ordinal`、`version` | 段落的識別碼、這一列的名稱（主鍵）、第幾段、寫入它的提交序號 |
| `pending` | 這個段落還沒有向量，是靠文字找到的 |
| `details` | 混合檢索時，這一筆在兩邊各自的名次、分數與貢獻（JSON） |
| `generation` | 回答這次查詢的世代 |
| `tenant` | 租戶 |

`SELECT *` 給的是資料表的欄位加上 `score`。

## 條件與 join 都在挑前 k 筆之前

下面這些寫在同一個查詢區塊的 `WHERE` 或 `JOIN` 裡，都會先決定哪些列合格，再從合格的列裡挑前 k 筆。只要合格的列有 k 筆，就一定回傳 k 筆。

**資料表欄位的條件。** `FILTER` 欄位最快；其他欄位也可以，Qsql 會經主鍵或索引讀出合格的列，都不適用時把資料表讀一遍。

```sql
SELECT id, title FROM retrieve(art, text => '申報') WHERE dept = '財務' AND price < 200 LIMIT 5
```

```output
(2, '營業稅申報')
```

**和別的資料表 inner join。** 連接條件用資料表的欄位：

```sql
SELECT r.id, r.title, a.name
FROM retrieve(art, text => '颱風') r JOIN authors a ON a.id = r.author
WHERE a.country = 'TW'
LIMIT 5
```

```output
(5, '颱風後補班', '陳')
(1, '颱風假規定', '林')
(3, '請假規則', '林')
```

**指定哪些列。** `doc_id`（就是主鍵的文字形式）可以用 `=` 或 `IN`，包含子查詢：

```sql
SELECT id FROM retrieve(art, text => '颱風') WHERE doc_id IN ('1', '6') LIMIT 5
```

```output
(1,)
(6,)
```

挑完前 k 筆**之後**才作用的只有這些：

- 讀 `rank`、`score`、`details`、`pending`、`generation` 的條件，例如 `WHERE r.rank <= 3`。
- `LEFT JOIN`：只替 k 筆結果補欄位，不會減少筆數。
- `ORDER BY`：排的是這 k 筆，不影響挑哪 k 筆。

`WHERE` 對 `LEFT JOIN` 那張表的條件，如果讓補上 `NULL` 的列都不合格（例如 `LEFT JOIN authors a ... WHERE a.country = 'TW'`），這個 `LEFT JOIN` 的結果就和 inner join 相同，Qsql 照 inner join 執行：條件在挑前 k 筆之前套用。

無法在挑前 k 筆之前套用的條件是錯誤，不會悄悄變成事後過濾：

```sql error
SELECT id FROM retrieve(art, text => '颱風') WHERE text LIKE '%補班%' LIMIT 5
```

要在 k 筆結果上再過濾、去重或彙總，把檢索放進子查詢：

```sql
SELECT dept, count(*) FROM (SELECT dept FROM retrieve(art, text => '颱風') LIMIT 10) r GROUP BY dept ORDER BY dept
```

```output
('人事', 3)
('資訊', 1)
```

`retrieve()` 讀的是**已提交**的資料：交易裡還沒提交的列，同一筆交易的 `retrieve()` 查不到（一般的 `SELECT` 查得到）。

## 權限

索引有 `TENANT` 欄位時，租戶就是一個可以過濾的欄位：

```sql
SELECT id FROM retrieve(art, text => '颱風') WHERE tenant = '分公司' LIMIT 5
```

```output
(5,)
```

索引有 `ACL` 欄位時，用 `SET MEMBERSHIP` 設定每個使用者屬於哪些群組，查詢時用 `AS PRINCIPAL` 指定使用者。只有群組和這一列的 `ACL` 有交集的列才合格，而且是在挑前 k 筆之前就排除：

```sql
SET MEMBERSHIP 'amy' GROUPS ('員工');
SET MEMBERSHIP 'bob' GROUPS ('財務組', '員工');
SELECT id, title FROM retrieve(art, text => '申報 颱風') AS PRINCIPAL 'amy' LIMIT 10
```

```output
(5, '颱風後補班')
(1, '颱風假規定')
(3, '請假規則')
```

```sql
SELECT id, title FROM retrieve(art, text => '申報 颱風') AS PRINCIPAL 'bob' LIMIT 10
```

```output
(2, '營業稅申報')
(4, '所得稅申報')
(5, '颱風後補班')
(1, '颱風假規定')
(3, '請假規則')
```

- 不寫 `AS PRINCIPAL` 就不檢查權限，所有列都合格。對外提供查詢時請一律帶上。
- 沒有設定過群組的使用者什麼都看不到。
- `ACL` 欄位是 NULL 的列（上面的第 6 列）沒有任何群組，帶 `AS PRINCIPAL` 的查詢都看不到它。
- `AS PRINCIPAL` 後面只能是字串常值，不能是參數。

## 混合檢索與融合

先替索引加上向量。下面用本機的 Ollama；細節見 [embedding 模型](embedding.md)。

```python
db.register_http_embedder("bge-m3", 1024, "http://127.0.0.1:11434/v1/embeddings")
db.execute("ALTER RETRIEVAL INDEX art REBUILD EMBED WITH 'bge-m3'")
db.embed_pending()
db.execute("ALTER RETRIEVAL INDEX art SWITCH")
```

之後只給文字的查詢就是混合檢索：全文和向量各取前 `window` 名，融合成一個排序。

```python
hits = db.execute("SELECT id, details FROM retrieve(art, text => ?) LIMIT 2", ("放颱風假的規定",))
details = hits[0][1]
print(details["fusion"], sorted(details))
print(sorted(details["lexical"]))
```

```output
linear ['dense', 'fused', 'fusion', 'lexical', 'lexical_weight']
['contribution', 'normalized', 'rank', 'score']
```

`details` 裡 `lexical` 與 `dense` 各有名次（`rank`）、原始分數（`score`）、正規化後的分數（`normalized`）與貢獻（`contribution`）；`fused` 等於兩邊貢獻的和。某一邊沒有把這一筆選進前 `window` 名時，那一邊是 `null`。

融合方式：

| 寫法 | 意思 |
|---|---|
| `fusion => linear`（預設） | 兩邊的分數各自正規化到 0 到 1，再加權相加；全文權重 0.5 |
| `fusion => linear(0.7)` | 全文權重 0.7，向量 0.3 |
| `fusion => rrf`、`rrf(60)` | 只看名次（reciprocal rank fusion） |
| `fusion => calibrated` | 依資料庫安裝的融合設定檔（`SET FUSION PROFILE ... ON 索引`）決定權重 |

要單獨看其中一邊，寫 `mode => 'lexical'` 或 `mode => 'dense'`：

```sql
SELECT id FROM retrieve(art, mode => 'lexical', text => '颱風 補班') LIMIT 2
```

```output
(5,)
(1,)
```

## 近似查詢

預設的查詢是**精確**的：向量那一邊算的是真正的前 k 名。資料量很大時可以明寫要近似，並給目標召回率：

```python
hits = db.execute("SELECT id FROM retrieve(art, mode => 'dense', text => ?) FETCH APPROX (0.95) FIRST 3 ROWS ONLY", ("颱風",))
print(len(hits), "列")
print(hits.strategy)
```

```output
3 列
exact scan over 6 eligible chunks: int8 bounds for 6, f32 distances for 3; ACL and filter applied before top-k; approximate search was requested, answered exactly because this kind of approximate search has not been measured yet, so it is answered exactly while background searches measure it
```

- 近似查詢也不會短缺：合格的列有 k 筆就回傳 k 筆。
- `strategy` 說明實際用了哪種方法與原因，`estimated_recall` 是預估召回。Qsql 判斷精確計算比較快（資料量小、條件留下的列很少），或這一類查詢的召回率還沒有被背景量測過時，會直接給精確的答案，並在 `strategy` 寫明原因。上面的例子是後者。
- `FETCH APPROX FIRST n ROWS ONLY` 不寫括號時，目標召回是 0.95。

## 為什麼查不到

`WHY NOT ROW (主鍵) 查詢` 回答某一列為什麼不在這個查詢的結果裡：

```python
why = db.execute("WHY NOT ROW (2) SELECT id FROM retrieve(art, mode => 'lexical', text => '颱風') LIMIT 3")
stage, detail = why[0][0], why[0][1]
print(stage, detail)
```

```output
ANALYZER {'query_terms': ['風', '颱', '颱風'], 'analyzer': 'zh_tw'}
```

`stage` 是把它擋在結果之外的第一個階段：

| 階段 | 意思 |
|---|---|
| `NOT_VISIBLE` | 沒有這一列，或這個使用者看不到。兩種情況的回答完全相同，所以無法用它探測資料是否存在 |
| `FILTER` | 被條件排除；`detail` 指出是哪個條件 |
| `ANALYZER` | 這一列的文字裡沒有問句的任何一個詞 |
| `NO_VECTOR` | 還沒有向量 |
| `ANN_MISS` | 精確答案會有它，但近似搜尋沒找到 |
| `CUTOFF` | 合格，但名次在 k 之後；`detail` 有它的名次與第 k 名的分數 |
| `RETURNED` | 它在結果裡 |
| `NO_CHANNEL` | 混合檢索時，全文和向量兩邊都沒把它選進候選 |

一列切成多段時，用 `WHY NOT ROW (主鍵) CHUNK n` 指定第幾段。

`EXPLAIN` 加在查詢前面，回傳實際的執行方式（它會真的執行這個查詢）：

```python
plan = db.execute("EXPLAIN SELECT id FROM retrieve(art, mode => 'lexical', text => '申報') WHERE dept = '財務' LIMIT 5")
print(plan.columns)
db.close()
```

```output
['strategy', 'plan', 'eligible', 'estimated_recall', 'steps']
```
