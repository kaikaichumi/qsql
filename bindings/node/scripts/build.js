'use strict';
// Build the native addon with cargo and put it where lib/index.js looks: build/qsql.node.
//
//   node scripts/build.js            a release build
//   node scripts/build.js --debug    a debug build (faster to make, slower to run)
//
// Needs Rust (cargo) and nothing of Node: the addon resolves Node-API from the process that
// loads it. CARGO_TARGET_DIR is respected.

const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const debug = process.argv.includes('--debug');
const engine = path.join(__dirname, '..', '..', '..', 'engine');
const args = ['build', '-p', 'qsql-node', ...(debug ? [] : ['--release'])];
const made = spawnSync('cargo', args, { cwd: engine, stdio: 'inherit', shell: false });
if (made.status !== 0) process.exit(made.status ?? 1);

const target = process.env.CARGO_TARGET_DIR ? path.resolve(engine, process.env.CARGO_TARGET_DIR) : path.join(engine, 'target');
const file = { win32: 'qsql_node.dll', darwin: 'libqsql_node.dylib' }[process.platform] ?? 'libqsql_node.so';
const from = path.join(target, debug ? 'debug' : 'release', file);
const to = path.join(__dirname, '..', 'build', 'qsql.node');
fs.mkdirSync(path.dirname(to), { recursive: true });
// a copy, not a link: Windows keeps a loaded addon open, and cargo must be able to replace its own file
fs.copyFileSync(from, to);
console.log(`${from} -> ${to}`);
