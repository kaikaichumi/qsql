'use strict';
// What a program coming from better-sqlite3 or node:sqlite reaches for: pragma(), interrupt(),
// :memory:, function(), aggregate(), iterate().
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { Worker } = require('node:worker_threads');
const { Database, QsqlError } = require('..');
const { pkg, tempDir } = require('./helpers');

const dir = tempDir();

test('pragma(), and settings that belong to the connection', () => {
  const file = path.join(dir, 'pragma.qsql');
  const a = new Database(file);
  const b = new Database(file);
  assert.deepEqual(a.pragma('foreign_keys'), [{ foreign_keys: 1 }]);
  assert.equal(a.pragma('foreign_keys', { simple: true }), 1);
  a.pragma('foreign_keys = OFF');
  assert.equal(a.pragma('foreign_keys', { simple: true }), 0);
  assert.equal(b.pragma('foreign_keys', { simple: true }), 1, 'another connection keeps its own');
  a.exec('CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE c (pid INTEGER REFERENCES p (id))');
  a.exec('INSERT INTO c VALUES (7)');
  assert.throws(() => b.exec('INSERT INTO c VALUES (8)'), { code: 'QSQL_CONSTRAINT_FOREIGNKEY' });
  // numbers a program keeps in the file
  a.pragma('user_version = 3');
  assert.equal(b.pragma('user_version', { simple: true }), 3);
  assert.deepEqual(a.pragma('table_info(p)').map((c) => c.name), ['id']);
  assert.equal(a.pragma('integrity_check', { simple: true }), 'ok');
  a.close();
  b.close();
});

test(':memory: is a database of the connection alone', () => {
  const a = new Database(':memory:');
  const b = new Database(':memory:');
  a.exec('CREATE TABLE m (x INTEGER); INSERT INTO m VALUES (1)');
  assert.equal(a.prepare('SELECT count(*) FROM m').pluck().get(), 1);
  assert.throws(() => b.prepare('SELECT * FROM m').all(), { code: 'QSQL_ERROR', message: /no such table/ });
  assert.equal(a.pragma('journal_mode', { simple: true }), 'memory');
  a.close();
  b.close();
});

test('interrupt() stops a statement on the thread pool, also one that waits for its turn', async () => {
  const db = new Database(path.join(dir, 'interrupt.qsql'));
  const slow = 'SELECT sum(value) AS s FROM generate_series(1, 200000000)';
  const running = db.prepare(slow).getAsync();
  // the thread pool has four threads: some of these wait for one
  const waiting = Array.from({ length: 6 }, () => db.prepare(slow).getAsync());
  await new Promise((resolve) => setTimeout(resolve, 50));
  const started = Date.now();
  db.interrupt();
  await Promise.all([running, ...waiting].map((p) => assert.rejects(p, (e) => e instanceof QsqlError && e.code === 'QSQL_INTERRUPT' && e.message === 'interrupted')));
  assert.ok(Date.now() - started < 2000, `stopped in ${Date.now() - started} ms`);
  // what runs after it runs
  assert.deepEqual(await db.prepare('SELECT sum(value) AS s FROM generate_series(1, 10)').getAsync(), { s: 55 });
  db.close();
});

