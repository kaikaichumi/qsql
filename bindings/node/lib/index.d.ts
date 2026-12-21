/// <reference types="node" />
// Types of the Node.js package of Qsql (lib/index.js).

/**
 * A value as it comes out of the database: NULL as null, INTEGER as a number (a bigint beyond
 * 2^53, or always with `safeIntegers`), REAL as a number, TEXT as a string, BLOB as a Buffer,
 * VECTOR as a Float32Array, BOOLEAN as a boolean, JSON as what JSON.parse gives.
 */
export type Value = null | number | bigint | string | boolean | Buffer | Float32Array | JsonValue;

export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

/**
 * A value a parameter takes: null or undefined (NULL), a boolean, a number (a whole number
 * binds as an INTEGER, others as a REAL), a bigint (INTEGER), a string (TEXT), a Buffer,
 * Uint8Array or ArrayBuffer (BLOB), a Float32Array or Float64Array (VECTOR), a plain object or
 * an array (JSON).
 */
export type Param =
  | null
  | undefined
  | boolean
  | number
  | bigint
  | string
  | Uint8Array
  | ArrayBuffer
  | Float32Array
  | Float64Array
  | JsonValue[]
  | { [key: string]: unknown };

/** The values of a statement's named parameters, by name (with or without `:`, `@`, `$`). */
export type NamedParams = { [name: string]: Param };

export type Row = { [column: string]: Value };

export interface RunResult {
  /** Rows the statement changed. */
  changes: number;
  /** The row id of the last row it added (0 when it added none). */
  lastInsertRowid: number | bigint;
}

export interface DatabaseOptions {
  /** Make the file if it is not there (default true). */
  create?: boolean;
  /**
   * How much memory the open database may keep: bytes, or "512M", "4G", "unlimited". Default
   * 1 GiB, or a quarter of the machine's memory where that is less.
   */
  memoryBudget?: number | bigint | string;
  /** How a new file's text is cut into terms: "zh_tw" (default) or "cjk_bigram". */
  analyzer?: string;
  /** Milliseconds a write waits for another connection's transaction (default 5000). */
  timeout?: number;
  /** Embed the rows of ASYNC retrieval indexes on a thread of the database (default true). */
  background?: boolean;
  /** Leave the file at its size when it is closed (default false). */
  keepFreePages?: boolean;
  /** Integers as bigint, whatever their size (default false). */
  safeIntegers?: boolean;
}

export interface HttpEmbedderOptions {
  /** The model name sent to the endpoint (default: the name registered). */
  model?: string;
  /** Sent as `Authorization: Bearer <key>`. */
  apiKey?: string;
  headers?: { [name: string]: string };
  /** "system" (default), "bundled", or the path of a PEM file. */
  ca?: string;
  /** Milliseconds for one call (default 120000). */
  timeout?: number;
  /** Milliseconds for the call that embeds a query's text (default 10000). */
  queryTimeout?: number;
}

/** How a retrieve() was answered. */
export interface RetrievalInfo {
  strategy: string | null;
  plan: unknown;
  eligible: number | null;
  estimated_recall: number | null;
  /** Why a query by text was answered from the text alone (its model failed). */
  fallback?: string;
}

export class QsqlError extends Error {
  /**
   * "QSQL_ERROR", "QSQL_BUSY", "QSQL_TRANSACTION", "QSQL_INTERRUPT", "QSQL_STORAGE",
   * "QSQL_CORRUPT", "QSQL_MISUSE", "QSQL_RANGE", "QSQL_INTERNAL"; a violated constraint
   * "QSQL_CONSTRAINT_UNIQUE", "QSQL_CONSTRAINT_NOTNULL", "QSQL_CONSTRAINT_CHECK",
   * "QSQL_CONSTRAINT_FOREIGNKEY", "QSQL_CONSTRAINT_DATATYPE", or "QSQL_CONSTRAINT" (a trigger's RAISE).
   */
  code: string;
  /** The number of the code as in qsql.h: the kind of a constraint above the low byte. */
  errcode: number;
}

export interface FunctionOptions {
  /** Any number of arguments (otherwise as many as the function declares). */
  varargs?: boolean;
  /** Integer arguments as bigint. */
  safeIntegers?: boolean;
  /** Accepted and not used: better-sqlite3's hints. */
  deterministic?: boolean;
  directOnly?: boolean;
}

export interface AggregateOptions<T> extends FunctionOptions {
  /** What each group's total begins as, or a function that makes it for each group. */
  start?: T | (() => T);
  /** The next total after a row (undefined keeps the total). */
  step: (total: T, ...args: Value[]) => T | void;
  /** The total without a row the window's frame let go of: it makes a window function. */
  inverse?: (total: T, ...args: Value[]) => T | void;
  /** The result of a total (without it, the total). */
  result?: (total: T) => Param;
}

/** A transaction function; the three kinds of BEGIN of better-sqlite3 are the same one here. */
export type TransactionFunction<F extends (...args: any[]) => any> = F & { deferred: F; immediate: F; exclusive: F };

export class Statement<P extends unknown[] = Param[] | [NamedParams]> {
  readonly database: Database;
  readonly source: string;
  /** Whether the statement does not write. */
  readonly readonly: boolean;
  /** Whether an iterator or an asynchronous run is using it now. */
  readonly busy: boolean;
  run(...params: P): RunResult;
  get(...params: P): Row | undefined;
  all(...params: P): Row[];
  iterate(...params: P): IterableIterator<Row>;
  runAsync(...params: P): Promise<RunResult>;
  getAsync(...params: P): Promise<Row | undefined>;
  allAsync(...params: P): Promise<Row[]>;
  /** Rows as arrays of values. */
  raw(toggle?: boolean): this;
  /** Each row as the value of its first column. */
  pluck(toggle?: boolean): this;
  safeIntegers(toggle?: boolean): this;
  info(): RetrievalInfo | null;
  finalize(): void;
}

export class Database {
  constructor(path: string, options?: DatabaseOptions);
  readonly name: string;
  readonly open: boolean;
  readonly inTransaction: boolean;
  prepare(sql: string): Statement;
  exec(sql: string): this;
  /** Run `fn` in a transaction, or in a savepoint when one is open already. */
  transaction<F extends (...args: any[]) => any>(fn: F): TransactionFunction<F>;
  /** `PRAGMA source`: its rows, or with `simple` the first value. */
  pragma(source: string, options?: { simple?: false }): Row[];
  pragma(source: string, options: { simple: true }): Value | undefined;
  /** Give SQL a JavaScript function (run in synchronous calls on this thread); null takes it back. */
  function(name: string, fn: ((...args: Value[]) => Param) | null): this;
  function(name: string, options: FunctionOptions, fn: ((...args: Value[]) => Param) | null): this;
  /** Give SQL a JavaScript aggregate (better-sqlite3's `aggregate`); null takes it back. */
  aggregate<T = unknown>(name: string, options: AggregateOptions<T> | null): this;
  /** Stop what the connection runs now, and its runs on the thread pool. */
  interrupt(): this;
  begin(): this;
  commit(): this;
  rollback(): this;
  registerHttpEmbedder(name: string, dim: number, url: string, options?: HttpEmbedderOptions): this;
  status(): JsonValue;
  checkpoint(): this;
  vacuum(): number;
  embedPending(): Row;
  retrievalIndexes(): Row[];
  close(): this;
}

/** The version of the engine, such as "0.14.0". */
export const version: string;

export default Database;
