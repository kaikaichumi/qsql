# Qsql for Node.js

[Qsql](https://github.com/kaikaichumi/qsql) is an embedded database: tables, full text (BM25) and vectors in one file and one transaction. This package is its Node.js interface, used like better-sqlite3 or `node:sqlite`: synchronous calls, `prepare` and then `run` / `get` / `all` / `iterate`, and asynchronous versions that run on the thread pool.

Qsql 是嵌入式資料庫：資料表、全文檢索（BM25）與向量在同一個檔案、同一個交易裡。完整的說明（繁體中文）在 [docs/node.md](https://github.com/kaikaichumi/qsql/blob/main/docs/node.md)。

## Install

The package is not in the npm registry. Every [release](https://github.com/kaikaichumi/qsql/releases) has a `qsql-VERSION.tgz` that holds the native addon for Linux (x86_64 and arm64, glibc 2.28 or newer), Windows (x64) and macOS (Apple silicon and Intel, macOS 11 or newer); installing it needs no compiler:

```bash
npm install https://github.com/kaikaichumi/qsql/releases/download/v0.14.0/qsql-0.14.0.tgz
```

Node 18 or newer. On another platform, build the addon from the repository (`npm run build` in `bindings/node`; it needs Rust and nothing else).

## Use

```js
const { Database } = require('qsql');

const db = new Database('notes.qsql');
db.exec('CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)');
db.exec('CREATE RETRIEVAL INDEX IF NOT EXISTS notes_ix ON notes (body)');

const insert = db.prepare('INSERT INTO notes (body) VALUES (?)');
insert.run('颱風假的請假規定');
insert.run('年度預算與採購流程');

const found = db.prepare("SELECT id, body, score FROM retrieve(notes_ix, text => ?) LIMIT 5").all('颱風');
console.log(found);
db.close();
```

Several processes may open the same file at once. The SQL follows SQLite's; what differs is listed in [docs/sql.md](https://github.com/kaikaichumi/qsql/blob/main/docs/sql.md).

Apache-2.0.
