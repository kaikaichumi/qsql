'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { Database, QsqlError } = require('..');
const { tempDir } = require('./helpers');

const dir = tempDir();

test('errors are QsqlErrors with a code', () => {
  const db = new Database(path.join(dir, 'errors.qsql'));
  let caught;
  try {
    db.prepare('SELEC 1');
  } catch (e) {
    caught = e;
  }
  assert.ok(caught instanceof QsqlError && caught instanceof Error);
  assert.equal(caught.name, 'QsqlError');
  assert.equal(caught.code, 'QSQL_ERROR');
  assert.equal(caught.errcode, 1);
  assert.match(caught.message, /sql: /);
  assert.match(caught.stack, /QsqlError/);

  // found when it runs
  const st = db.prepare('SELECT * FROM nowhere');
  assert.throws(() => st.all(), { code: 'QSQL_ERROR', message: /nowhere/ });
  db.close();
});

test("a violated constraint says which kind, in SQLite's words", () => {
  const db = new Database(path.join(dir, 'constraints.qsql'));
  db.exec(`CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, n INTEGER CHECK (n > 0));
           CREATE TABLE c (pid INTEGER REFERENCES p (id));
           INSERT INTO p VALUES (1, 'a', 1)`);
  const fails = (sql, code, message) => assert.throws(() => db.exec(sql), (e) => e instanceof QsqlError && e.code === code && e.message === message && (e.errcode & 0xff) === 2);
  fails('INSERT INTO p VALUES (1, \'b\', 1)', 'QSQL_CONSTRAINT_UNIQUE', 'UNIQUE constraint failed: p.id');
  fails('INSERT INTO p VALUES (2, \'a\', 1)', 'QSQL_CONSTRAINT_UNIQUE', 'UNIQUE constraint failed: p.name');
  fails('INSERT INTO p VALUES (2, NULL, 1)', 'QSQL_CONSTRAINT_NOTNULL', 'NOT NULL constraint failed: p.name');
  fails('INSERT INTO p VALUES (2, \'b\', 0)', 'QSQL_CONSTRAINT_CHECK', 'CHECK constraint failed: n > 0');
  fails('INSERT INTO c VALUES (9)', 'QSQL_CONSTRAINT_FOREIGNKEY', 'FOREIGN KEY constraint failed');
  fails('INSERT INTO p VALUES (2, \'b\', \'many\')', 'QSQL_CONSTRAINT_DATATYPE', 'cannot store TEXT value in INTEGER column p.n');
  // a failed statement changed nothing, and the next one works
  assert.equal(db.prepare('SELECT count(*) FROM p').pluck().get(), 1);
  db.exec('INSERT INTO p VALUES (2, \'b\', 2)');
  db.close();
});

test('a write waits for the transaction of another connection, then is busy', () => {
  const file = path.join(dir, 'busy.qsql');
  const a = new Database(file, { timeout: 150 });
  const b = new Database(file);
  a.exec('CREATE TABLE t (x INTEGER)');
  a.begin();
  a.exec('INSERT INTO t VALUES (1)');
  assert.equal(a.inTransaction, true);
  assert.equal(b.inTransaction, false);
  // the other connection reads what is committed, at once
  assert.equal(b.prepare('SELECT count(*) FROM t').pluck().get(), 0);
  const started = Date.now();
  assert.throws(() => b.exec('INSERT INTO t VALUES (2)'), { code: 'QSQL_BUSY', errcode: 3 });
  assert.ok(Date.now() - started >= 100, 'it waited');
  a.commit();
  b.exec('INSERT INTO t VALUES (2)');
  assert.equal(a.prepare('SELECT count(*) FROM t').pluck().get(), 2);
  a.close();
  b.close();
});

