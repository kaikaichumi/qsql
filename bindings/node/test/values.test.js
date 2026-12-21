'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { Database, QsqlError } = require('..');
const { tempDir } = require('./helpers');

const dir = tempDir();

test('values of every type go in and come out as they were', () => {
  const db = new Database(path.join(dir, 'values.qsql'), { memoryBudget: '64M' });
  db.exec('CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, b BLOB, v VECTOR(3), j JSON, f BOOLEAN)');
  const ins = db.prepare('INSERT INTO t VALUES (?, ?, ?, ?, ?, ?, ?, ?)');
  assert.equal(ins.readonly, false);
  const json = { a: [1, 'x', null, true], nested: { n: 1.5, s: '台灣' } };
  assert.equal(ins.run(1, 42, 2.5, 'text 台灣 \u0000 😀', Buffer.from([0, 255]), new Float32Array([0.5, -1, 3]), json, true).changes, 1);
  // a BigInt, a Uint8Array, a Float64Array, a JSON array
  ins.run(2, 2n ** 62n, -0.25, '', new Uint8Array([7]), new Float64Array([1, 2, 3]), [1, [2]], false);
  // NULL, as null and as undefined
  ins.run(3, null, undefined, null, null, null, null, null);
  // the largest integer a number holds exactly, an ArrayBuffer, an empty blob
  ins.run(4, Number.MAX_SAFE_INTEGER, 1e300, 'x', new ArrayBuffer(2), new Float32Array(3), {}, true);
  ins.run(5, -(2n ** 63n), 0, 'y', Buffer.alloc(0), new Float32Array([0.1, 0.2, 0.3]), [], false);

  const rows = db.prepare('SELECT * FROM t ORDER BY id').all();
  assert.deepEqual(rows[0], { id: 1, i: 42, r: 2.5, s: 'text 台灣 \u0000 😀', b: Buffer.from([0, 255]), v: new Float32Array([0.5, -1, 3]), j: json, f: true });
  assert.deepEqual(rows[1], { id: 2, i: 2n ** 62n, r: -0.25, s: '', b: Buffer.from([7]), v: new Float32Array([1, 2, 3]), j: [1, [2]], f: false });
  assert.deepEqual(rows[2], { id: 3, i: null, r: null, s: null, b: null, v: null, j: null, f: null });
  assert.deepEqual(rows[3], { id: 4, i: Number.MAX_SAFE_INTEGER, r: 1e300, s: 'x', b: Buffer.alloc(2), v: new Float32Array(3), j: {}, f: true });
  assert.deepEqual(rows[4], { id: 5, i: -(2n ** 63n), r: 0, s: 'y', b: Buffer.alloc(0), v: new Float32Array([0.1, 0.2, 0.3]), j: [], f: false });
  // a blob is a Buffer, a vector a Float32Array
  assert.ok(Buffer.isBuffer(rows[0].b));
  assert.ok(rows[0].v instanceof Float32Array);
  // integers beyond 2^53 come as BigInt, the others as numbers
  assert.equal(typeof rows[1].i, 'bigint');
  assert.equal(typeof rows[3].i, 'number');
  db.close();
});

test('integers as BigInt on request, for a statement or the whole database', () => {
  const file = path.join(dir, 'bigint.qsql');
  const db = new Database(file);
  db.exec('CREATE TABLE t (i INTEGER); INSERT INTO t VALUES (7)');
  const st = db.prepare('SELECT i, 2.5 AS r FROM t');
  assert.deepEqual(st.get(), { i: 7, r: 2.5 });
  assert.deepEqual(st.safeIntegers().get(), { i: 7n, r: 2.5 });
  assert.deepEqual(st.safeIntegers(false).get(), { i: 7, r: 2.5 });
  const other = new Database(file, { safeIntegers: true });
  assert.deepEqual(other.prepare('SELECT i FROM t').get(), { i: 7n });
  assert.deepEqual(other.prepare('SELECT i FROM t').run(), { changes: 0, lastInsertRowid: 0n });
  other.close();
  db.close();
});