test('function(): JavaScript in SQL', () => {
  const db = new Database(path.join(dir, 'functions.qsql'));
  db.function('twice', (x) => x * 2);
  db.function('joined', { varargs: true }, (...xs) => xs.map((x) => String(x)).join('|'));
  db.function('kinds', (x) => (x === null ? 'null' : x instanceof Float32Array ? 'vector' : Buffer.isBuffer(x) ? 'blob' : typeof x));
  db.function('made', (kind) => ({ json: { a: [1] }, blob: Buffer.from([1, 2]), vector: new Float32Array([0.5]), big: 2n ** 60n, none: undefined })[kind]);
  assert.deepEqual(db.prepare("SELECT twice(21) AS a, twice(1.25) AS b, joined(1, 'x', NULL) AS c").get(), { a: 42, b: 2.5, c: '1|x|null' });
  db.exec("CREATE TABLE docs (j JSON); INSERT INTO docs VALUES ('[1]')");
  assert.deepEqual(
    db.prepare("SELECT kinds(1) AS i, kinds('t') AS t, kinds(NULL) AS n, kinds(?) AS v, kinds(?) AS b, kinds(j) AS j FROM docs").get(new Float32Array([1]), Buffer.from([0])),
    { i: 'number', t: 'string', n: 'null', v: 'vector', b: 'blob', j: 'object' }
  );
  assert.deepEqual(db.prepare("SELECT made('json') AS j, made('blob') AS b, made('vector') AS v, made('big') AS g, made('none') AS n").get(), {
    j: { a: [1] },
    b: Buffer.from([1, 2]),
    v: new Float32Array([0.5]),
    g: 2n ** 60n,
    n: null,
  });
  // integers as BigInt, by the option
  db.function('kind', { safeIntegers: true }, (x) => typeof x);
  assert.equal(db.prepare('SELECT kind(1)').pluck().get(), 'bigint');
  // in the statements that write, and in triggers
  db.exec('CREATE TABLE t (x INTEGER); CREATE TABLE log (y INTEGER)');
  db.exec('CREATE TRIGGER t_log AFTER INSERT ON t BEGIN INSERT INTO log VALUES (twice(new.x)); END');
  db.prepare('INSERT INTO t VALUES (twice(?))').run(5);
  assert.deepEqual(db.prepare('SELECT x, (SELECT y FROM log) AS y FROM t').get(), { x: 10, y: 20 });
  // the wrong number of arguments
  assert.throws(() => db.prepare('SELECT twice(1, 2)').get(), { code: 'QSQL_ERROR' });
  // taken back
  db.function('twice', null);
  assert.throws(() => db.prepare('SELECT twice(1)').get(), { code: 'QSQL_ERROR' });
  db.close();
});

test('what a function throws is thrown by the statement, which changes nothing', () => {
  const db = new Database(path.join(dir, 'throws.qsql'));
  class Refusal extends Error {}
  db.function('refuse', (x) => {
    if (x > 2) throw new Refusal(`too large: ${x}`);
    return x;
  });
  db.exec('CREATE TABLE t (x INTEGER)');
  const ins = db.prepare('INSERT INTO t SELECT refuse(value) FROM generate_series(1, 5)');
  assert.throws(() => ins.run(), (e) => e instanceof Refusal && e.message === 'too large: 3');
  assert.equal(db.prepare('SELECT count(*) FROM t').pluck().get(), 0);
  // the database the statement runs on cannot be used from inside it
  db.function('inside', () => {
    try {
      db.prepare('SELECT 1').get();
      return 'used';
    } catch (e) {
      return e.code;
    }
  });
  assert.equal(db.prepare('SELECT inside()').pluck().get(), 'QSQL_MISUSE');
  db.function('closing', () => db.close());
  assert.throws(() => db.prepare('SELECT closing()').get(), { code: 'QSQL_MISUSE' });
  assert.equal(db.open, true);
  db.close();
});

