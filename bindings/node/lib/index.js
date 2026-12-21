'use strict';
// Qsql for Node.js: an embedded database of tables, full text and vectors in one file.
//
//   const { Database } = require('qsql');
//   const db = new Database('notes.qsql');
//   db.exec('CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)');
//   db.prepare('INSERT INTO notes VALUES (?, ?)').run(1, '颱風來襲時停班停課的標準');
//   db.prepare('SELECT * FROM notes WHERE id = ?').get(1);
//
// The calls are synchronous, as in better-sqlite3 and node:sqlite; the *Async methods of a
// statement run it on the thread pool instead. The native addon (../build/qsql.node, made by
// `npm run build`) is the engine itself behind the C interface of Qsql.

const fs = require('node:fs');
const path = require('node:path');

function loadNative() {
  const root = path.join(__dirname, '..');
  const candidates = [
    process.env.QSQL_NODE_ADDON,
    path.join(root, 'prebuilds', `${process.platform}-${process.arch}`, 'qsql.node'),
    path.join(root, 'build', 'qsql.node'),
  ].filter(Boolean);
  for (const file of candidates) {
    if (fs.existsSync(file)) return require(file);
  }
  throw new Error(
    `Qsql's native addon is not built for ${process.platform}-${process.arch}: ` +
      `run "npm run build" in ${root} (it needs Rust and nothing else), or set QSQL_NODE_ADDON to the file`
  );
}

const native = loadNative();

/**
 * An error the engine reports. `code` names its kind ("QSQL_BUSY", "QSQL_CONSTRAINT_UNIQUE",
 * ...), `errcode` is its number as qsql.h has it (a constraint's kind above the low byte).
 */
class QsqlError extends Error {
  constructor(message, code, errcode) {
    super(message);
    this.code = code;
    this.errcode = errcode;
  }

  get name() {
    return 'QsqlError';
  }
}

native.init(QsqlError);

// how a row is given (flags of the native run)
const RAW = 1;
const BIGINT = 2;
const PLUCK = 4;
// what a run returns
const RUN = 0;
const GET = 1;
const ALL = 2;

const handle = Symbol('qsql handle');
// a database's runs on the thread pool not yet settled, and what one calls when it is
const pending = Symbol('qsql pending');
const settled = Symbol('qsql settled');
// how deep transaction functions are nested on a database
const nesting = Symbol('qsql nesting');

function misuse(message) {
  return new QsqlError(message, 'QSQL_MISUSE', 7);
}

/** A budget as the engine reads it: bytes as digits, "512M", "4G", "unlimited". */
function budget(value) {
  if (value === undefined || value === null) return undefined;
  if (typeof value === 'number' && Number.isInteger(value) && value >= 0) return String(value);
  if (typeof value === 'bigint' && value >= 0n) return String(value);
  if (typeof value === 'string') return value;
  throw new TypeError(`memoryBudget is a number of bytes, a size such as "512M" or "4G", or "unlimited"; got ${String(value)}`);
}

function milliseconds(value, name) {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== 'number' || !(value >= 0) || !Number.isFinite(value)) {
    throw new TypeError(`${name} is a number of milliseconds, zero or more`);
  }
  return value;
}

class Database {
  #path;
  #open = true;
  #safeIntegers;
  #functions = [];
  [pending] = 0;
  [nesting] = 0;

  /**
   * Open the database file at `path`, making it if it is not there (unless `create` is false).
   * Opening a file that is open already in this process (in this thread or another, a worker
   * too) gives another connection to the same open database.
   */
  constructor(path, options = {}) {
    if (typeof path !== 'string') throw new TypeError('the path of a database is a string');
    const o = options ?? {};
    const timeout = milliseconds(o.timeout, 'timeout');
    this[handle] = native.open(path, {
      memoryBudget: budget(o.memoryBudget),
      analyzer: o.analyzer,
      busyTimeout: timeout === undefined ? undefined : timeout / 1000,
      background: o.background ?? true,
      keepFreePages: o.keepFreePages ?? false,
      create: o.create ?? true,
    });
    this.#path = path;
    this.#safeIntegers = Boolean(o.safeIntegers);
  }

  /** The path the database was opened with. */
  get name() {
    return this.#path;
  }

  get open() {
    return this.#open;
  }

  /** Whether this connection has a transaction open. */
  get inTransaction() {
    return this.#open && native.inTransaction(this[handle]);
  }