test('rows as objects, as arrays, as one value; one by one', () => {
  const db = new Database(path.join(dir, 'shapes.qsql'));
  db.exec("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')");
  const st = db.prepare('SELECT id, name FROM t WHERE id >= ? ORDER BY id');
  assert.deepEqual(st.get(2), { id: 2, name: 'b' });
  assert.equal(st.get(9), undefined);
  assert.deepEqual(st.raw().all(2), [[2, 'b'], [3, 'c']]);
  assert.deepEqual(st.pluck().all(1), [1, 2, 3]);
  assert.deepEqual(st.pluck(false).all(3), [{ id: 3, name: 'c' }]);
  const seen = [];
  for (const row of st.iterate(1)) {
    seen.push(row.name);
    // the statement is busy while it is iterated
    assert.throws(() => st.get(1), { code: 'QSQL_MISUSE' });
    if (row.id === 2) break;
  }
  assert.deepEqual(seen, ['a', 'b']);
  assert.equal(st.busy, false);
  assert.deepEqual([...st.iterate(3)], [{ id: 3, name: 'c' }]);
  assert.equal(st.source, 'SELECT id, name FROM t WHERE id >= ? ORDER BY id');
  assert.equal(st.readonly, true);
  db.close();
});

test('parameters written ?, $1 and :name, @name, $name', () => {
  const db = new Database(path.join(dir, 'params.qsql'));
  assert.deepEqual(db.prepare('SELECT $2 AS b, $1 AS a').get('first', 'second'), { b: 'second', a: 'first' });
  assert.deepEqual(db.prepare('SELECT ?2 AS b, ?1 AS a').get('first', 'second'), { b: 'second', a: 'first' });
  // a name used twice is one parameter; :a, @a and $a are the same one
  const named = db.prepare('SELECT :a + @b AS s, $c AS c, :a AS again, @a AS same');
  assert.deepEqual(named.get({ a: 40, b: 2, c: 'x' }), { s: 42, c: 'x', again: 40, same: 40 });
  // the keys may carry the prefix
  assert.deepEqual(named.get({ ':a': 1, $b: 2, '@c': null }), { s: 3, c: null, again: 1, same: 1 });
  // a value may itself be an object: JSON
  assert.deepEqual(db.prepare('SELECT json_extract(:doc, \'$.k\') AS k').get({ doc: { k: [1, 2] } }), { k: [1, 2] });
  assert.throws(() => named.get({ a: 1, b: 2 }), { name: 'RangeError', message: /:c/ });
  assert.throws(() => named.get(1, 2, 3), TypeError);
  // names and places do not mix in one text
  assert.throws(() => db.prepare('SELECT :a, ?'), { code: 'QSQL_ERROR' });
  db.close();
});

test('what a write changed, and the row id it added', () => {
  const db = new Database(path.join(dir, 'changes.qsql'));
  db.exec('CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)');
  const ins = db.prepare('INSERT INTO t (x) VALUES (?)');
  assert.deepEqual(ins.run(10), { changes: 1, lastInsertRowid: 1 });
  assert.deepEqual(ins.run(20), { changes: 1, lastInsertRowid: 2 });
  assert.deepEqual(db.prepare('INSERT INTO t VALUES (?, ?)').run(100, 1), { changes: 1, lastInsertRowid: 100 });
  // a statement that adds no row says 0, as the row id of its own run
  assert.deepEqual(db.prepare('UPDATE t SET x = x + 1 WHERE id < 3').run(), { changes: 2, lastInsertRowid: 0 });
  assert.equal(db.prepare('DELETE FROM t WHERE x > 1000').run().changes, 0);
  // SQL's own counters of the connection
  assert.deepEqual(db.prepare('SELECT changes() AS c, last_insert_rowid() AS r').get(), { c: 0, r: 100 });
  // as BigInt on request
  assert.deepEqual(ins.safeIntegers().run(30), { changes: 1, lastInsertRowid: 101n });
  // a write without RETURNING gives no rows; with RETURNING it does
  assert.equal(db.prepare('INSERT INTO t (x) VALUES (?)').get(40), undefined);
  assert.deepEqual(db.prepare('INSERT INTO t (x) VALUES (?) RETURNING id, x').all(50), [{ id: 103, x: 50 }]);
  db.close();
});

test('values that cannot be bound', () => {
  const db = new Database(path.join(dir, 'refused.qsql'));
  const st = db.prepare('SELECT ?');
  assert.throws(() => st.get(), { name: 'RangeError', message: /takes 1 parameter, 0 given/ });
  assert.throws(() => st.get(1, 2), RangeError);
  assert.throws(() => st.get(2n ** 64n), RangeError);
  assert.throws(() => st.get(Symbol('s')), TypeError);
  assert.throws(() => st.get(new Date()), { name: 'TypeError', message: /plain object or an array/ });
  assert.throws(() => st.get(new Int32Array(2)), TypeError);
  // the statement is still usable
  assert.deepEqual(st.raw().get('ok'), ['ok']);
  db.close();
});