test('aggregate(): JavaScript aggregates, as better-sqlite3 has them', () => {
  const db = new Database(path.join(dir, 'aggregates.qsql'));
  db.exec("CREATE TABLE s (g TEXT, n INTEGER); INSERT INTO s VALUES ('a', 1), ('b', 2), ('a', 3), ('b', 4), ('c', 5)");
  db.aggregate('addAll', { start: 0, step: (total, n) => total + n });
  db.aggregate('joined', { start: () => [], step: (list, x) => void list.push(x), result: (list) => list.join(',') });
  assert.deepEqual(db.prepare('SELECT g, addAll(n) AS t FROM s GROUP BY g HAVING addAll(n) > 4 ORDER BY g').all(), [
    { g: 'b', t: 6 },
    { g: 'c', t: 5 },
  ]);
  // each group gets a total of its own; a group no row came to is the result of the start
  assert.deepEqual(db.prepare('SELECT g, joined(n ORDER BY n DESC) AS j FROM s GROUP BY g ORDER BY g').all(), [
    { g: 'a', j: '3,1' },
    { g: 'b', j: '4,2' },
    { g: 'c', j: '5' },
  ]);
  assert.deepEqual(db.prepare("SELECT addAll(n) AS t, joined(n) AS j FROM s WHERE g = 'z'").get(), { t: 0, j: '' });
  assert.equal(db.prepare('SELECT joined(DISTINCT n % 2) FILTER (WHERE n > 1) FROM s').pluck().get(), '0,1');
  // a plain one is refused over a window; with inverse it is a window function
  assert.throws(() => db.prepare('SELECT addAll(n) OVER () FROM s').all(), { code: 'QSQL_ERROR', message: /addall\(\) may not be used as a window function/ });
  db.aggregate('moving', { start: 0, step: (t, n) => t + n, inverse: (t, n) => t - n });
  assert.deepEqual(
    db.prepare('SELECT moving(n) OVER (ORDER BY n ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS m FROM s ORDER BY n').pluck().all(),
    [3, 6, 9, 12, 9]
  );
  // the number of arguments comes from step, or any with varargs
  assert.throws(() => db.prepare('SELECT addAll(n, n) FROM s').get(), { code: 'QSQL_ERROR', message: /wrong number of arguments/ });
  db.aggregate('count2', { varargs: true, start: 0, step: (c, ...xs) => c + xs.length });
  assert.equal(db.prepare('SELECT count2(n, g, 1) FROM s').pluck().get(), 15);
  assert.equal(db.prepare('SELECT count2() FROM s').pluck().get(), 0);
  // integers as BigInt, by the option
  db.aggregate('big', { safeIntegers: true, start: 0n, step: (t, n) => t + n });
  assert.equal(db.prepare('SELECT big(n) FROM s').pluck().get(), 15);
  // what it throws is thrown by the statement
  class Refusal extends Error {}
  db.aggregate('refuse', { step: (t, n) => {
    if (n > 3) throw new Refusal(`too large: ${n}`);
  } });
  assert.throws(() => db.prepare('SELECT refuse(n) FROM s').get(), (e) => e instanceof Refusal && e.message === 'too large: 4');
  // options checked as better-sqlite3 checks them
  assert.throws(() => db.aggregate('x', {}), { name: 'TypeError', message: 'Missing required option "step"' });
  assert.throws(() => db.aggregate('x', { step: () => 0, result: 1 }), { name: 'TypeError', message: 'Expected the "result" option to be a function' });
  // taken back
  db.aggregate('addAll', null);
  assert.throws(() => db.prepare('SELECT addAll(n) FROM s').get(), { code: 'QSQL_ERROR' });
  db.close();
});

test('a function is refused where it cannot run: the thread pool, another worker', async () => {
  const file = path.join(dir, 'where.qsql');
  const db = new Database(file);
  db.function('twice', (x) => x * 2);
  await assert.rejects(db.prepare('SELECT twice(2)').getAsync(), { code: 'QSQL_ERROR', message: /twice\(\) can only run in a synchronous call/ });
  assert.equal(db.prepare('SELECT twice(2)').pluck().get(), 4, 'and works here after that');
  const said = await new Promise((resolve, reject) => {
    const w = new Worker(
      `const { parentPort, workerData } = require('node:worker_threads');
       const { Database } = require(workerData.pkg);
       const db = new Database(workerData.file);
       try { db.prepare('SELECT twice(2)').get(); parentPort.postMessage('called'); }
       catch (e) { parentPort.postMessage(e.code + ' ' + e.message); }
       db.close();`,
      { eval: true, workerData: { pkg, file } }
    );
    w.once('message', resolve);
    w.once('error', reject);
  });
  assert.match(said, /^QSQL_ERROR .*twice\(\) can only run/);
  db.close();
});

test('iterate() reads a large result one row at a time', () => {
  const db = new Database(path.join(dir, 'iterate.qsql'));
  let n = 0;
  let sum = 0;
  for (const { value } of db.prepare('SELECT value FROM generate_series(1, 10000)').iterate()) {
    n += 1;
    sum += value;
  }
  assert.deepEqual([n, sum], [10000, 50005000]);
  const st = db.prepare('SELECT value FROM generate_series(1, ?)').pluck();
  assert.deepEqual([...st.iterate(3)], [1, 2, 3]);
  db.close();
});
