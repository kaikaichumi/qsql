# embedding 模型

Qsql 自己不帶 embedding 模型。您註冊一個模型，檢索索引宣告要用哪一個，之後寫入的列與查詢的問句都由 Qsql 呼叫它轉成向量。模型有兩種：一個 Python 函式，或一個 HTTP 端點。

也可以完全不註冊模型：讓每一列自己帶向量（`VECTOR 欄位`），或只用全文檢索。

## Python 函式

函式收到一批文字與一個旗標（這批文字是不是查詢的問句），回傳每段文字的向量：

```python
import qsql

def embed(texts, is_query):
    # 這裡放您的模型；範例用一個示意的算法：每個字落在八個桶子之一
    vectors = []
    for text in texts:
        v = [0.0] * 8
        for ch in text:
            v[ord(ch) % 8] += 1.0
        vectors.append(v)
    return vectors

db = qsql.connect("kb.qsql")
db.register_embedder("demo", 8, embed)      # 名稱、維度、函式

db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'demo'")
db.executemany("INSERT INTO docs VALUES (?, ?)", [(1, "颱風假的規定"), (2, "營業稅申報期限"), (3, "停班停課標準")])

print(len(db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("颱風",))))
```

```output
3
```

- 模型只登記在這個行程裡，不寫進檔案。**每次開啟資料庫之後都要再註冊一次**，名稱要和索引宣告的相同。
- 回傳的向量數量、維度不對，或含有 NaN，這次呼叫就算失敗。
- 一次最多送 64 段文字。

## HTTP 端點

端點要和 OpenAI 的 embeddings 介面相容：`POST` 一個 `{"model": ..., "input": [文字]}`，回傳 `{"data": [{"index", "embedding"}]}`。Ollama、llama.cpp、text-embeddings-inference、vLLM 與多數雲端服務都是這個形式。呼叫由引擎自己發出，不經過 Python。

本機的模型伺服器：

```python
db.register_http_embedder("bge-m3", 1024, "http://127.0.0.1:11434/v1/embeddings")
```

雲端服務（https）：

```python
db.register_http_embedder(
    "docs-model", 1536, "https://api.example.com/v1/embeddings",
    model="text-embedding-3-small",       # 送給端點的模型名稱；不寫就用註冊的名稱
    api_key="sk-...",                     # 以 Authorization: Bearer 送出
    headers={"X-Organization": "search"}, # 其他要帶的標頭（有些服務把金鑰放在 api-key 標頭）
    timeout=30,                           # 一次呼叫的秒數，預設 120
    query_timeout=5,                      # 查詢的問句那一次呼叫的秒數，預設 10
)
```

註冊時不會連線；第一次有文字要轉成向量時才會。

| 參數 | 說明 |
|---|---|
| `ca="system"`（預設） | https 端點的憑證由作業系統信任的憑證機構驗證，包含管理員另外加入的（公司自己的 CA、會解開 TLS 的代理）。Linux 上是系統的 CA 清單，可用環境變數 `SSL_CERT_FILE` 指定別的檔案 |
| `ca="bundled"` | 用程式庫內建的清單（Mozilla 的）。適合沒有 CA 清單的精簡容器 |
| `ca="某個.pem"` | 只信任這個 PEM 檔裡的憑證機構。適合用私有 CA 或自簽憑證的內部模型伺服器 |

- 憑證驗不過、或憑證上的名稱和網址不符，連線就失敗，金鑰與文字都不會送出。
- **代理**：環境變數 `HTTPS_PROXY`、`HTTP_PROXY`、`ALL_PROXY` 指定的代理會被使用，`NO_PROXY` 列出例外。端點在本機（`localhost`、`127.0.0.1`）時一律不走代理。
- 連線會保留重用，所以連續呼叫雲端服務時不必每次重新交握。
- 金鑰只存在這個行程的記憶體裡，不會寫進資料庫檔案。

## 同步或背景

```sql
CREATE TABLE faq (id INTEGER PRIMARY KEY, body TEXT);
CREATE RETRIEVAL INDEX faq_ri ON faq (body) EMBED WITH 'demo' ASYNC
```

| 宣告 | 提交時 | 適合 |
|---|---|---|
| `EMBED WITH '模型'` | 提交會等模型算完向量，列與向量一起生效。模型失敗，這筆提交就失敗，什麼都不寫入（見下面「模型沒有回應時」） | 模型快、或要求「查得到的列一定有向量」 |
| `EMBED WITH '模型' ASYNC` | 提交立刻返回，向量由背景執行緒補算。補算之前這一列已經可以用文字查到，結果的 `pending` 欄位是真 | 模型慢、雲端服務、大量匯入 |

