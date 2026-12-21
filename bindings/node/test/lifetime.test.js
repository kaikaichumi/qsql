'use strict';
// What the program leaves to the garbage collector and to the end of a worker thread.
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { execFileSync } = require('node:child_process');
const { Worker } = require('node:worker_threads');
const { Database, _liveObjects } = require('..');
const { pkg, tempDir, collect } = require('./helpers');

const dir = tempDir();

test('statements that are never finalized are freed by the garbage collector', async () => {
  const db = new Database(path.join(dir, 'gc.qsql'));
  await collect();
  const before = _liveObjects().statements;
  (() => {
    for (let i = 0; i < 300; i++) db.prepare('SELECT ? AS n').get(i);
  })();
  await collect();
  const after = _liveObjects().statements;
  assert.ok(after <= before + 10, `${after - before} of 300 statements left`);
  db.close();
});

test('a database that is never closed is closed by the garbage collector, and its file with it', async () => {
  const file = path.join(dir, 'unclosed.qsql');
  const before = _liveObjects().databases;
  (() => {
    const db = new Database(file);
    db.exec('CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1)');
    // left open, as is a statement on it
    db.begin();
    db.exec('INSERT INTO t VALUES (2)');
    db.prepare('SELECT x FROM t');
  })();
  await collect();
  assert.equal(_liveObjects().databases, before);
  // another process can open the file now; the transaction left open was not committed
  const code = `const { Database } = require(${JSON.stringify(pkg)});
    const db = new Database(${JSON.stringify(file)});
    console.log(db.prepare('SELECT count(*) FROM t').pluck().get());`;
  assert.equal(execFileSync(process.execPath, ['-e', code]).toString().trim(), '1');
});

/** Run `code` in a worker thread; resolves with the messages it posted once it has ended. */
function inWorker(code, workerData) {
  return new Promise((resolve, reject) => {
    const messages = [];
    const w = new Worker(code, { eval: true, workerData });
    w.on('message', (m) => messages.push(m));
    w.on('error', reject);
    w.on('exit', (exitCode) => (exitCode === 0 ? resolve(messages) : reject(new Error(`the worker ended with ${exitCode}`))));
  });
}

test('a worker thread opens the same file and shares the open database', async () => {
  const file = path.join(dir, 'shared.qsql');
  const db = new Database(file);
  db.exec("CREATE TABLE t (x INTEGER, who TEXT); INSERT INTO t VALUES (1, 'main')");
  const messages = await inWorker(
    `const { parentPort, workerData } = require('node:worker_threads');
     const { Database } = require(workerData.pkg);
     const db = new Database(workerData.file);
     parentPort.postMessage(db.prepare('SELECT count(*) FROM t').pluck().get());
     const ins = db.prepare('INSERT INTO t VALUES (?, ?)');
     db.transaction(() => { for (let i = 2; i <= 50; i++) ins.run(i, 'worker'); })();
     parentPort.postMessage(db.prepare("SELECT count(*) FROM t WHERE who = 'worker'").pluck().get());
     db.close();`,
    { pkg, file }
  );
  assert.deepEqual(messages, [1, 49]);
  assert.equal(db.prepare('SELECT count(*) FROM t').pluck().get(), 50);
  db.close();
});

test('a worker that ends with a transaction open leaves nothing of it, and nobody waiting', async () => {
  const file = path.join(dir, 'abandoned.qsql');
  const db = new Database(file, { timeout: 3000 });
  db.exec('CREATE TABLE t (x INTEGER)');
  await inWorker(
    `const { workerData } = require('node:worker_threads');
     const { Database } = require(workerData.pkg);
     const db = new Database(workerData.file);
     db.begin();
     db.exec('INSERT INTO t VALUES (1)');
     // and ends, without commit, rollback or close`,
    { pkg, file }
  );
  const started = Date.now();
  db.exec('INSERT INTO t VALUES (2)');
  assert.ok(Date.now() - started < 1000, `the write waited ${Date.now() - started} ms`);
  assert.deepEqual(db.prepare('SELECT x FROM t').pluck().all(), [2]);
  db.close();
});

test('a worker that is terminated in the middle of its work', async () => {
  const file = path.join(dir, 'terminated.qsql');
  const db = new Database(file, { timeout: 3000 });
  db.exec('CREATE TABLE t (x INTEGER)');
  const w = new Worker(
    `const { parentPort, workerData } = require('node:worker_threads');
     const { Database } = require(workerData.pkg);
     const db = new Database(workerData.file);
     db.begin();
     db.exec('INSERT INTO t VALUES (1)');
     parentPort.postMessage('begun');
     setInterval(() => {}, 1000);`,
    { eval: true, workerData: { pkg, file } }
  );
  await new Promise((resolve) => w.once('message', resolve));
  await w.terminate();
  db.exec('INSERT INTO t VALUES (2)');
  assert.deepEqual(db.prepare('SELECT x FROM t').pluck().all(), [2]);
  db.close();
});
