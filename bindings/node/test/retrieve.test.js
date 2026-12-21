'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { Database } = require('..');
const { tempDir } = require('./helpers');

const dir = tempDir();

test('a table with a retrieval index, searched by text with retrieve()', () => {
  const db = new Database(path.join(dir, 'text.qsql'));
  db.exec(`CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT, body TEXT, dept TEXT);
           CREATE RETRIEVAL INDEX notes_ri ON notes (title, body) FILTER (dept)`);
  const ins = db.prepare('INSERT INTO notes VALUES (?, ?, ?, ?)');
  db.transaction(() => {
    ins.run(1, '颱風假', '颱風來襲時停班停課的標準，依人事行政總處公告', 'hr');
    ins.run(2, '年假', '特別休假的天數依年資計算', 'hr');
    ins.run(3, '颱風與工地', '颱風期間工地停工的規定', 'site');
    ins.run(4, '加班費', '平日加班費的計算方式', 'hr');
  })();
  const search = db.prepare('SELECT id, title, score FROM retrieve(notes_ri, text => ?) WHERE dept = ? LIMIT 5');
  const rows = search.all('颱風', 'hr');
  assert.deepEqual(rows.map((r) => r.id), [1]);
  assert.ok(rows[0].score > 0);
  const info = search.info();
  assert.equal(typeof info.strategy, 'string');
  assert.equal(info.eligible, 3);
  const everywhere = db.prepare('SELECT id FROM retrieve(notes_ri, text => ?) LIMIT 5').pluck().all('颱風');
  assert.deepEqual(everywhere.sort(), [1, 3]);
  // the index holds what is committed: a row is found from the commit that wrote it on
  const found = () => search.all('補班規定', 'hr').map((r) => r.id);
  db.begin();
  ins.run(5, '颱風假補班', '颱風假之後的補班規定', 'hr');
  assert.ok(!found().includes(5));
  db.rollback();
  assert.ok(!found().includes(5));
  ins.run(5, '颱風假補班', '颱風假之後的補班規定', 'hr');
  assert.equal(found()[0], 5);
  db.close();
});

test('searched by a vector the rows bring', () => {
  const db = new Database(path.join(dir, 'vector.qsql'));
  db.exec(`CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT, emb VECTOR(3));
           CREATE RETRIEVAL INDEX docs_ri ON docs (body) VECTOR emb`);
  const ins = db.prepare('INSERT INTO docs VALUES (?, ?, ?)');
  ins.run(1, 'east', new Float32Array([1, 0, 0]));
  ins.run(2, 'north', new Float32Array([0, 1, 0]));
  ins.run(3, 'up', new Float32Array([0, 0, 1]));
  const near = db.prepare('SELECT id, body FROM retrieve(docs_ri, vector => ?) LIMIT 2');
  assert.deepEqual(near.all(new Float32Array([0.1, 0.9, 0.2])).map((r) => r.id), [2, 3]);
  // a Float64Array is a vector too
  assert.equal(near.get(new Float64Array([0.9, 0.1, 0])).id, 1);
  db.close();
});

test('searched through a model behind HTTP', async (t) => {
  // the stand-in model answers from another process: a commit through the model blocks this thread
  const server = spawn(process.execPath, ['-e', `
    const http = require('node:http');
    const vector = (s) => { const v = [0, 0, 0, 0]; for (const ch of s) v[ch.codePointAt(0) % 4] += 1; const n = Math.hypot(...v) || 1; return v.map((x) => x / n); };
    http.createServer((req, res) => {
      let body = '';
      req.on('data', (d) => (body += d));
      req.on('end', () => {
        const input = JSON.parse(body).input;
        const texts = Array.isArray(input) ? input : [input];
        res.setHeader('Content-Type', 'application/json');
        res.end(JSON.stringify({ data: texts.map((s, index) => ({ index, embedding: vector(s) })) }));
      });
    }).listen(0, '127.0.0.1', function () { console.log(this.address().port); });
  `]);
  t.after(() => server.kill());
  const port = await new Promise((resolve, reject) => {
    server.stdout.once('data', (d) => resolve(Number(String(d).trim())));
    server.once('error', reject);
  });

  const db = new Database(path.join(dir, 'model.qsql'));
  db.registerHttpEmbedder('m', 4, `http://127.0.0.1:${port}/v1/embeddings`, { timeout: 5000, headers: { 'X-Test': 'yes' } });
  db.exec(`CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT);
           CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'm'`);
  db.prepare('INSERT INTO docs VALUES (?, ?)').run(1, 'alpha');
  db.prepare('INSERT INTO docs VALUES (?, ?)').run(2, 'beta');
  const q = db.prepare("SELECT id FROM retrieve(docs_ri, text => ?, mode => 'dense') LIMIT 1").pluck();
  assert.equal(q.get('beta'), 2);
  assert.equal(await q.getAsync('alpha'), 1);
  const [index] = db.retrievalIndexes();
  assert.equal(index.name, 'docs_ri');
  assert.equal(index.model, 'm');
  db.close();
});
