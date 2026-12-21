'use strict';
// Point SELECT and single-row INSERT per second from Node: Qsql beside node:sqlite.
//
//   node --experimental-sqlite bench/bench.js [ROUNDS]
//
// Each measure runs ROUNDS times (default 3), the systems in turn, and the median is shown.
// SQLite is measured as it is opened by default (a rollback journal, synchronous=FULL: every
// commit synced) and in WAL mode with synchronous=FULL (synced) and NORMAL (not synced at every
// commit). A Qsql commit is synced.

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Database } = require('..');

let sqlite;
try {
  sqlite = require('node:sqlite');
} catch {
  console.log('node:sqlite is not there: run with --experimental-sqlite (Node 22)');
}

const ROUNDS = Number(process.argv[2] ?? 3);
const ROWS = 10000;
const SELECTS = 50000;
const INSERTS = 2000;
const BATCH = 50000;
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'qsql-bench-'));

const systems = {
  qsql: {
    open(file) {
      return new Database(file);
    },
  },
};
if (sqlite) {
  const opener = (pragmas) => ({
    open(file) {
      const db = new sqlite.DatabaseSync(file);
      for (const p of pragmas) db.exec(p);
      return db;
    },
  });
  systems['sqlite (default)'] = opener([]);
  systems['sqlite WAL, FULL'] = opener(['PRAGMA journal_mode=WAL', 'PRAGMA synchronous=FULL']);
  systems['sqlite WAL, NORMAL'] = opener(['PRAGMA journal_mode=WAL', 'PRAGMA synchronous=NORMAL']);
}

let files = 0;
function fresh(system) {
  const file = path.join(dir, `db${files++}.${system === 'qsql' ? 'qsql' : 'sqlite'}`);
  const db = systems[system].open(file);
  db.exec('CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, score REAL)');
  return db;
}

function fill(db, n) {
  const ins = db.prepare('INSERT INTO t VALUES (?, ?, ?)');
  db.exec('BEGIN');
  for (let i = 1; i <= n; i++) ins.run(i, `name ${i}`, i / 7);
  db.exec('COMMIT');
}

/** Operations a second of `f`, which does `n` of them. */
function rate(n, f) {
  const t0 = process.hrtime.bigint();
  f();
  const s = Number(process.hrtime.bigint() - t0) / 1e9;
  return n / s;
}

const measures = {
  'point SELECT by primary key': (system) => {
    const db = fresh(system);
    fill(db, ROWS);
    const st = db.prepare('SELECT id, name, score FROM t WHERE id = ?');
    let x = 1;
    for (let i = 0; i < 2000; i++) st.get((i % ROWS) + 1);
    const r = rate(SELECTS, () => {
      for (let i = 0; i < SELECTS; i++) {
        x = (x * 48271) % 2147483647;
        if (st.get((x % ROWS) + 1) === undefined) throw new Error('no row');
      }
    });
    db.close();
    return r;
  },
  'single-row INSERT, each its own commit': (system) => {
    const db = fresh(system);
    const ins = db.prepare('INSERT INTO t VALUES (?, ?, ?)');
    const r = rate(INSERTS, () => {
      for (let i = 1; i <= INSERTS; i++) ins.run(i, `name ${i}`, i / 7);
    });
    db.close();
    return r;
  },
  'single-row INSERT, 50,000 in one transaction': (system) => {
    const db = fresh(system);
    const ins = db.prepare('INSERT INTO t VALUES (?, ?, ?)');
    const r = rate(BATCH, () => {
      db.exec('BEGIN');
      for (let i = 1; i <= BATCH; i++) ins.run(i, `name ${i}`, i / 7);
      db.exec('COMMIT');
    });
    db.close();
    return r;
  },
};

const median = (xs) => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)];
console.log(`Node ${process.version}, ${os.cpus()[0].model}, ${os.platform()}; ${ROUNDS} rounds, medians`);
for (const [name, measure] of Object.entries(measures)) {
  const got = Object.fromEntries(Object.keys(systems).map((s) => [s, []]));
  for (let round = 0; round < ROUNDS; round++) {
    for (const s of Object.keys(systems)) got[s].push(measure(s));
  }
  console.log(`\n${name}`);
  for (const [s, rates] of Object.entries(got)) {
    console.log(`  ${s.padEnd(20)} ${Math.round(median(rates)).toLocaleString('en-US').padStart(10)} /s   (${rates.map((r) => Math.round(r)).join(', ')})`);
  }
}
fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