背景補算的狀態：

```python
db.execute("INSERT INTO faq VALUES (1, '如何申請颱風假'), (2, '報稅的期限')")
db.embed_pending()          # 立刻把等待中的都算完；平常不必呼叫
for ix in db.retrieval_indexes():
    if ix["name"] == "faq_ri":
        print(ix["chunks"], "段，", ix["current"], "段有向量，", ix["pending"], "段等待中，", ix["failed"], "段失敗")
```

```output
2 段， 2 段有向量， 0 段等待中， 0 段失敗
```

- 模型沒有回應時，等待中的段落繼續等待，恢復後自動補上，不會被標成失敗。
- 模型對某一段文字就是算不出來時，那一段標成 `failed`，原因在 `last_error`（只要還有失敗的段落就一直看得到）；這樣的段落不論有幾段，都不會擋住其他段落。它仍然可以用文字查到。`REFRESH RETRIEVAL INDEX faq_ri` 讓失敗的段落重新排隊。
- 背景執行緒在提交之後馬上開始算。寫入持續不斷時，它每 10 到 16 毫秒把這段時間寫進來的段落收成一批（最多 64 段）送給模型，不會一段一段地呼叫；這時剛寫入的段落，向量會晚這麼久加上模型回答的時間才有。單獨一筆寫入不用等。
- `qsql.connect(..., background=False)` 關掉背景執行緒，改由您在適當的時候呼叫 `db.embed_pending()`。

引擎怎麼分辨這兩種情況：

| 模型的反應 | 引擎的判斷 |
|---|---|
| HTTP 端點連不上、逾時，或回應 408、429、502、503、504 | 沒有回應。和文字無關，這一輪不再多問，全部繼續等待 |
| Python 函式丟出 `ConnectionError` 或 `TimeoutError`（含子類別） | 同上 |
| 其他失敗（例如 HTTP 400、500，或函式丟出別的例外） | 可能和文字有關，照下面的步驟找出是哪幾段 |

一批文字失敗、又不屬於「沒有回應」時：

1. 先把其中幾段單獨送給模型。有任何一段成功，就表示模型正常，接著逐段試完，算不出來的標成 `failed`。
2. 那幾段都失敗時，請模型算一個單字 `hello`。算得出來，表示模型正常、是這些文字的問題，同樣逐段試完並標記；算不出來，表示問題在模型（金鑰被拒絕、設定錯誤、掛掉），什麼都不標記，全部繼續等待。

### 模型沒有回應時

模型連不上、被限流、或拒絕某段文字時：

**查詢**：只給文字、沒有寫 `mode` 的查詢改用全文回答，結果的 `fallback` 說明原因（平常是 `None`）。模型恢復後，同樣的查詢自動回到混合檢索。

```python
def unreachable(texts, is_query):
    raise ConnectionError("連不上模型")

db.register_embedder("demo", 8, unreachable)         # 模擬模型故障
found = db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("停班停課",))
print(found.rows)
print(found.fallback)
# 緊接著的查詢不會再去問模型
print(db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("颱風假",)).fallback)

db.register_embedder("demo", 8, embed)               # 模型恢復（這裡用重新註冊來模擬）
print(db.execute("SELECT id FROM retrieve(docs_ri, text => ?) LIMIT 3", ("停班停課",)).fallback)
```

```output
[(3,)]
answered from the text alone: embedding model "demo" failed on the query text: ConnectionError: 連不上模型
answered from the text alone: embedding model "demo" gave no answer a moment ago and is not asked again yet: ConnectionError: 連不上模型
None
```

- 明寫 `mode => 'hybrid'` 或 `mode => 'dense'` 的查詢不會改用全文：模型沒有回應時，查詢失敗。
- 模型沒有回應之後，查詢暫時不去問它，直接用全文回答：先停 1 秒；時間到了由下一個查詢再問一次，仍然沒有回應就停兩倍的時間，最長 30 秒；一有回應就恢復。模型拒絕某一個問句（例如太長）不算沒有回應，下一個查詢照常問。
- 查詢的問句最多等 `query_timeout` 秒（預設 10；`timeout` 更短時用 `timeout`）。等不到就改用全文，不會讓查詢的人等上 `timeout` 的 120 秒。
- 一個查詢在等模型的時候，同一個資料庫其他執行緒的寫入，以及在那之後才開始的查詢，也會等到它結束。模型可能不回應時，`query_timeout` 不要設得太長。
- 模型回傳的向量維度不對，是設定錯誤而不是暫時的故障：查詢會失敗，不會改用全文。

**寫入**（同步的索引）：提交失敗，什麼都不寫入。提交會等模型回答，最長 `timeout` 秒；不希望寫入被模型拖住時，用 `ASYNC` 的索引。

