'use strict';
// What the test files share: a directory of their own, the package, the garbage collector.

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { after } = require('node:test');

const pkg = path.join(__dirname, '..');

/** A new empty directory, removed when the file's tests are over. */
function tempDir() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'qsql-node-'));
  after(() => fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 }));
  return dir;
}

let gc;
/** Collect garbage until the finalizers of what was collected have run. */
async function collect() {
  if (gc === undefined) {
    require('node:v8').setFlagsFromString('--expose-gc');
    gc = require('node:vm').runInNewContext('gc');
  }
  for (let i = 0; i < 10; i++) {
    gc();
    await new Promise((resolve) => setImmediate(resolve));
  }
}

module.exports = { pkg, tempDir, collect };