  /** Prepare a statement: its syntax is checked now. */
  prepare(sql) {
    if (typeof sql !== 'string') throw new TypeError('the SQL text is a string');
    return new Statement(this, sql, this.#safeIntegers);
  }

  /** Run one or more statements separated by semicolons, without parameters. */
  exec(sql) {
    if (typeof sql !== 'string') throw new TypeError('the SQL text is a string');
    native.exec(this[handle], sql);
    return this;
  }

  /**
   * Wrap `fn` so that each call runs in a transaction: committed when it returns, rolled back
   * when it throws. Called inside another transaction of this connection (another transaction
   * function, or begin()), it runs in a savepoint instead: what it did is taken back when it
   * throws, and the outer transaction goes on. A function that returns a promise is refused.
   */
  transaction(fn) {
    if (typeof fn !== 'function') throw new TypeError('transaction() takes a function');
    const db = this;
    const refuse = (result) => {
      if (result !== null && typeof result === 'object' && typeof result.then === 'function') {
        throw new TypeError('a transaction function cannot return a promise: the transaction would end before the promise does');
      }
    };
    const run = function transaction(...args) {
      const h = db[handle];
      if (native.inTransaction(h)) {
        const name = `qsql_transaction_${(db[nesting] += 1)}`;
        try {
          native.exec(h, `SAVEPOINT ${name}`);
          let result;
          try {
            result = fn.apply(this, args);
            refuse(result);
          } catch (e) {
            if (native.inTransaction(h)) native.exec(h, `ROLLBACK TO ${name}; RELEASE ${name}`);
            throw e;
          }
          native.exec(h, `RELEASE ${name}`);
          return result;
        } finally {
          db[nesting] -= 1;
        }
      }
      native.begin(h);
      let result;
      try {
        result = fn.apply(this, args);
        refuse(result);
      } catch (e) {
        if (native.inTransaction(h)) native.rollback(h);
        throw e;
      }
      native.commitOrRollback(h);
      return result;
    };
    // better-sqlite3's kinds of BEGIN: a transaction of Qsql takes the write lock at once
    run.deferred = run.immediate = run.exclusive = run;
    return run;
  }

  /**
   * Run `PRAGMA source` and return its rows; with `{ simple: true }` the first value of the
   * first row.
   */
  pragma(source, options = {}) {
    if (typeof source !== 'string') throw new TypeError('pragma() takes the text after PRAGMA');
    const st = this.prepare(`PRAGMA ${source}`);
    return options?.simple ? st.pluck().get() : st.all();
  }

  /**
   * Give SQL a function: `name(...)` calls `fn` with the values of the arguments. Options:
   * `varargs` (any number of arguments; otherwise `fn.length`), `safeIntegers` (integers as
   * BigInt). It runs on this thread, in synchronous calls: a statement run by runAsync,
   * getAsync or allAsync, or one of another worker's connection, fails instead of calling it.
   * Without `fn` (null) the function is taken back.
   */
  function(name, options, fn) {
    if (typeof options === 'function' || options === null) {
      fn = options;
      options = {};
    }
    if (typeof name !== 'string') throw new TypeError('the name of a function is a string');
    if (fn !== null && typeof fn !== 'function') throw new TypeError('function() takes a function');
    const o = options ?? {};
    if (fn === null) return this.#takeBack(name);
    const nargs = o.varargs ? -1 : fn.length;
    const safe = o.safeIntegers ?? this.#safeIntegers;
    native.function(this[handle], name, nargs, fn, safe ? BIGINT : 0);
    this.#functions.push([name, nargs]);
    return this;
  }

  /**
   * Give SQL an aggregate, as better-sqlite3's `aggregate`: each group's total begins as
   * `start` (or what `start()` returns, called for each group), `step(total, ...args)` returns
   * the next total for each row (undefined keeps it), and the result is `result(total)`, or
   * the total without `result`. With `inverse(total, ...args)`, which takes a row back, it is a
   * window function too (`... OVER (...)`). Options `varargs` and `safeIntegers` are those of
   * `function()`; otherwise it takes as many arguments as `step` (or `inverse`) after the
   * total. It runs where a function given to SQL does. Without options (null) it is taken back.
   */
  aggregate(name, options) {
    if (typeof name !== 'string') throw new TypeError('the name of an aggregate is a string');
    if (options === null) return this.#takeBack(name);
    if (typeof options !== 'object' || options === undefined) throw new TypeError('aggregate() takes an options object');
    const fn = (key, required) => {
      const value = key in options ? options[key] : null;
      if (typeof value === 'function') return value;
      if (value != null) throw new TypeError(`Expected the "${key}" option to be a function`);
      if (required) throw new TypeError(`Missing required option "${key}"`);
      return null;
    };
    const step = fn('step', true);
    const inverse = fn('inverse', false);
    const result = fn('result', false);
    const start = 'start' in options ? options.start : null;
    let nargs = -1;
    if (!options.varargs) {
      nargs = Math.max(step.length, inverse ? inverse.length : 0);
      if (nargs > 0) nargs -= 1;
    }
    const safe = options.safeIntegers ?? this.#safeIntegers;
    native.aggregate(this[handle], name, nargs, [start, step, inverse, result], safe ? BIGINT : 0);
    this.#functions.push([name, nargs]);
    return this;
  }

  /** Take back every function and aggregate of that name this connection gave (any number of
   *  arguments, when none did). */
  #takeBack(name) {
    const given = this.#functions.filter(([n]) => n.toLowerCase() === name.toLowerCase());
    for (const [, nargs] of given.length ? given : [[name, -1]]) native.function(this[handle], name, nargs, null, 0);
    this.#functions = this.#functions.filter((f) => !given.includes(f));
    return this;
  }

