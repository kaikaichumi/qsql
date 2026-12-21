'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { Database, QsqlError } = require('..');
const { tempDir } = require('./helpers');

const dir = tempDir();
// a query of some hundred milliseconds: a million pairs of rows
const SLOW = 'SELECT sum(a.x * b.x) AS s FROM t a, t b WHERE a.x < ? AND b.x < ?';

function filled(name) {
  const db = new Database(path.join(dir, name));
  db.exec('CREATE TABLE t (x INTEGER PRIMARY KEY)');
  const ins = db.prepare('INSERT INTO t VALUES (?)');
  db.transaction(() => {
    for (let i = 0; i < 1000; i++) ins.run(i);
  })();
  return db;
}

test('a query on the thread pool gives what it gives here, and the event loop goes on meanwhile', async () => {
  const db = filled('async.qsql');
  const st = db.prepare(SLOW);
  const want = st.get(1000, 1000);
  let ticks = 0;
  const timer = setInterval(() => ticks++, 1);
  const started = performance.now();
  const got = await st.getAsync(1000, 1000);
  const took = performance.now() - started;
  clearInterval(timer);
  assert.deepEqual(got, want);
  assert.ok(ticks >= 3, `${ticks} timer ticks in ${took.toFixed(0)} ms`);
  assert.deepEqual(await st.allAsync(10, 10), st.all(10, 10));
  assert.deepEqual(await st.pluck().getAsync(2, 2), 1);
  db.close();
});

test('reads of the same connection do not wait for one on the thread pool', async () => {
  const db = filled('side.qsql');
  const slow = db.prepare(SLOW);
  const pending = slow.getAsync(1000, 1000);
  const started = performance.now();
  for (let i = 0; i < 20; i++) db.prepare('SELECT x FROM t WHERE x = ?').get(i);
  const quick = performance.now() - started;
  const sum = await pending;
  const all = performance.now() - started;
  assert.equal(sum.s, 249500250000);
  assert.ok(quick < all / 2, `20 reads took ${quick.toFixed(1)} ms beside a query of ${all.toFixed(1)} ms`);
  db.close();
});

test('writes on the thread pool, and their errors', async () => {
  const db = filled('writes.qsql');
  const ins = db.prepare('INSERT INTO t VALUES (?)');
  assert.equal((await ins.runAsync(5000)).changes, 1);
  await assert.rejects(ins.runAsync(5000), { name: 'QsqlError', code: 'QSQL_CONSTRAINT_UNIQUE', message: 'UNIQUE constraint failed: t.x' });
  await assert.rejects(db.prepare('SELECT * FROM nowhere').allAsync(), { code: 'QSQL_ERROR', message: /nowhere/ });
  // a bad parameter is a rejection too, not a throw
  const p = ins.runAsync();
  assert.ok(p instanceof Promise);
  await assert.rejects(p, RangeError);
  assert.equal(db.prepare('SELECT count(*) FROM t').pluck().get(), 1001);
  db.close();
});

test('a statement is busy while it runs on the thread pool', async () => {
  const db = filled('busy.qsql');
  const st = db.prepare(SLOW);
  const pending = st.allAsync(300, 300);
  assert.equal(st.busy, true);
  assert.throws(() => st.all(1, 1), { code: 'QSQL_MISUSE', message: /busy/ });
  assert.throws(() => st.finalize(), { code: 'QSQL_MISUSE' });
  await pending;
  assert.equal(st.busy, false);
  assert.deepEqual(st.all(1, 1), [{ s: 0 }]);
  db.close();
});

test('many at once, of several statements', async () => {
  const db = filled('many.qsql');
  const st = db.prepare('SELECT count(*) AS n FROM t WHERE x < ?');
  const runs = [];
  for (let i = 0; i < 32; i++) runs.push(db.prepare(st.source).getAsync(i * 10));
  const got = await Promise.all(runs);
  assert.deepEqual(got.map((r) => r.n), Array.from({ length: 32 }, (_, i) => i * 10));
  db.close();
});

test('a database closed while a query runs on the thread pool', async () => {
  const db = filled('closing.qsql');
  const pending = db.prepare(SLOW).getAsync(1000, 1000);
  // waits for the query, which then answers
  db.close();
  assert.deepEqual(await pending, { s: 249500250000 });
});
