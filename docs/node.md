# Node.js 介面

Node.js 套件在儲存庫的 `bindings/node`，用法和 [better-sqlite3](https://github.com/WiseLibs/better-sqlite3)、Node 內建的 `node:sqlite` 相同：同步呼叫、`prepare` 之後 `run`／`get`／`all`／`iterate`。另外有在執行緒池上執行的非同步版本，長的查詢不會卡住 event loop。

```js
const { Database, version } = require('qsql');

console.log(version);
```

```output
0.14.0
```

## 安裝

每個版本的 [GitHub release](https://github.com/kaikaichumi/qsql/releases) 都附一個 `qsql-版本.tgz`，裡面已經有各平台編好的原生模組，安裝時不需要 Rust、node-gyp 或 C 編譯器：

```bash
npm install https://github.com/kaikaichumi/qsql/releases/download/v0.14.0/qsql-0.14.0.tgz
```

| 平台 | 需要 |
|---|---|
| Linux x86_64、arm64 | glibc 2.28 以上（Ubuntu 20.04、Debian 10、RHEL 8 起；Alpine 的 musl 不行，要從原始碼建置） |
| Windows x64 | |
| macOS，Apple 晶片與 Intel | macOS 11 以上 |

需要 Node 18 以上。每次發布前，這個檔案會在上面五種機器上實際安裝，並用裝好的模組執行套件的全部測試（Node 22；Linux x86_64 另外加上 Node 18）。套件沒有放在 npm 的登錄庫，所以要寫網址，不能只寫名稱。

### 從原始碼建置

其他平台，或想用還沒發布的版本，可以自己建置原生模組，只需要 Rust（不需要 node-gyp、Python 或 C 編譯器，也不會下載任何東西）：

```powershell
cd bindings/node
npm run build          # cargo build --release -p qsql-node，產生 build/qsql.node
npm test               # node --test
```

在自己的專案裡用：`npm install 路徑/bindings/node`，或直接 `require('路徑/bindings/node')`。原生模組要放在別處時，用環境變數 `QSQL_NODE_ADDON` 指定檔案。

## 開啟

```js
const db = new Database('app.qsql', { memoryBudget: '256M' });
```

| 選項 | 預設 | 說明 |
|---|---|---|
| `create` | `true` | 設成 `false` 時，檔案不存在是錯誤 |
| `memoryBudget` | 1 GiB | 開啟期間引擎最多用多少記憶體：位元組數，或 `'512M'`、`'4G'`，`'unlimited'` 表示不設上限（機器的記憶體不到 4 GiB 時預設是四分之一）。見[維運](operations.md#記憶體預算) |
| `timeout` | `5000` | 寫入要等別的連線或別的行程的交易最多幾**毫秒**，逾時丟出 `QSQL_BUSY` |
| `analyzer` | `'zh_tw'` | 新檔案預設的斷詞方式 |
| `background` | `true` | 由資料庫自己的執行緒補算 `ASYNC` 索引的向量。設成 `false` 時由 `db.embedPending()` 補算 |
| `keepFreePages` | `false` | 設成 `true` 時，關閉檔案不會順便把它縮小 |
| `safeIntegers` | `false` | 整數一律以 `BigInt` 傳回 |

**好幾個行程可以同時開啟同一個檔案**，都可以讀寫（見[維運](operations.md#檔案)）。同一個行程裡可以開很多次：對已經開啟的檔案再 `new Database`，得到的是連到同一個資料庫的另一個連線，主執行緒和每個 worker 都可以各自開。第一個連線的 `memoryBudget`、`background`、`keepFreePages` 就是這個資料庫的設定，之後要求不同的值會被拒絕；`timeout` 也以第一個連線的為準。

用完呼叫 `db.close()`。沒有關閉的連線會在被垃圾回收、或 worker 結束時自動關閉；最後一個連線關閉時，檔案才真的關閉（並寫一個 checkpoint）。

路徑寫 `':memory:'` 得到一個只在記憶體裡、只屬於這個連線的資料庫，關閉就消失；每次開都是另一個。

## 執行

```js
db.exec(`CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, name TEXT, price REAL,
                                           data BLOB, emb VECTOR(2), meta JSON, ok BOOLEAN)`);

const insert = db.prepare('INSERT INTO items (name, price) VALUES (?, ?)');
console.log(insert.run('筆', 20));
insert.run('紙', 5.5);

const cheap = db.prepare('SELECT id, name, price FROM items WHERE price < ? ORDER BY id');
console.log(cheap.all(100));
console.log(cheap.get(10));
for (const row of cheap.iterate(100)) console.log(row.name);
```

```output
{ changes: 1, lastInsertRowid: 1 }
[ { id: 1, name: '筆', price: 20 }, { id: 2, name: '紙', price: 5.5 } ]
{ id: 2, name: '紙', price: 5.5 }
筆
紙
```

| 方法 | 說明 |
|---|---|
| `db.prepare(sql)` | 準備一個敘述，語法錯誤在這時就會丟出 |
| `db.exec(sql)` | 執行一個或多個用 `;` 分開的敘述，沒有參數，不回傳列 |
| `stmt.run(...參數)` | 執行，回傳 `{ changes, lastInsertRowid }`：改了幾列，和這次新增的最後一列的 row id（沒有新增就是 0） |
| `stmt.get(...參數)` | 第一列，沒有就是 `undefined` |
| `stmt.all(...參數)` | 每一列 |
| `stmt.iterate(...參數)` | 一列一列取的 iterator。第一列被要求時整個結果就已經算好 |
| `stmt.raw()`、`stmt.pluck()` | 之後的列改成陣列、或只取第一欄的值；傳 `false` 改回來 |
| `stmt.safeIntegers()` | 這個敘述的整數一律以 `BigInt` 傳回 |
| `stmt.finalize()` | 立刻釋放這個敘述（不呼叫的話，被垃圾回收時釋放） |

參數寫成 `?`（依順序）或 `$1`、`$2`，依序傳入；寫成 `:名稱`（或 `@名稱`、`$名稱`）時，傳一個物件，鍵是不含前綴的名稱。同一個名稱可以出現好幾次，`:a`、`@a`、`$a` 是同一個參數。

```js
const between = db.prepare('SELECT name FROM items WHERE price BETWEEN :low AND :high ORDER BY price');
console.log(between.pluck().all({ low: 5, high: 25 }));
```

```output
[ '紙', '筆' ]
```

`INSERT`、`UPDATE`、`DELETE` 不回傳列（和 SQLite 一樣），要拿新增的值就寫 `RETURNING`。

值的對應：

| JavaScript | SQL |
|---|---|
| `null`、`undefined` | `NULL` |
| `boolean` | `BOOLEAN` |
| `number` | 整數是 `INTEGER`，其他是 `REAL`（`REAL` 欄位收到整數會存成 `REAL`） |
| `bigint` | `INTEGER`（超出 64 位元會丟 `RangeError`） |
| `string` | `TEXT`（寫進 `JSON` 欄位時當成 JSON 文字解析） |
| `Buffer`、`Uint8Array`、`ArrayBuffer` | `BLOB`，讀回來是 `Buffer` |
| `Float32Array`（或 `Float64Array`） | `VECTOR`，讀回來是 `Float32Array` |
| 一般物件、陣列 | `JSON`，讀回來是 `JSON.parse` 的結果 |

整數讀回來是 `number`；超過 2^53 的整數 `number` 存不精確，這時改傳 `BigInt`。

```js
db.prepare('INSERT INTO items (name, data, emb, meta, ok) VALUES (?, ?, ?, ?, ?)')
  .run('尺', Buffer.from([0, 1]), new Float32Array([0.5, 1.5]), { 顏色: ['紅', '藍'] }, true);
console.log(db.prepare("SELECT data, emb, meta, ok FROM items WHERE name = '尺'").get());
console.log(db.prepare('SELECT 9007199254740993 AS big, 7 AS small').get());
console.log(db.prepare('SELECT 7 AS small').safeIntegers().get());
console.log(db.prepare('SELECT name FROM items ORDER BY id').pluck().all());
```

```output
{
  data: <Buffer 00 01>,
  emb: Float32Array(2) [ 0.5, 1.5 ],
  meta: { '顏色': [ '紅', '藍' ] },
  ok: true
}
{ big: 9007199254740993n, small: 7 }
{ small: 7n }
[ '筆', '紙', '尺' ]
```

## 交易

`db.transaction(fn)` 把函式包成一個新的函式：呼叫它就在一筆交易裡執行 `fn`，正常結束就提交，丟出例外就全部取消。沒有開交易時，每個敘述各自提交。在另一筆交易裡呼叫時（另一個交易函式裡、或自己 `begin()` 之後），它改用 savepoint：丟出例外時只取消它自己做的事，外層的交易繼續。

```js
const addMany = db.transaction((names) => {
  for (const name of names) insert.run(name, 1);
  return names.length;
});
console.log(addMany(['釘書機', '迴紋針']));

const failing = db.transaction(() => {
  insert.run('橡皮擦', 8);
  throw new Error('後悔了');
});
try {
  failing();
} catch (e) {
  console.log(e.message);
}
console.log(db.prepare('SELECT count(*) FROM items').pluck().get(), db.inTransaction);
```

```output
2
後悔了
5 false
```

```js
const addItem = db.transaction((name, price) => {
  if (price < 0) throw new RangeError(`${name} 的價格是負的`);
  insert.run(name, price);
});
const restock = db.transaction((items) => {
  for (const [name, price] of items) {
    try {
      addItem(name, price);
    } catch (e) {
      console.log('略過：' + e.message);
    }
  }
});
restock([['膠水', 25], ['退貨', -5], ['便條紙', 10]]);
console.log(db.prepare('SELECT name FROM items WHERE id > 5 ORDER BY id').pluck().all());
```

```output
略過：退貨 的價格是負的
[ '膠水', '便條紙' ]
```

也可以自己呼叫 `db.begin()`、`db.commit()`、`db.rollback()`，或寫 SQL 的 `SAVEPOINT`、`RELEASE`、`ROLLBACK TO`。

- 交易函式不能回傳 promise（`async` 函式），會丟出 `TypeError` 並取消：交易必須在函式返回時結束。
- Qsql 的交易一開始就拿到寫入權，所以 better-sqlite3 的 `.deferred`、`.immediate`、`.exclusive` 都是同一個函式。
- 提交可能失敗（例如同步的 embedding 模型連不上）。交易函式的提交失敗時整筆取消，不會留下開著的交易；自己 `begin()` 的交易則維持開啟，可以再 `commit()` 一次或 `rollback()`。

**交易屬於連線，不屬於執行緒。** 一個 `Database` 物件就是一個 session：它開的交易，它之後的敘述都在裡面（不論從哪一個執行緒、是不是非同步執行）。別的連線的**寫入**會等這筆交易結束，最多 `timeout` 毫秒，逾時丟 `QSQL_BUSY`；別的連線的**查詢**不必等，讀到的是已提交的資料。

```js
const other = new Database('app.qsql');
db.begin();
insert.run('膠帶', 30);
console.log(db.prepare('SELECT count(*) FROM items').pluck().get(), other.prepare('SELECT count(*) FROM items').pluck().get());
db.rollback();
other.close();
```

```output
8 7
```

## 連線的設定：`pragma()`

`db.pragma(文字)` 執行 `PRAGMA 文字`，回傳每一列；加上 `{ simple: true }` 只回傳第一個值。`foreign_keys`、`recursive_triggers`、`defer_foreign_keys`、`query_only` 是每個連線各自的設定。**`foreign_keys` 一開始就是開的**（SQLite 預設是關的）；`user_version` 這類數字存在檔案裡，每個連線看到的都一樣。

```js
console.log(db.pragma('foreign_keys', { simple: true }));
db.pragma('user_version = 2');
console.log(db.pragma('user_version', { simple: true }));
console.log(db.pragma('table_info(items)').map((c) => `${c.name} ${c.type}`).join(', '));
```

```output
1
2
id INTEGER, name TEXT, price REAL, data BLOB, emb VECTOR(2), meta JSON, ok BOOLEAN
```

## 自訂 SQL 函式：`function()`

`db.function(名稱, [選項], fn)` 讓 SQL 可以呼叫 JavaScript 函式，參數和回傳值的對應和上面的表一樣。選項：`varargs`（任意個參數；否則是 `fn.length` 個）、`safeIntegers`（整數參數以 `BigInt` 傳入）。`fn` 丟出的例外，就是執行那個敘述的呼叫丟出的例外，敘述做的事全部取消。

```js
db.function('with_tax', (price) => Math.round(price * 1.05));
db.function('label', { varargs: true }, (...parts) => parts.join('・'));
console.log(db.prepare("SELECT name, with_tax(price) AS total, label(name, price, '元') AS tag FROM items WHERE price > 15").all());
```

```output
[
  { name: '筆', total: 21, tag: '筆・20・元' },
  { name: '膠水', total: 26, tag: '膠水・25・元' }
]
```

函式只能在**同一個執行緒的同步呼叫**裡執行：JavaScript 的函式只能在建立它的那個執行緒上呼叫。用 `runAsync`／`getAsync`／`allAsync` 執行、或別的 worker 的連線用到它時，敘述會失敗（`QSQL_ERROR`），不會卡住。函式屬於開啟的資料庫：連到同一個檔案的其他連線也看得到；建立它的連線關閉時，它就被收回。函式裡不能再用執行這個敘述的連線（`QSQL_MISUSE`）。

## 自訂彙總函式：`aggregate()`

`db.aggregate(名稱, 選項)` 和 better-sqlite3 的一樣：每一組的累計值從 `start` 開始（`start` 是函式時，每一組呼叫它一次取得起始值），每一列呼叫 `step(累計值, ...參數)`，回傳下一個累計值（回傳 `undefined` 就不變）；結果是 `result(累計值)`，沒有 `result` 就是累計值本身。沒有任何列的組，結果是起始值的結果。再給 `inverse(累計值, ...參數)`（拿回框架離開的列），它也能當視窗函式（`OVER (...)`）；沒有 `inverse` 的加 `OVER` 會被拒絕。參數個數是 `step`（或 `inverse`）去掉累計值之後的個數；`varargs`、`safeIntegers` 和 `function()` 一樣。執行的規則和 `function()` 相同；`db.aggregate(名稱, null)` 收回它。

```js
db.exec("CREATE TABLE sales (shop TEXT, day INTEGER, amount REAL); INSERT INTO sales VALUES ('台北', 1, 100), ('台北', 2, 300), ('台北', 3, 200), ('新竹', 1, 50)");
db.aggregate('spread', {
  start: () => [],
  step: (values, x) => void values.push(x),
  inverse: (values, x) => void values.splice(values.indexOf(x), 1),
  result: (values) => (values.length ? Math.max(...values) - Math.min(...values) : null),
});
console.log(db.prepare('SELECT shop, spread(amount) AS spread FROM sales GROUP BY shop ORDER BY shop').all());
console.log(db.prepare("SELECT day, spread(amount) OVER (ORDER BY day ROWS 1 PRECEDING) AS s FROM sales WHERE shop = '台北' ORDER BY day").all());
```

```output
[ { shop: '台北', spread: 200 }, { shop: '新竹', spread: 0 } ]
[ { day: 1, s: 0 }, { day: 2, s: 200 }, { day: 3, s: 100 } ]
```

## 非同步執行

`stmt.runAsync()`、`stmt.getAsync()`、`stmt.allAsync()` 在 libuv 的執行緒池上執行敘述，回傳 promise；結果和同步版本相同。查詢執行的期間 event loop 照常運作，同一個連線的其他查詢也可以同時執行（寫入則會等它結束）。

```js
const slow = db.prepare('SELECT count(*) AS n FROM items a, items b, items c');
const pending = slow.getAsync();
console.log('查詢進行中，event loop 照常運作');
console.log(await pending);
```

```output
查詢進行中，event loop 照常運作
{ n: 343 }
```

非同步執行中的敘述是「忙碌」的（`stmt.busy` 為真），這時再用它會丟出 `QSQL_MISUSE`；要同時跑好幾個，就各自 `prepare`。在非同步執行還沒結束時 `db.close()`，連線會等它們結束才真的關閉。

`db.interrupt()` 停止這個連線正在執行的敘述，連還在執行緒池排隊、沒開始的也一起：它們的 promise 以 `QSQL_INTERRUPT` 拒絕，寫到一半的內容取消。之後的敘述照常執行。

```js
const huge = db.prepare('SELECT count(*) FROM generate_series(1, 1000000000)').getAsync();
setTimeout(() => db.interrupt(), 20);
try {
  await huge;
} catch (e) {
  console.log(e.code);
}
```

```output
QSQL_INTERRUPT
```

目前引擎在「產生列」的地方檢查要不要停（資料表的掃描、`generate_series`、遞迴的 `WITH`），兩張表之間的 join 迴圈裡還不會檢查，所以大的 join 要等它做完。

## worker thread

每個 worker 自己 `new Database` 開同一個檔案，就是連到同一個資料庫的另一個連線（引擎只開一次檔案）。worker 結束時，它沒有關閉的連線會自動關閉，還開著的交易會被取消，主執行緒的寫入不會因此卡住。

```js
const { Worker } = require('node:worker_threads');

const done = new Promise((resolve, reject) => {
  const w = new Worker(`
    const { workerData } = require('node:worker_threads');
    const { Database } = require(workerData.pkg);
    const db = new Database('app.qsql');
    db.prepare('INSERT INTO items (name, price) VALUES (?, ?)').run('從 worker 寫入', 2);
    db.close();
  `, { eval: true, workerData: { pkg: require.resolve('qsql') } });
  w.on('exit', resolve);
  w.on('error', reject);
});
await done;
console.log(db.prepare('SELECT name FROM items WHERE price = 2').pluck().get());
```

```output
從 worker 寫入
```

## 檢索

`retrieve()` 和其他 SQL 一樣用（見[檢索](retrieval.md)）。`stmt.info()` 說明上一次執行的 `retrieve()` 用了什麼方法、有多少段落合格。

```js
db.exec(`CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, dept TEXT);
         CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept)`);
const note = db.prepare('INSERT INTO notes VALUES (?, ?, ?)');
db.transaction(() => {
  note.run(1, '颱風來襲時停班停課的標準', 'hr');
  note.run(2, '特別休假的天數依年資計算', 'hr');
  note.run(3, '颱風期間工地停工的規定', 'site');
})();

const search = db.prepare('SELECT id, body, score FROM retrieve(notes_ri, text => ?) WHERE dept = ? LIMIT 5');
for (const r of search.all('颱風', 'hr')) console.log(r.id, r.body, r.score.toFixed(2));
console.log(search.info().eligible);
```

```output
1 颱風來襲時停班停課的標準 1.39
2
```

向量用 `Float32Array` 傳入。HTTP 的 embedding 端點（Ollama、llama.cpp、雲端服務）用 `registerHttpEmbedder` 註冊，選項見 [embedding 模型](embedding.md)；時間的單位是毫秒：

```js
db.registerHttpEmbedder('bge-m3', 1024, 'http://127.0.0.1:11434/v1/embeddings', { timeout: 60000 });
db.exec(`CREATE TABLE faq (id INTEGER PRIMARY KEY, body TEXT);
         CREATE RETRIEVAL INDEX faq_ri ON faq (body) EMBED WITH 'bge-m3'`);
db.prepare('INSERT INTO faq VALUES (?, ?)').run(1, '颱風天要上班嗎');
db.prepare('INSERT INTO faq VALUES (?, ?)').run(2, '年假怎麼算');
console.log(db.prepare("SELECT id FROM retrieve(faq_ri, text => ?, mode => 'dense') LIMIT 1").pluck().get('颱風假'));
```

```output
1
```

| 方法 | 說明 |
|---|---|
| `db.registerHttpEmbedder(名稱, 維度, 網址, { model, apiKey, headers, ca, timeout, queryTimeout })` | 註冊一個 OpenAI 相容的 embeddings 端點，對這個資料庫的每個連線都有效 |
| `db.embedPending()` | 立刻把等待中的向量算完；回傳各項數量 |
| `db.retrievalIndexes()` | 每個檢索索引的每個世代一列 |
| `db.status()` | 資料庫的狀態：格式、大小、記憶體用量 |
| `db.checkpoint()`、`db.vacuum()` | 見[維運](operations.md) |

JavaScript 函式不能當 embedding 模型（Python 可以）：模型由引擎在自己的執行緒上呼叫，請用 HTTP 端點。

## 錯誤

引擎回報的錯誤是 `QsqlError`（繼承 `Error`），`code` 說明是哪一種，`errcode` 是 C 介面的錯誤碼（違反限制時，種類在低位元組之上）。違反限制的訊息是 SQLite 的文字。參數的個數或型別不對時是 `RangeError` 或 `TypeError`。

| `code` | 什麼時候 |
|---|---|
| `QSQL_ERROR` | 敘述或輸入有問題：語法錯誤、沒有這張表、比較的型別不符、模型沒有註冊、自訂函式回報錯誤 |
| `QSQL_CONSTRAINT_UNIQUE` | PRIMARY KEY 或 UNIQUE 重複（SQLite 的 `SQLITE_CONSTRAINT_UNIQUE`、`_PRIMARYKEY`） |
| `QSQL_CONSTRAINT_NOTNULL`、`QSQL_CONSTRAINT_CHECK`、`QSQL_CONSTRAINT_FOREIGNKEY` | 違反 NOT NULL、CHECK、FOREIGN KEY |
| `QSQL_CONSTRAINT_DATATYPE` | 值存不進欄位的型別，例如文字放進 `INTEGER` 欄位、維度不對的向量（像 SQLite 的 STRICT 表） |
| `QSQL_CONSTRAINT` | trigger 的 `RAISE(ABORT, ...)` 這類 |
| `QSQL_BUSY` | 別的連線或行程佔著寫入交易超過 `timeout`，或檔案在網路磁碟上已被別的行程開啟 |
| `QSQL_TRANSACTION` | 沒有交易卻 `COMMIT`／`ROLLBACK`，或在交易裡又 `BEGIN` |
| `QSQL_INTERRUPT` | 被 `db.interrupt()` 停止 |
| `QSQL_STORAGE`、`QSQL_CORRUPT` | 檔案讀寫失敗；讀到的內容和寫進去的不一樣 |
| `QSQL_MISUSE` | 連線已關閉、敘述已釋放、敘述正在忙、在自訂函式裡用執行它的連線 |

```js
const { QsqlError } = require('qsql');
try {
  db.prepare('SELECT * FROM no_such_table').all();
} catch (e) {
  console.log(e instanceof QsqlError, e.code, e.message);
}
try {
  db.prepare('INSERT INTO items (id, name) VALUES (1, ?)').run('重複');
} catch (e) {
  console.log(e.code, e.message);
}
db.close();
try {
  db.prepare('SELECT 1');
} catch (e) {
  console.log(e.code, e.message);
}
```

```output
true QSQL_ERROR invalid input: sql: no such table: no_such_table
QSQL_CONSTRAINT_UNIQUE UNIQUE constraint failed: items.id
QSQL_MISUSE the database is closed
```

## 從 better-sqlite3、node:sqlite 換過來

大部分程式只要換掉 `require` 那一行與建構式就能執行：

| better-sqlite3 | node:sqlite | Qsql |
|---|---|---|
| `new Database(path, { timeout, fileMustExist })` | `new DatabaseSync(path, { timeout })` | `new Database(path, { timeout, create: false })` |
| `stmt.run()`、`get()`、`all()`、`iterate()` | 同左 | 同左 |
| `stmt.raw()`、`pluck()`、`safeIntegers()` | `setReturnArrays()`、`setReadBigInts()` | `raw()`、`pluck()`、`safeIntegers()` |
| `db.transaction(fn)`，巢狀時用 savepoint | 沒有 | 同 better-sqlite3 |
| `db.pragma(text, { simple })` | `db.exec('PRAGMA ...')` | 同 better-sqlite3 |
| `db.function(name, options, fn)` | `db.function(name, options, fn)` | 同左，只在同步呼叫裡執行 |
| `db.aggregate(name, options)` | `db.aggregate(name, options)` | 同左，只在同步呼叫裡執行 |
| `err.code === 'SQLITE_CONSTRAINT_UNIQUE'` | `err.errcode` | `err.code === 'QSQL_CONSTRAINT_UNIQUE'`，`err.errcode` |

不一樣的地方：

- **陣列和一般物件是 JSON 值**，不是參數清單：`stmt.run([1, 2])` 傳的是一個 JSON 陣列。具名參數用一個物件傳（better-sqlite3 也是）；`:a`、`@a`、`$a` 在 Qsql 是同一個參數，在 SQLite 是三個。
- **型別是嚴格的**，像 SQLite 的 STRICT 表：數字的文字會轉成數字、數字放進 `TEXT` 欄位會轉成文字，其他放不進去的值是 `QSQL_CONSTRAINT_DATATYPE`，不會照原樣存進去。
- **`PRAGMA foreign_keys` 一開始就是開的。** 要 SQLite 的預設，就 `db.pragma('foreign_keys = OFF')`。
- `get()`、`all()` 用在不回傳列的敘述上時回傳 `undefined`、`[]`，不丟錯（better-sqlite3 會丟 `TypeError`）。
- `run()` 的 `lastInsertRowid` 是這次執行新增的最後一列，沒有新增就是 0；SQL 的 `last_insert_rowid()` 才是連線上一次新增的列。
- 交易一開始就拿到寫入權，`.deferred`、`.immediate`、`.exclusive` 都一樣。
- `function()`、`aggregate()` 的函式只在同一個執行緒的同步呼叫裡執行（見上面）。沒有 `table()`、`loadExtension()`、`backup()`、`serialize()`、`readonly` 選項，也沒有程式自己的排序規則（better-sqlite3 也沒有；[C 介面](c.md)有）。
- 多了非同步的 `runAsync`、`getAsync`、`allAsync` 與 `interrupt()`，以及檢索（`retrieve()`、`registerHttpEmbedder()`）。

## 速度

`bindings/node/bench/bench.js` 在同一台機器（Windows 11、Ryzen 5 5600、Node 22.20）上量 Node 呼叫的次數，和 `node:sqlite`（SQLite 3.50）比較。表內是三輪的中位數；量的時候其他程式同時在建置，數字會有兩三成的起伏，看相對關係就好：

| 每秒次數 | Qsql | SQLite 預設（rollback journal） | SQLite WAL、`synchronous=FULL` | SQLite WAL、`synchronous=NORMAL` |
|---|---|---|---|---|
| 以主鍵查一列 | 107,000 | 15,800 | 205,000 | 191,000 |
| 新增一列，各自提交 | 2,060 | 390 | 2,040 | 39,000 |
| 新增 5 萬列，一筆交易 | 129,000 | 711,000 | 792,000 | 789,000 |

Qsql 每次提交都寫進磁碟（和 SQLite 的 `synchronous=FULL` 一樣，斷電也不會遺失已提交的資料），所以各自提交的新增和 SQLite WAL `FULL` 差不多。查一列約是 SQLite WAL 的一半，一筆交易裡大量新增約是六分之一：同一段文字的敘述，Qsql 每次執行都重新規劃一次，這是目前最大的差距。