test('a transaction function commits, or rolls back what it did when it throws', () => {
  const db = new Database(path.join(dir, 'tx.qsql'));
  db.exec('CREATE TABLE t (x INTEGER)');
  const ins = db.prepare('INSERT INTO t VALUES (?)');
  const count = () => db.prepare('SELECT count(*) FROM t').pluck().get();

  const many = db.transaction((xs) => {
    for (const x of xs) ins.run(x);
    return xs.length;
  });
  assert.equal(many([1, 2, 3]), 3);
  assert.equal(count(), 3);

  const failing = db.transaction((xs) => {
    for (const x of xs) ins.run(x);
    throw new Error('changed my mind');
  });
  assert.throws(() => failing([4, 5]), /changed my mind/);
  assert.equal(count(), 3);
  assert.equal(db.inTransaction, false);

  // a statement that fails inside it: the same
  const bad = db.transaction(() => {
    ins.run(6);
    db.exec('INSERT INTO nowhere VALUES (1)');
  });
  assert.throws(() => bad(), { code: 'QSQL_ERROR' });
  assert.equal(count(), 3);

  // inside another one: a savepoint, as better-sqlite3 does
  const outer = db.transaction(() => {
    ins.run(7);
    many([8]);
    try {
      failing([9]);
    } catch {
      // the inner function's rows are gone, the outer one goes on
    }
    assert.equal(db.inTransaction, true);
  });
  outer();
  assert.deepEqual(db.prepare('SELECT x FROM t ORDER BY x').pluck().all(), [1, 2, 3, 7, 8]);
  // an inner one that throws, uncaught: everything is taken back
  const whole = db.transaction(() => {
    ins.run(10);
    failing([11]);
  });
  assert.throws(() => whole(), /changed my mind/);
  assert.equal(count(), 5);
  // inside a transaction begun by hand
  db.begin();
  assert.throws(() => failing([12]), /changed my mind/);
  many([13]);
  db.commit();
  assert.equal(count(), 6);
  assert.equal(many.deferred, many);

  // a promise would outlive the transaction
  const later = db.transaction(async () => ins.run(9));
  assert.throws(() => later(), TypeError);
  assert.equal(count(), 6);
  assert.equal(db.inTransaction, false);

  // `this` and the arguments reach the function
  const self = { factor: 10 };
  assert.equal(db.transaction(function (x) { return this.factor * x; }).call(self, 4), 40);
  db.close();
});

test('nothing works after close, and closing twice is fine', async () => {
  const db = new Database(path.join(dir, 'closed.qsql'));
  db.exec('CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2)');
  const st = db.prepare('SELECT x FROM t ORDER BY x');
  const it = st.iterate();
  assert.deepEqual(it.next().value, { x: 1 });
  db.close();
  assert.equal(db.open, false);
  assert.equal(db.inTransaction, false);
  assert.throws(() => db.prepare('SELECT 1'), { code: 'QSQL_MISUSE', message: /closed/ });
  assert.throws(() => db.exec('SELECT 1'), { code: 'QSQL_MISUSE' });
  assert.throws(() => db.begin(), { code: 'QSQL_MISUSE' });
  // the rows an iterator holds already are still there; running again is not
  assert.deepEqual(it.next().value, { x: 2 });
  assert.equal(it.next().done, true);
  assert.throws(() => st.all(), { code: 'QSQL_MISUSE', message: /closed/ });
  await assert.rejects(st.allAsync(), { code: 'QSQL_MISUSE', message: /closed/ });
  db.close();
  st.finalize();
  assert.throws(() => st.get(), { code: 'QSQL_MISUSE' });

  // a statement finalized while its database is open
  const again = new Database(path.join(dir, 'closed.qsql'));
  const gone = again.prepare('SELECT 1');
  gone.finalize();
  gone.finalize();
  assert.throws(() => gone.get(), { code: 'QSQL_MISUSE', message: /finalized/ });
  again.close();
});

test('a connection may not ask for another memory budget than the open database has', () => {
  const file = path.join(dir, 'budget.qsql');
  const a = new Database(file, { memoryBudget: '64M' });
  assert.throws(() => new Database(file, { memoryBudget: 'unlimited' }), { code: 'QSQL_ERROR', message: /already open in this process/ });
  // one that names none takes the budget the database has
  new Database(file).close();
  new Database(file, { memoryBudget: 64 * 1024 * 1024 }).close();
  assert.throws(() => new Database(file, { memoryBudget: 'lots' }), { code: 'QSQL_ERROR', message: /512M/ });
  assert.throws(() => new Database(path.join(dir, 'missing.qsql'), { create: false }), { code: 'QSQL_ERROR', message: /does not exist/ });
  assert.throws(() => new Database(file, { timeout: -1 }), TypeError);
  a.close();
});