  /**
   * Stop what this connection runs now: a statement on the thread pool (runAsync, getAsync,
   * allAsync), also one still waiting for its turn, is rejected with QSQL_INTERRUPT.
   */
  interrupt() {
    native.interrupt(this[handle]);
    return this;
  }

  /** Begin, commit and roll back by hand (`transaction(fn)` does all three). */
  begin() {
    native.begin(this[handle]);
    return this;
  }

  commit() {
    native.commit(this[handle]);
    return this;
  }

  rollback() {
    native.rollback(this[handle]);
    return this;
  }

  /**
   * Make an endpoint that answers like the OpenAI embeddings API the model `name` of `dim`
   * dimensions, for retrieval indexes declared `EMBED WITH 'name'`. Times in milliseconds.
   */
  registerHttpEmbedder(name, dim, url, options = {}) {
    const o = options ?? {};
    const headers = Object.entries(o.headers ?? {});
    const seconds = (v, n) => {
      const ms = milliseconds(v, n);
      return ms === undefined ? undefined : ms / 1000;
    };
    native.registerHttpEmbedder(this[handle], name, dim, url, {
      model: o.model,
      apiKey: o.apiKey,
      ca: o.ca,
      headerNames: headers.map(([k]) => k),
      headerValues: headers.map(([, v]) => String(v)),
      timeout: seconds(o.timeout, 'timeout'),
      queryTimeout: seconds(o.queryTimeout, 'queryTimeout'),
    });
    return this;
  }

  /** Sizes, memory and the state of the file (`SELECT status()`). */
  status() {
    return this.prepare('SELECT status()').pluck().get();
  }

  /** Write a checkpoint now (also done automatically, and when the file is closed). */
  checkpoint() {
    return this.exec('CHECKPOINT');
  }

  /** Make the file as small as what it holds; returns the bytes it lost. */
  vacuum() {
    return this.prepare('VACUUM').pluck().get();
  }

  /** Embed the rows that wait for a model, as far as can be done now. */
  embedPending() {
    return this.prepare('SELECT embed_pending()').get();
  }

  /** The retrieval indexes with the state of their embeddings. */
  retrievalIndexes() {
    return this.prepare('SELECT retrieval_indexes()').all();
  }

  /**
   * Close this connection. Its open transaction is rolled back; the file is closed (with a
   * checkpoint) when the last connection to it in this process is. Statements of a closed
   * connection throw when they are run. Runs on the thread pool that have not settled yet
   * finish first: the connection closes when the last of them does.
   */
  close() {
    if (this.#open) {
      if (this[pending] === 0) this.#closeNow();
      this.#open = false;
    }
    return this;
  }

  #closeNow() {
    // the functions and aggregates it gave belong to the open database, which may outlive this
    // connection
    for (const [name, nargs] of this.#functions) {
      try {
        native.function(this[handle], name, nargs, null, 0);
      } catch {
        // (nothing to take back)
      }
    }
    this.#functions = [];
    native.close(this[handle]);
  }

  [settled]() {
    this[pending] -= 1;
    if (this[pending] === 0 && !this.#open) this.#closeNow();
  }
}