- 沒有開交易的單一敘述、`executemany()`、`with db.transaction()`：整筆取消，不會留下開著的交易。
- 自己用 `BEGIN` 或 `db.begin()` 開的交易：維持開啟，可以等模型恢復後再 `COMMIT` 一次，或 `ROLLBACK`。

## 列自帶向量

向量已經在別處算好時，放在一個 `VECTOR(n)` 欄位：

```sql
CREATE TABLE chunks (id INTEGER PRIMARY KEY, body TEXT, emb VECTOR(3));
CREATE RETRIEVAL INDEX chunks_ri ON chunks (body) VECTOR emb;
INSERT INTO chunks VALUES (1, '颱風假', [1, 0, 0]), (2, '營業稅', [0, 1, 0]);
SELECT id, round(score, 3) FROM retrieve(chunks_ri, vector => [0.9, 0.1, 0]) LIMIT 2
```

```output
(1, 0.141)
(2, 1.273)
```

- 向量檢索的 `score` 是 L2 距離，越小越接近。
- 欄位是 NULL 的列還沒有向量，只能用文字查到。
- 一列只帶一個向量，所以不能和 `CHUNK 大小` 併用；要切段又要向量，請用 `EMBED WITH`。

## 不同模型的向量不會互相比較

維度相同也不行。索引宣告了模型時，自帶查詢向量的查詢必須寫明它出自哪個模型：

```python
question = embed(["颱風"], True)[0]
print(len(db.execute("SELECT id FROM retrieve(docs_ri, vector => ?, model => 'demo') LIMIT 2", (question,))))
```

```output
2
```

```python error
db.execute("SELECT id FROM retrieve(docs_ri, vector => ?) LIMIT 2", (question,))
```

最省事的做法是只給文字，讓註冊的模型去轉。

## 換模型不停機

換 embedding 模型、切塊方式或斷詞方式，都是替索引建一個**新世代**。新世代在背景建，舊的繼續回答查詢；建好之後切換是一筆提交，不滿意可以切回去。

```python
def embed_v2(texts, is_query):
    return [[float(len(t)), 1.0, 0.0, 0.0] for t in texts]     # 換一個（示意的）四維模型

db.register_embedder("demo-v2", 4, embed_v2)
db.execute("ALTER RETRIEVAL INDEX docs_ri REBUILD EMBED WITH 'demo-v2'")    # 立刻返回
db.embed_pending()                                                         # 等背景建完

for ix in db.retrieval_indexes():
    if ix["name"] == "docs_ri":
        print("第", ix["generation"], "世代：", ix["role"], "，模型", ix["model"])
```

```output
第 1 世代： serving ，模型 demo
第 2 世代： ready ，模型 demo-v2
```

`REBUILD` 後面的子句和 `CREATE RETRIEVAL INDEX` 相同，沒寫的沿用目前的設定。例如只換切塊：`ALTER RETRIEVAL INDEX docs_ri REBUILD CHUNK 200 OVERLAP 20`。

建置期間：

- 查詢照舊由目前的世代回答。
- 寫入同時進到兩個世代，所以新世代建好時不會缺資料。
- `retrieval_indexes()` 的 `rows_done`、`rows_total` 與 `eta_seconds` 是進度與預估剩餘時間。
- 想先比較，用 `generation => 2` 直接查新世代：

```sql
SELECT id FROM retrieve(docs_ri, mode => 'lexical', text => '颱風', generation => 2) LIMIT 3
```

```output
(1,)
```

切換、回滾、刪除舊世代：

```sql
ALTER RETRIEVAL INDEX docs_ri SWITCH;              -- 從這裡起由第 2 世代回答
ALTER RETRIEVAL INDEX docs_ri ROLLBACK;            -- 回到第 1 世代；期間的寫入都在
ALTER RETRIEVAL INDEX docs_ri SWITCH;
ALTER RETRIEVAL INDEX docs_ri DROP GENERATION 1    -- 確定不回頭之後
```

- `SWITCH` 要求新世代已經建完。還有少量段落在等向量時，`SWITCH` 會當場把它們算完再切換，所以持續有寫入時也切得過去；等待的很多時會拒絕並說明數量。
- 有段落的 embedding 失敗時，`SWITCH` 會拒絕並列出數量；`SWITCH FORCE` 照樣切換（那些段落只能用文字查到）。
- 切換後舊世代還在，並繼續收到寫入，所以隨時可以 `ROLLBACK`。代價是每筆寫入要做兩次，確定不回頭就刪掉舊世代。
- 一個索引最多同時有兩個世代。

```python
db.close()
```