class Statement {
  #db;
  #source;
  #count;
  #names;
  #named;
  #readonly;
  #flags;
  #busy = false;

  constructor(db, source, safeIntegers) {
    const [h, count, names, readonly] = native.prepare(db[handle], source);
    this[handle] = h;
    this.#db = db;
    this.#source = source;
    this.#count = count;
    this.#names = names;
    this.#named = names.some((n) => n !== null);
    this.#readonly = readonly;
    this.#flags = safeIntegers ? BIGINT : 0;
  }

  get database() {
    return this.#db;
  }

  get source() {
    return this.#source;
  }

  /** Whether the statement does not write. */
  get readonly() {
    return this.#readonly;
  }

  /** Whether an iterator or an asynchronous run is using the statement now. */
  get busy() {
    return this.#busy;
  }

  /** Rows as arrays of values instead of objects. */
  raw(toggle = true) {
    this.#flags = toggle ? (this.#flags | RAW) & ~PLUCK : this.#flags & ~RAW;
    return this;
  }

  /** Each row as the value of its first column. */
  pluck(toggle = true) {
    this.#flags = toggle ? (this.#flags | PLUCK) & ~RAW : this.#flags & ~PLUCK;
    return this;
  }

  /** Integers as BigInt, whatever their size (otherwise a number, and a BigInt beyond 2^53). */
  safeIntegers(toggle = true) {
    this.#flags = toggle ? this.#flags | BIGINT : this.#flags & ~BIGINT;
    return this;
  }

  /** Run a statement that writes: what it changed. */
  run(...params) {
    return this.#go(RUN, params);
  }

  /** The first row, or undefined. */
  get(...params) {
    return this.#go(GET, params);
  }

  /** Every row. */
  all(...params) {
    return this.#go(ALL, params);
  }

  /** The rows one by one. The result is computed when the first is asked for. */
  *iterate(...params) {
    this.#ready();
    const h = this[handle];
    native.bind(h, this.#values(params));
    this.#busy = true;
    try {
      for (;;) {
        const row = native.step(h, this.#flags);
        if (row === undefined) return;
        yield row;
      }
    } finally {
      this.#busy = false;
      native.reset(h);
    }
  }

  /** run, get and all on the thread pool: the event loop goes on while the statement runs. */
  runAsync(...params) {
    return this.#goAsync(RUN, params);
  }

  getAsync(...params) {
    return this.#goAsync(GET, params);
  }

  allAsync(...params) {
    return this.#goAsync(ALL, params);
  }

  /**
   * How the last run's retrieve() was answered: { strategy, plan, eligible, estimated_recall,
   * fallback? }, or null when it ran none.
   */
  info() {
    const text = native.info(this[handle]);
    return text === null ? null : JSON.parse(text);
  }

  /** Free the statement now instead of when it is garbage collected. */
  finalize() {
    if (this.#busy) throw misuse('this statement is busy: an iterator or an asynchronous run is using it');
    native.finalize(this[handle]);
  }

  #ready() {
    if (this.#busy) throw misuse('this statement is busy: an iterator or an asynchronous run is using it');
    if (!this.#db.open) throw misuse('the database is closed');
  }

  #go(mode, params) {
    this.#ready();
    return native.run(this[handle], this.#values(params), mode, this.#flags);
  }

  async #goAsync(mode, params) {
    this.#ready();
    this.#busy = true;
    this.#db[pending] += 1;
    try {
      return await native.runAsync(this.#db[handle], this[handle], this.#values(params), mode, this.#flags);
    } finally {
      this.#busy = false;
      this.#db[settled]();
    }
  }

  /** The parameters as the list the statement binds: named ones from one object. */
  #values(params) {
    if (!this.#named) return params;
    const bag = params[0];
    if (params.length !== 1 || bag === null || typeof bag !== 'object' || Array.isArray(bag)) {
      throw new TypeError('this statement has named parameters: pass one object with their values');
    }
    return this.#names.map((name) => {
      for (const key of [name, `:${name}`, `@${name}`, `$${name}`]) {
        if (Object.hasOwn(bag, key)) return bag[key];
      }
      throw new RangeError(`no value for the named parameter :${name}`);
    });
  }
}

module.exports = Database;
module.exports.Database = Database;
module.exports.Statement = Statement;
module.exports.QsqlError = QsqlError;
module.exports.version = native.version();
/** Native handles alive in this process (for tests of garbage collection). */
module.exports._liveObjects = native.liveObjects;
