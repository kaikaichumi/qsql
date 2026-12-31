---
name: verify
description: How to verify a Qsql change at its real surfaces (the installed Python package and the qsql-server binary), built from exactly what will be committed.
---

# Verifying a Qsql change

Surfaces: the Python package as a user installs it (`import qsql`, `qsql.connect`,
`qsql.dbapi2`, the `qsql` command), and `qsql-server` over HTTP. Internal Rust functions
are reached through one of these. Since 0.14.0 there are two more that a change to them
has to be driven through: the C interface (`engine/crates/qsql-c`, `docs/c.md`) and the
Node.js package (`bindings/node`, `docs/node.md`). `docs/check_examples.py` runs the
examples of docs/node.md when `QSQL_NODE_ADDON` names the built addon (it says so when it
skipped them); the C programs of docs/c.md are compiled and run by `cargo test -p qsql-c`.

## Build from what will be committed (not from the working tree)

```bash
V=<scratch dir>; rm -rf "$V"; mkdir -p "$V"
git checkout-index -a -f --prefix="$V/export/"         # exactly the staged files
uv venv -q --python 3.12 "$V/venv"
CARGO_TARGET_DIR="$V/target" uv pip install --python "$V/venv/Scripts/python.exe" "$V/export/engine/crates/qsql-py"
(cd "$V/export/engine" && CARGO_TARGET_DIR="$V/target" cargo build --release -p qsql-server)
```

This also proves nothing the build needs is git-ignored. About a minute each on Windows.
The installed dist-info should carry `licenses/{LICENSE,NOTICE,THIRD-PARTY.md}` and
`License-Expression: Apache-2.0`.

## Flows worth driving

- README "五分鐘上手" end to end in a temp dir: the printed scores (5.16 / 2.8 / 1.65) and
  "2 列符合條件" must match the README. Step 3 needs an embedding endpoint: run a stand-in
  OpenAI-compatible `/v1/embeddings` server (Python `http.server`, any fixed dimension) on a
  free port and pass its URL to `register_http_embedder`.
- Count what the embedding endpoint receives: N rows must cost N texts, with
  `background=True` (default) while `embed_pending()` is called, and with `background=False`.
  A doubling here once slipped past every test because the answers stay correct.
- Threads: a transaction belongs to the thread that began it; another thread's write waits
  `busy_timeout` then raises `BusyError`, its reads see committed rows without waiting.
- A thread that ends inside a transaction it opened with `begin()` (it returns, or raises):
  the next write of another thread goes through at once, threads that already wait get the
  transaction within some 50 ms and in the order they came, and nothing of that
  transaction is written. A thread that lives on (one of a `ThreadPoolExecutor`) keeps its
  transaction, and the others get `BusyError` as before. A build without this gives
  `BusyError` to every write after the thread has ended.
- Several processes on one file (0.14.0; `flows/processes.py DIR [ROUNDS] [SEED]` drives
  all of this and ends in `BAD: []`): a second process opens it, reads what the first
  committed and writes; its commit is seen by the first one's next statement; a writer
  waits for another process's transaction up to `busy_timeout` and then gets `BusyError`;
  killing a process (even mid transaction or mid commit) leaves the others going at once
  and loses only its uncommitted rows; no lock file is left. A second open in the same
  process gets `BusyError`. A 0.13.0 build and this one refuse each other's file while one
  has it. Keep a reference to the holder's connection: a discarded `qsql.connect(...)` is
  closed. The script also kills ROUNDS writers at random moments while three write, then
  wants `check()` to pass, the count of chunks to be the count of rows, no file beside
  the database, and two read-only openers at once. What it cannot reach is a process
  killed between two particular writes: `cargo test -p qsql-core --test processes` has a
  simulation for that (`QSQL_SEED`; one seed in some thousand found a commit written
  over a log link that no commit followed, which no flow at the surface ever met).
  Two more that no flow here reaches, because Windows has neither: on Linux and macOS
  the block of memory the processes share has a name that the last process to close
  takes away, so a process looks for it once it holds INIT (`Coord::attach`), when
  nobody can be closing. One that found it before had the file alone with a block
  nobody else found, and every later process was refused (`shares no memory`) while
  it stayed; and on macOS, of several processes that found the block new at the same
  moment, one gives it its length and another could end with `Invalid argument` (a
  block's length is set once there). Three tests of that program hold them: the
  simulated machine has such a name
  (`the_shared_block_is_looked_for_when_no_process_can_be_closing`, which fails here
  too when a process finds the block as early as it used to), and real processes open
  a file at the same moment and while the last one closes (on Windows those two tell
  nothing: only CI's Linux and macOS do).
- Queries against SQLite: what a query answers is SQLite's answer, so a change to the SQL
  layer is checked against SQLite itself, not against expectations written by hand.
  `cargo test -p qsql-core --test sql_golden` (answers written by SQLite 3.55.0 through
  `harness/scripts/sql_golden.py`; its last line counts what is the same, what differs
  on purpose and what is known), `qsql-at sqlfuzz --keys --joins`, `writefuzz.py`,
  `funcfuzz.py`. SQLite differs between its own versions, and Qsql answers as 3.55
  does (since 2026-12-31; ROADMAP.md has the table of what 3.49 and 3.53 answer
  otherwise: a REAL as a text, dates, `printf`, `round`, `inf`, IN with one value,
  `x.*` beside RIGHT JOIN USING). So run the fuzzers with an interpreter whose
  `sqlite3` is 3.55 first, where everything is compared, and before calling a
  difference a defect, ask the SQLite at hand which version it is. Beside an older
  one they still run to no unknown difference: `funcfuzz.py` draws what 3.55 changed
  only beside 3.55 (`NEWER`) and names what an older one answers otherwise of the
  rest (`OLDER`), `sqlfuzz.py` leaves `x.*` out of RIGHT and FULL joins by name
  there and compares texts of reals by 15 digits before 3.53 (`qsql_at/sqlfuzz.py`
  loaded by its path runs without the harness's other packages; the harness's own
  environment has 3.53). `flows/as_sqlite_355.py EXE DIR` asks the rows of that table
  at every surface, the server included. `sqlfuzz` takes numbers: `--keys 20
  --joins 20`. `writefuzz.py`: a range of seeds it has not run before is worth more than the
  same one again. 1,200 databases were at no difference, and the next 1,800 showed four
  (`outcome: None | 'no such table: main.t1'`): writes to a table of which a reference
  or a trigger names a table that was dropped, which SQLite refuses only where the
  statement checks a key it can meet a row by (`tests/sql/fkey.test`, its last block).
  Four kinds are left, all of them on such tables (ROADMAP.md). The report's left side
  is SQLite's (`outcome: SQLITE | QSQL`): a small script that runs the statements with
  each module says which, and seed 50654 was written down the wrong way round for three
  days without one. `error: 'no such table: main.t1' | 'no such table: main.t3'`, both
  refuse and name another of two tables that are gone; an `UPDATE OR REPLACE` that Qsql
  refuses and SQLite does not, where a unique index is partial or holds a generated
  column and the UPDATE sets nothing that index reads (`outcome: None | 'no such table:
  main.t1'`, seed 50654); an `UPDATE` of a key that another table refers to with `ON
  UPDATE SET NULL`, where that table's trigger names the dropped one and no row is
  changed, which SQLite refuses and Qsql does not (seed 61744); and `ALTER TABLE ...
  RENAME` of a temporary table or of its column, which Qsql refuses for a trigger in the
  file that names a dropped table and SQLite does not (seed 62288). The last two came in
  1,200 databases (61200 to 62399), the same with the build before and with both SQLite
  versions.
  `funcfuzz.py` draws `'localtime'` beside `'utc'` since its seed 9921 showed
  `julianday(' 5 ', 'utc')` as not known (it had filed every `'utc'` of a year outside
  1970 to 2037 as a difference on purpose, and did not read a number with spaces around
  it): what it files there now is a number that counts no day, where SQLite goes on from
  2000-01-01 and Qsql answers NULL. The next item is the check of the rest.
- Local time (`flows/local_time.py [MOMENTS] [SEED]`, with an interpreter of each SQLite
  version): `'localtime'` and `'utc'` beside sqlite3 in the machine's own time zone and in
  child processes under `TZ` values with summer time, half hours and the other half of the
  world. `ok` for each and `BAD: []` (6,000 moments: 114,627 answers a zone). The time zone
  is asked of the C library as SQLite asks it (`src/sql/zone.rs`; `_localtime64_s` on
  Windows, which reads `TZ` in the form `EST5EDT`: a name of three letters, so of
  `AEST-10AEDT` it reads `AES` and no hours, which is UTC with summer time, and Qsql and
  SQLite agree on that too; the script holds each zone's hours against what was meant
  since a first version drove that one for Sydney), and only about moments from 1970 to
  2038-01-18: a moment outside them is asked about as the same day of a year from 1997 to
  2003 and set back by as many years (`date.rs`, `local`), so 1900-02-28 20:00 is written
  `1900-03-01 04:00:00` eight hours east of UTC, as SQLite 3.55 writes it (up to 3.53
  SQLite wrote `1900-02-29 04:00:00`, and a year before 1 in `%Y` with three digits:
  beside 3.49 and 3.53 the script rewrites those two before it compares and says how
  many there were, 96 of 48,127 answers; the tests do the same, `_as_sqlite_does_now`
  in `tests/test_dbapi2.py`). The build before
  this (834ae64) differs in some 11,000 of them in this machine's own zone (no offset at all
  before the year 1601 on Windows) and in 66,000 to 81,000 under any `TZ` (not read
  there). This machine has no summer time and CI runs in UTC: the children under `TZ` are
  the only place where a change to this code meets one, on Windows here and on Linux and
  macOS in CI (`test_local_time_in_other_time_zones`). Left out on purpose (docs/sql.md):
  the first and the last day there is, and a number that counts no day.
- `qsql.dbapi2` beside `sqlite3`: the same script run with each module prints the same
  (rows, `description`, `rowcount`, `lastrowid`, the class and words of every exception,
  and since 0.14.0 `sqlite_errorcode`/`sqlite_errorname` of a violated constraint: 2067,
  1555, 2579, 1299, 275, 787). `tests/test_dbapi2.py` holds some hundred such
  comparisons; a new one goes there. SQLAlchemy and pandas over it:
  `tests/test_sqlalchemy_pandas.py` runs one program with each module and compares every
  step (skipped where the two are not installed; they found that a closed cursor has to
  keep its `rowcount`), and docs/sqlalchemy.md is run by `check_examples.py` where they
  are.
- A file of 0.13.0 under what 0.14.0 added: `flows/upgrade.py FIXTURE DIR` with
  `e11_clean.qsql` and with `e11_log.qsql` (queries 0.13.0 had no words for, a view, a
  trigger, a foreign key, ALTER TABLE, another process beside, `qsql.dbapi2`, `VACUUM`):
  `BAD: []`, and the sizes it prints (4,194,304 to 2,424,832 bytes; 3,702,784 to
  2,850,816).
- Bulk inserts (0.14.0: rows that come in the order of their keys are not looked for
  before they are written and lie one behind the other in what a transaction and a table
  hold in memory; a commit hands its rows to the table without copying them, and the
  entries its statements worked out for the indexes as they are, where a replay, a replica
  and another process work them out of the rows). 100,000 rows of four columns through
  `executemany`, beside sqlite3 3.49.1 on the same day (2026-12-25): without an index
  970,000 rows a second where the build before gave 600,000 (sqlite3: 1.3 to 1.4
  million); with two indexes whose values come nearly in order (`a = i * 3 % 1000`,
  `b = 'name' || i`) 550,000 where the build before gave 290,000 (sqlite3: 500,000);
  `qsql-at bench relational`, 5,000 rows a transaction with two indexes of scattered
  values, 260,000 to 340,000 (sqlite3 in WAL mode: 170,000 to 210,000). Say which data a
  figure is of, and of which day: the same builds gave half of it an hour later, with the
  machine busy. Rows that do not come in order, rows that are
  there already (`INSERT OR REPLACE`, `ON CONFLICT`), rows after a `DELETE` of the last
  ones, and AUTOINCREMENT after `sqlite_sequence` was set back must answer as before:
  `writefuzz.py` against SQLite with a build that has debug assertions on
  (`RUSTFLAGS="-C debug-assertions=on"`) asserts that no row was there where none was
  looked for, and that every index holds what the rows say after a commit handed its
  entries on (`Tables::handed_right`). `cargo test -p qsql-core --lib the_entries` holds
  the latter against a replayed log; with that flag and `--release` the whole of `cargo
  test -p qsql-core` runs about as fast as without it (`tests/vectors.rs` used to stop
  there at an overflow of its own arithmetic, and wraps on purpose now).
  `check()` holds every index of a table against its rows since then, so every flow that
  ends in `check()` asks this too.
- Reading what a commit left in memory (`flows/reads_as_loaded.py DIR`, with the build
  under test and the build before in turn): queries by key, through an index, over an
  index range, a GROUP BY and a join on 200,000 rows that were loaded and not yet
  checkpointed, then the same after `checkpoint()`, beside sqlite3. A change to what a
  table or a transaction holds in memory (`src/delta.rs`) shows here and nowhere else:
  the first version of the run of entries was searched from its middle, and reading a row
  by its key from 200,000 that had just been loaded took 1.3 times what the tree had
  taken, a row through an index 1.6 to 2 times, while every figure after a checkpoint,
  every test and `bench relational` on a busy machine said nothing. Searched from where
  the key is likely to be, the same reads take 0.8 of what the tree took (by key 44.5 to
  37 ms for 20,000, through an index 48 to 35 ms for 5,000, an index range 95 to 67 ms
  for 2,000; the engine alone, the two builds in turn three times on a quiet machine).
- qsql-server: `GET /health`, `POST /db/NAME`, SQL with `?` params, sessions
  (`X-Qsql-Session`: other session's write -> 409), `--embedder NAME=MODEL,DIM,URL` with
  `QSQL_EMBEDDER_KEY` (endpoint sees `Bearer <key>`; the key must not appear in the server's
  output), probes (malformed JSON, missing `sql`, unknown db, bad name, existing db), a
  Python opening a file the server holds reads and writes it, and the server sees those
  commits.
- A session that is gone: start the server with `--session-timeout 3`, let one session
  send `BEGIN; INSERT ...` and nothing more. Before 3 s another session's write is
  answered 409 as ever; after it the write goes through and the first session's row is
  not there. That session's next request is answered 400 (`this session's transaction was
  rolled back ...`) and is not run, the one after it is served. A session that sends a
  request every second keeps its transaction; with `--session-timeout 0` (and before this
  existed) the 409 never ends. `cargo test -p qsql-server` holds this.
- A model that fails: give the stand-in endpoint modes (503, 429, 401, 500, 400 or 500 for
  texts holding a marker, a budget of requests before 429, never answering) and count
  requests. No answer (503, 429, not reached): one request per `embed_pending()`, nothing
  marked as failed, also when it starts in the middle of a round. Failing for everything
  (401, 500): five (the batch, three texts, the word `hello`). Rejected texts must be marked
  and never keep the others waiting: few, nearly all of a batch, whole batches of them at
  the head of the queue, one alone, wherever they sit, and with a program that opens the
  file, calls `embed_pending()` once and closes it.
- Queries while the model fails: with no `mode`, answered from the text alone
  (`Result.fallback` says why); with `mode => 'hybrid'` an error. After no answer the next
  queries must not reach the endpoint for a second (count requests), and a rejected query
  text (400) must not stop the next query from asking. An endpoint that never answers: the
  first query takes `query_timeout` (default 10 s; `QSQL_EMBEDDER_QUERY_TIMEOUT` on the
  server), the next ones nothing, and other requests on the server's database are answered
  again after that. A synchronous write still waits `timeout`. Also from several threads at
  once: six queries that get no answer together must leave the pause at one second (1.1 s
  later exactly one request reaches the endpoint; once each failure doubled the pause and
  none did for 30 s). Known and not a failure: while a query waits for the model, other
  threads' writes, and reads that start after such a write, wait with it.
- A commit the model fails (synchronous index), in every calling style: a single statement,
  `executemany`, `with db.transaction()`, `begin()`/`commit()`, and on the server a request
  without `X-Qsql-Session` holding `BEGIN ... COMMIT`. Check `db.in_transaction` and that a
  later write works: only a transaction the caller opened may stay open, and the message
  must say what became of it.
- ORDER BY along a key: on a table with an index on `created`, `EXPLAIN SELECT ... WHERE
  created BETWEEN ? AND ? ORDER BY created LIMIT 50` must say `the rows come in the order
  asked for: 50 read, nothing to sort` and have no `sort:` step; `ORDER BY created DESC`
  adds `from the last entry down`; `LIMIT 20 OFFSET 1000` says `1000 passed over, 20
  read`; `ORDER BY id DESC LIMIT 3` without a condition says `read in the order of the
  primary key`; an order no key holds says `sort: the first 10 of N row(s) kept`. The
  rows must be the ones the same query gives after `DROP INDEX`, in the same order: rows
  equal in every ORDER BY value come by primary key, the greater first when the last key
  is DESC. Check it with uncommitted changes in a transaction and over the server too (the
  steps of EXPLAIN are the rows of the result there). A build without this (0.13.0) gives
  the same rows for a query whose ORDER BY tells every row apart, and takes time in
  proportion to the rows that pass: `harness/scripts/order_compare.py` shows both (a range
  of an index with LIMIT 50: 0.04 ms against 1.5 ms; the latest 20 rows of 200,000 by
  primary key: 0.011 ms against 72 ms; every row sorted by a column without an index:
  170 ms against 240), and `qsql-at bench relational` its "index range + ORDER BY + LIMIT
  50" line (some 23,000 a second against 700). A walk along an index that is given up
  must stay cheap: `WHERE note = ? ORDER BY created DESC LIMIT 5` with no row that passes
  says `given up after 2624 entries` on that table and takes what the table scan takes
  (within 3 ms of 0.13.0); with LIMIT 1 it reads 13,056 entries and some 6 ms more.
  `qsql-at sqlfuzz` against SQLite must stay at no difference.
  The check that would have found a wrong answer: every ordered query compared with rows
  kept and sorted outside the database (random conditions, keys, directions, NULL
  placements, LIMIT and OFFSET; a table with a key, one without, one with a key of two
  columns), with the rows in pages, in a transaction's uncommitted changes, after
  ROLLBACK, committed over the pages, after the file is opened again (the server: killed
  and started), after a checkpoint, with the indexes dropped (the same answers as with
  them), under a `memory_budget` of 3 MB, and from four threads while a fifth writes.
  0.13.0 fails it on rows equal in every key, and on nothing once the key is spelled out
  in every ORDER BY; a file goes back and forth between the two builds with the same
  answers.
- A file that gets smaller (`VACUUM`, `db.vacuum()`, and by itself when it is closed): a
  table of some hundred rows of 30 KB, three quarters of them deleted, `checkpoint()`.
  `db.vacuum()` returns exactly what `os.path.getsize` lost, more than half the file,
  and that also without the `checkpoint()`: with the changes still in the log it writes
  them into pages first, and what it returns is counted from before that (a build that
  counted from after it said 7.7 MB for a file that lost 3.4, and 21 KB for a replica's
  file that had got 1.7 MB longer; a file that comes out longer gives 0). A
  second `VACUUM` in SQL gives one row `freed_bytes` of 0, and no `vacuum()` ever leaves
  a file longer than it found it: try a new empty file, one with fifty short rows, one
  filled once with nothing deleted, each several times in a row (a build before this was
  settled left a new file one page longer, and a file of 4,000 rows nine pages longer the
  second time: it wrote the blobs of pages that were merely not full again, every time).
  What dies inside shared pages comes back too, by `VACUUM` only: rows of 2 to 6 KiB,
  `vacuum()`, every second row deleted, close and open (few pages are free, the file has
  not shrunk), `vacuum()`: more than a third smaller, and while it runs up to half as
  large again (131 MB: 202 MB at most, then 81; killed there it stays at the larger size
  until the next `vacuum()`). With a transaction open, its
  uncommitted row is there afterwards and commits. A file opened with
  `keep_free_pages=True` keeps its size when closed; without it a file of which a tenth
  or more (and 256 KiB) is free is smaller after the `close()` of a session that wrote to
  it (one row will do), and opening and closing it again changes nothing. A session that
  only read leaves it as it is (its own item below). Sizes that held: `bench relational` leaves a file of 28.2 MB (61.5 MB
  with 0.13.0, SQLite 22.7), its nine speeds within the noise of one build over three
  alternating rounds; a file of 1.1 GB with every second row of 16 KB deleted closes in
  1.5 s to 589 MB and `vacuum()` takes 1.4 s to 534 MB; a close with nothing to move
  takes under 0.1 s. Kill the process at a dozen moments of a `vacuum()` (a child that
  prints a line before it starts; the parent sleeps and kills): every time the file
  opens, the sums over the table are the same, `check()` passes and the next `vacuum()`
  reaches the size an undisturbed one does. One `vacuum()` settles the file: a second one
  right after it returns 0, at every size (the first build with `VACUUM` gave 3 pages
  more the second time, and some files went back and forth between two lengths). A file
  a killed process left (commits in the log, no checkpoint), opened and `vacuum()` at
  once: it works and the answers are the same (that first build said `corrupt record blob
  ... checksum mismatch` and the connection was of no use afterwards; the file itself was
  untouched). A build without any of this: `VACUUM` is a syntax error and `Connection`
  has no `vacuum`.
  At the server: `VACUUM` is answered 200 with `freed_bytes` equal to what the file under
  `--data-dir` lost, also while another session holds a transaction (no 409; that
  transaction then commits). The server never closes a file in order (it is stopped by
  ending the process), so nothing but `VACUUM` makes its files smaller; after a kill
  the next server finds the small file whole. A primary with `--log-retain` and a
  replica, each sent `VACUUM`: each file loses what `freed_bytes` says (the primary's
  keeps the log it retains), the replica has the primary's rows again some 100 ms after
  the next commit, and `SELECT check()` passes on both. Send it again after more commits
  have arrived and no `CHECKPOINT`: compare `freed_bytes` with the length of the file
  before and after every time, here above all.
- The log does not keep a file large (0.14.0: its segment is one page in a new file and
  after every compaction, twice as long each time one is full, a megabyte at most; until
  then every segment was a megabyte). A new database is 64 KiB right after
  `qsql.connect` (65,588 bytes: four pages and the head of the log's page, a file ends
  where its last page was written to; 1,072 KiB before), fifty short rows closed 96 KiB (1,104), a retrieval
  index over three rows 240 KiB (1,248). 6,000 single-row updates of 700 bytes into the
  file of fifty rows: 4.4 MB while it is open, 128 KiB once it is closed (1,136 before),
  and `vacuum()` then gives 0. The defect this came from: fill a table (200, 2,000,
  12,000 rows of 3 KB), `vacuum()`, update some hundred rows so that the log moves on,
  add 0 to 120 rows of 3 or 20 KB, `vacuum()`. What `status()["storage"]` then shows free
  (`pages - used_pages`) must be no more than `used_pages / 64` and a dozen pages, and
  the next `vacuum()` must give 0 because nothing is left, not because nothing can move:
  the build before left 38 to 85 pages there in 29 of these 42 cases, after every
  `vacuum()`, and said 0 (64 of 143 pages, 75 of 265, 85 of 908; it found no 64 free
  pages in a row for the log's segment before the place where the file could end).
  Commits take what they took, on both builds in turn: the first ones into a new file
  2,300 a second, after a bulk load 2,200; so do building and querying the 20,000
  passages, and peak memory of converting the 491.5 MB file (555 MB without a budget, 88
  MB with one of 48). Known and not failures: a blob of several pages that finds no room
  in a row in a small, broken-up file stays where it is and some tens of pages behind it
  stay free (7 of 10,985 compactions of the power-loss soak, 39 pages the most; 873 and
  147 before); a file of a few dozen pages keeps up to ten pages free, which is what the
  next checkpoint takes; a primary that retains log may be 32 bytes longer after a
  `VACUUM` that had only the log to move (`freed_bytes` 0); after commits that are only
  in the log a `VACUUM` may leave a file longer and say 0, as before.
- A session that only read leaves the file as it is. Take the bytes before and after
  (`hashlib`, or `read_bytes()` on a small file): open with the default options, query
  (tables, `retrieve()` by text and by vector, `check()`, a transaction that is rolled
  back), close. The same bytes, whatever is free in the file: one with a megabyte of log
  segment and nothing else to give; one of which three quarters are free pages (rows
  deleted by a session with `keep_free_pages=True`); files the engine of 0.13.0 wrote (a
  program linked against it: 50 to 3,000 rows, 1.1 to 7.9 MB, 2 to 66 pages free; the
  491.5 MB one; `tests/data/e11_clean.qsql`, a fifth of it free), which 0.13.0 opens
  afterwards as before. The next session that writes one row closes to the small file
  (1,152 to 128 KiB, 7.9 to 4.3 MB)
  and 0.13.0 refuses it from then on. Two kinds of session that only queried write all
  the same, and the documentation says so: one that found a log to replay (the file was
  not closed in order), and one that asked for approximate search (`FETCH APPROX`: what
  the background searches measured is saved at close; the 491.5 MB file of 0.13.0 came
  out 370 MB and this version's). The build before made every file smaller at close of
  which a tenth was free, whoever closed it: the 0.13.0 file with 66 of 239 pages free
  came out 1.7 MB and converted after a session that had only read, and
  `e11_clean.qsql` 4.1 MB. Sessions to try, each on a file most of which is free: open
  and close, queries, `check()`, EXPLAIN, a transaction rolled back, a statement that
  fails, four threads reading, a memory budget (the same bytes each); one row, one row
  in a transaction, DDL, `checkpoint()` alone, and two connections of which one writes
  (19 MB to 1.7 once the last one closes); a write with `keep_free_pages=True` (the
  size it had). A commit that changed nothing is no write either: `BEGIN; SELECT;
  COMMIT`, a transaction with nothing in it, a DELETE or UPDATE that finds no row,
  `CREATE TABLE IF NOT EXISTS` of a table that is there. Time 300 of each against the
  SELECT alone and read `status()["storage"]["wal_bytes_since_checkpoint"]` around them:
  some 7 µs each and no byte of log, where an UPDATE of one row takes 440 µs and 45
  bytes (the build before: 500 µs and a frame of 25 bytes for every one of them, and a
  session of nothing else had its file made smaller, or converted, when it closed).
  The number of the commit stays what it was. Over the server the same statements in a
  session and without one are answered as before. A log the build before left with such
  frames in it (a process killed after inserts with a DELETE of nothing and a committed
  SELECT between them: `status()["csn"]` 131 for 50 changes) is replayed to the same
  number and rows, and the build before replays the log of this one (51).
- A file of an earlier version (0.14.0 changed the format to `qsql-e14/1`: long rows keep
  only their rest in the blob, the rows of the terms lie in arrays by size, a chunk's term
  list is delta varints). `engine/crates/qsql-core/tests/data/e11_clean.qsql` is a file
  the engine of 0.13.0 wrote (`make/make_e11_fixture.rs` beside it printed what 0.13.0
  answered; the Python test of this flow holds the answers), `e11_log.qsql` the same left
  without a checkpoint. For a larger one, link a program against `engine/crates/qsql-core`
  of `git archive v0.13.0` (a `CARGO_TARGET_DIR` of its own). With a copy of such a file:
  opened, read and closed, it is the same bytes (0.13.0 still opens it; with the default
  options too, see the item above); `status()["storage"]["older_layouts"]` is `True`; `vacuum()` returns what
  the file lost, `older_layouts` is `False`, every answer is what it was (text, vector,
  hybrid with their scores, sums over a table with long rows), the next `vacuum()` gives
  0, and after closing and opening it is the same again; then write to it. Sizes that
  held: 20,000 passages with vectors of 1024 and a retrieval index, 491.5 MB as 0.13.0
  left it, 296.8 MB after 1.3 s of `vacuum()` and 615.6 MB at most on the way (a file
  without free pages: 359.3 to 292.8, 505.0 on the way, measured while a segment of the
  log was still a megabyte); made by this build 292.9 MB
  (text and index alone 98.9, 180.1 with 0.13.0); building it and querying it take what
  they took (alternate the builds). Kill the process during that `vacuum()` at a dozen
  moments: the file opens, answers the same, says `older_layouts` `True` or `False` (eight
  and four of twelve on the 491.5 MB file), and the next `vacuum()` leaves `False` and the
  size an undisturbed one reaches. The other way round must fail and say why: a
  program linked against 0.13.0 on a file this build has written gives `this file's
  snapshot format is version 14; this Qsql reads up to version 11` and leaves the file
  byte for byte. At the server: `VACUUM` over HTTP does the same to a file under
  `--data-dir`, and a replica started from a copy of the primary's file has to be the
  same version. Files of a few pages come out some pages longer in the new layouts (five
  arrays with a page each that is not full): compare sizes on files of megabytes.
- A slowdown of a few percent in a short query does not show in `bench relational`, and
  hardly in time at all: two builds of the same source differed by 2 to 5% in lookups by
  primary key (where the code lies in the program does that). A count told what time
  could not: link the builds into one program (path dependencies on copies of
  `qsql-core` with different version numbers; `#[global_allocator]` left in one copy,
  which counts the calls) and compare the allocations and reallocations of one execution.
  After the change above a block without ORDER BY had one reallocation more than 0.13.0
  (3 against 2 for `SELECT amount FROM o WHERE id = ?`: 146,700 against 149,900 a second
  through Python, the new build behind in nine runs of ten); it has 2 again, and no query
  without ORDER BY may have more than 0.13.0 had.
- Memory. Measure what the process allocated for itself (`PagefileUsage` of
  `K32GetProcessMemoryInfo`, "private bytes"), not its working set: a script that reads
  its vectors from a memory-mapped `.npy` has every page it touched counted in the
  working set (60,000 vectors of 2048: 490 MB more), which is what the comparison of
  2026-12-02 measured for every system. Take the level after the script's own data is
  loaded and before `qsql.connect`, sample every 20 ms from a thread, and print
  `status()["storage"]` beside it (`pool_pages` * 16 KiB, `resident_bytes`). With the
  comparison's passages and vectors (`eval/build/passages.all.jsonl`,
  `eval/vectors/nemotron-1b.passages.npy`, the first 60,000; the table and index of
  `harness/src/qsql_at/compare/systems.py`), `memory_budget` 192 MiB:
  loading in transactions of 5,000 rows, the first one takes the process to 314 to 317
  MiB over its level and the whole load to 479 to 494 (the build before: 466 and 565 to
  572), in 55 to 64 s (57 to 69); in transactions of 1,000 rows 289 (330 to 335) in 20 s.
  The file is 1,608 MiB. Asking it the comparison's queries (lexical, dense exact and
  approximate, both hybrids, `WHERE bucket < 1 / 10 / 50`, 100 or 10 rows each) leaves
  the engine's own count at 169 MiB every time (pool 156, the rest 13) and the process
  somewhere above it, differently from run to run: 189 to 195 MiB over its level
  throughout one day (202 at the most), 199 to 236 in four runs of another (254 at the
  most; this build and the one before alike); one query that returns 970,000 rows goes
  to 251 to 270. Without a budget the same queries end at 1,800 to 1,900 MiB, with 4 GiB
  at 1,230 to 1,300, with 512 MiB at 490 to 550. So a figure of the process says
  something about a change only beside the other build's figure of the same hour.
  And read it a second after anything large was freed (the last commit of a load, a large
  result, a close): until then it shows what Windows has not taken back yet, 150 to 180
  MiB after a commit of 5,000 rows in most runs and nothing in others, on every build
  (sampled every 100 ms it falls 0.2 to 0.9 s after the load, whether the process rests
  or queries). `flows/memory_after.py` prints both readings beside the engine's count,
  for 60,000 passages in transactions of 5,000 under 192 MiB: loaded, 210 to 386 MiB at
  once and 199 to 200 settled (the engine 168: resident 21, pool 146; the build before
  kept the buffers its postings are sorted in: resident 68, pool 106); after 20,000 rows
  with their vectors were fetched and let go, 167 to 380 and 40 (the build before: 87);
  closed, 37 and 13. `budget_compare.py` prints both readings too. A call that makes
  Windows give it back at once (`HeapSetInformation`, `HeapOptimizeResources`) was tried
  and left out: after every commit of 1,000 rows it made a load 2 to 4% longer, after
  every answer of 4 MiB it made the server's answers 15 to 20% later.
  What a transaction takes does not depend on the budget: tell the two apart by loading
  with another size of transaction. `cargo test -p qsql-core --test memory` holds the
  engine's part (a commit of 9.7 MB of rows: 47.8 MB at the most, the same in every
  run, and once it is checkpointed nothing more than before it; 53.3 MB and 13.6 left
  behind before those buffers were given back at the end of a commit, 82.0 before that).
  A load far below the budget is another matter: no checkpoint happens during it (one is
  due at 64 MiB of log, or when what waits for it is more than a quarter of the budget),
  so the text index of everything loaded stays in memory as it is while it can change.
  `flows/small_load.py` with the first 8,000 passages, 256 numbers of each vector,
  transactions of 5,000 and no budget named: the first commit takes 169 to 180 MiB over
  the level before it, the load 202 to 210 at the most, and it leaves the engine at
  `resident` 139.4 MiB (the build before: 184 to 222, 242 to 250, 168.4); with `novec`
  179 to 183 at the most and `resident` 121.1 (227 to 237 and 150.1), for 9.6 MiB of
  text. The file is the same either way (35.5 MiB open, 85.7 closed): write one with
  each build and compare the bytes, they differ in some 60 of the first page, as two
  runs of one build do. `checkpoint()` then takes 0.3 to 0.7 s and leaves the process
  some 39 MiB over its level (`resident` 13), 74 after 400 queries. Loads and small
  commits take what they took (8,000 passages 1.05 to 1.17 s on both; 60,000 with
  vectors of 2048 28 s; commits of 20, 100 and 200 rows within 4% either way over six
  alternating rounds, which is what that measure gives). `cargo test -p qsql-core
  --test memory_text` holds the engine's part: a commit of 3.6 MB of text takes 79.4 MB
  at the most and leaves 62.1 until the checkpoint, the same in every run (116.0 and
  77.2 before, which fails it).
  Since a database that pauses is checkpointed (`src/db/idle.rs`: a second without a
  commit or a statement, and more than 4 MiB waiting), the script's own pauses change
  what it prints: two checkpoints by the end of the first transaction, the first commit
  134 MiB over the level before it, 192 at the most, `resident` 7.2 MiB once the load
  has settled, the file 84.6 MiB open and 67.1 closed, the load in 1.05 s (2026-12-21).
- The budget a database has when none is named (0.14.0: a gibibyte, a quarter of the
  machine's memory where that is less; before, none at all). `qsql.connect(path)` and
  `status()["storage"]["memory_budget"]`: `qsql.default_memory_budget()`, 1073741824 on a
  machine of 4 GiB or more. `memory_budget="unlimited"` gives `None`; `"64MB"`, `" 1.5g "`,
  `"268435456"` and a number give their bytes; `"lots"`, `"2T"`, `""`, `"1.5"`, `-1`,
  `1.5` and `True` raise `InvalidError`, which names the ways to write one. A second
  `connect` to the open file with the default written out in bytes is one more connection
  to the same database; with `"unlimited"` it is refused, and the message shows both
  budgets. The server: its first line ends in `memory budget of a database 1024 MiB` (or
  the size given, or `unlimited`), `GET /db/NAME/status` shows `storage.memory_budget` for
  every database it makes, and `--memory-budget lots` ends it with code 2 and the ways to
  write one. A build before this takes a number only (a string is a `TypeError`, the
  server panics on `64M`) and says `None` without one.
  What the default costs is measured by `harness/scripts/budget_compare.py` (`load`, then
  `query` in another process; `unlimited`, `4G`, `default`, `512M`, `192M` in turn,
  twice): 60,000 passages with vectors of 2048 load in 26 to 28 s by default and 25 s
  unlimited (the process 1,270 and 1,190 MiB at the most); three passes of its queries
  leave the process at 552 MiB by default and with `4G`, 950 unlimited, 484 to 492 with
  `512M`, 222 to 228 with `192M`; lexical 0.60 to 0.64 ms by default against 0.52 to 0.55
  unlimited, dense 4.6 against 4.4 to 4.5, hybrid 5.1 to 5.3 against 4.8 to 5.1 (`192M`:
  0.71 to 0.78, 11, 11). On 20,000 passages with vectors of 1024, loaded and queried by
  one process: 188 to 204 MiB against 275 to 302 (the lower figures of each on one day,
  the higher on another), lexical top 10 0.09 ms against 0.07, opening 25 to 29 ms
  against 36 to 42. `qsql-at bench relational` gives the same nine speeds either way
  (wrap `qsql.connect` to pass `memory_budget="unlimited"` for the other side).
  A budget must change no answer: some hundred queries on the 60,000 passages (text,
  vector, both, with filters, a join with the table, ranges of the key, `GROUP BY`,
  `check()`; vectors that are in the file and vectors that are not), each in a process
  of its own with no budget named, `unlimited`, `4G`, `192M`, `24M` and `4M`, and by the
  build before: the same rows with the same scores every time, and the file the same
  bytes afterwards. Logs go both ways too: the flow of "What a commit writes into the
  log" with the writer under one budget and the opener under another (`unlimited` and
  `8M` each way, this build's default against the build before with none), and the
  servers of the two builds as primary and replica with different budgets.
- What a commit writes into the log (0.14.0 writes it from the commit's own data, through
  a type of borrowed fields beside the one replay decodes). A child process of one build
  writes every kind of operation and prints its answers, is killed with the commits still
  in the log, and another build opens the file: tables with long rows; an index whose
  model is asked in the background (`background=False` and `embed_pending()`; a stand-in
  endpoint in the child that answers 400 for texts with a marker, so that some chunks
  fail; `REFRESH RETRIEVAL INDEX`, and they fail again); one with given vectors; one
  with a model at commit that is rebuilt (`REBUILD`, `SWITCH`, `ROLLBACK`, `SWITCH`,
  `DROP GENERATION 1`); `ACL` and `FILTER` columns, with an `UPDATE` of the groups alone,
  of a filter value alone, and of the text; `SET MEMBERSHIP`; `SET FUSION PROFILE` on an
  index, for the database, and `NONE`; deletes; an index and its table dropped. Both
  directions between this build and the one before, and this build with itself: the
  number of the commit (51), the bytes of log replayed (1,543,423, equal on both
  builds; 1,462,601 since a table's vectors lie apart from its rows, and a build before
  that, d68be44, opens no file this one wrote: `this file holds chunks written by a
  newer Qsql`. This build replays the 1,543,423 of that one with the same answers), `retrieval_indexes()` (chunks, with vectors, waiting, failed: 186, 181, 0, 5)
  and every answer are what the writer printed, `check()` passes, a row written after
  the replay is found, and the same after closing and opening. The files two killed
  writers leave have the same length and differ in some 180 bytes in 40 places, between
  two runs of one build just as between the two builds. The same between servers: a
  primary of one build and a replica of the other, each way round.
- A load that is killed: transactions of 1,500 rows with vectors of 256 under a budget
  of 24 MiB, the process killed 0.05 to 2.3 s after it began, a dozen times. Each time
  the file holds whole transactions only (count, sum of the keys and of the lengths of
  the texts), the last row is the nearest to its own vector, `check()` passes, and a
  second process loads on from there to the end.
- A primary that is stopped and started (a server is stopped by ending its process, so
  every restart is this): `flows/primary_replica.py PRIMARY.exe REPLICA.exe DIR - -` runs a
  primary with `--log-retain` and a replica from a copy of its file, writes, sends
  `VACUUM`, ends the primary and starts it, writes one row and waits for the replica to
  have it, then the same with the replica ended and started. `BAD: []` with this build on
  both sides, with budgets of `8M` and `unlimited`, and with a replica of the build
  before. With a primary of a build before the fix the replica never gets the row, and
  a replica of this build then prints `the primary is at csn 127 and hands out nothing
  after csn 126`, once for every commit it stays at and from the second such answer in
  a row (a primary of 0.13.0 with more than a megabyte of log behind it gets the same
  line from it; with less the replica follows that primary through the restart).
  `flows/log_after_restart.py EXE DIR rows,checkpoint,rows`
  asks the primary itself (`GET /db/kb/log?after=N` before the kill, after the start,
  after one more commit): after the start it must hand out the frames since its last
  checkpoint and every new one, and say `retained: false` for what lay before that
  checkpoint (`rows,checkpoint` and `after` two below it). A build before the fix says
  `retained: true` with no frame to everything; 0.13.0 does so once the database has
  written more than a megabyte of log in its life (`big` instead of `rows`), and gets it
  right before that, which is why no small test saw it. Steps after a `/` are taken
  after the start: with `rows,checkpoint,rows/vacuum` the frames since the checkpoint
  are still handed out after the `VACUUM` (they are in segments it moved).
  `flows/restart_under_load.py PRIMARY.exe REPLICA.exe DIR 12 1` ends the primary while
  four clients write, a dozen times: every row that was answered for is there, and the
  replica either answers as the primary does or has ended with code 2, behind the
  primary's last checkpoint (the script asks the primary where that is). With a
  checkpoint every 256 KiB of log, as the script sets it, 15 of 28 restarts were
  followed and 13 needed a new copy; with the default of 64 MiB (a sixth argument of
  `67108864`) 12 of 12 were followed. A primary before the fix: `runs on without what
  the primary has`, or the replica ends on `log frame 511 does not follow 347` (that
  primary handed out frames with a gap).
  `flows/log_beside_background.py PRIMARY.exe REPLICA.exe DIR 30` writes into a table
  with an ASYNC index, so that the background thread commits beside the requests: every
  answer about the log names the commit its frames lead to, and the replica, pulling
  every millisecond, says nothing and ends where the primary is. (It shows no
  difference from the build before, whose answer could name a later commit: 2,282
  answers in 20 s and none did. The window is some microseconds.)
  What the kept log costs: a primary with `--log-retain` that replayed 2.3 MB of log is
  7.3 MB after `VACUUM` where the build before left 4.2 (it kept none of that log, and
  no replica could go on); `freed_bytes` is what the file lost every time. Without
  `--log-retain`, and in the Python package, a file a killed writer left comes out at
  the same sizes and page counts as with the build before, whatever is done first
  (read, `vacuum()`, one row, `checkpoint()`, a row with `keep_free_pages=True`). Known
  and older than this: after `VACUUM` a primary that keeps log has free pages left in
  the file (79 of 446 there, 144 of 766 in a primary that was never stopped), and the
  next `VACUUM` gives 0.
  `cargo test -p qsql-server --test replica` holds four things: the replica that goes
  on through four restarts; the one whose copy is older than the primary's checkpoint,
  which ends with code 2 and `copy the file again` within seconds instead of running
  on; and, before a stand-in primary that answers "ahead of you, and no frame", the
  replica that says nothing after one such answer, says it once after several, and
  goes on when the true answers come again.
  The fourth: a replica whose own port is taken prints `serve: ...` and ends with code
  1, as a primary does (until 0.14.0 it went on pulling the log, and nothing could ask
  it anything). Start one on a port something listens on to see it.
  A replica that has commits its primary lacks (the primary's file was put back to an
  older one) is answered 400, `the log after commit 31 was asked for, and this database
  is at commit 21`, and prints that at every pull; the build before answered it with no
  frame, and it ran on in silence.
- `docs/check_examples.py` runs every example of the documentation; for docs/server.md it
  starts `engine/target/release/qsql-server` unless `QSQL_SERVER_EXE` names another: set it
  to the build under test, or the examples run against whatever was built there last.

## Flow scripts

`flows/` beside this file holds the scripts of the flows that are driven again and again.
Each takes the build under test as an argument (a `python.exe` of a virtual environment,
or a `qsql-server.exe`) and work directories that do not exist yet; none knows a path.

| Script | What it drives |
|---|---|
| `readme_quickstart.py DIR` | README "五分鐘上手" with a stand-in embedding endpoint, and what the endpoint receives |
| `python_surface.py DIR` | threads and their transactions, ORDER BY along a key, `VACUUM`, a session that only read, bulk inserts beside `sqlite3` (it prints the speeds; measure them with nothing else running) |
| `model_fails.py DIR` | a model that gives no answer, rejects texts, fails a query or a commit; the texts a chunked index sends |
| `server_surface.py EXE DIR` | probes, `:name` parameters, violated constraints (400), settings of a session (foreign keys are on until a session turns them off), the embedder's key, a Python process beside the server |
| `budget_python.py` | every way of naming a memory budget in `qsql.connect`, and what is refused |
| `budget_server.py EXE DIR` | `--memory-budget`: the first line, `status`, the exit code of a bad size |
| `same_answers.py FILE VECTORS.npy ROWS OUT.json BUDGET`, `same_answers_diff.py` | some hundred queries on the file `harness/scripts/budget_compare.py load` made, written to JSON; then compared between budgets and builds |
| `log_kinds.py FILE WRITER_PYTHON WRITER_BUDGET OPENER_BUDGET` | every kind of logged operation written by a child that is killed, replayed by the build that runs the script |
| `memory_after.py FILE PASSAGES.jsonl VECTORS.npy ROWS BUDGET ROWS_A_TRANSACTION` | what the process holds after a load, a large result and a close, at once and settled, beside the engine's count (needs numpy and psutil) |
| `small_load.py FILE PASSAGES.jsonl VECTORS.npy ROWS DIM ROWS_A_TRANSACTION [BUDGET] [novec]` | a load far below the budget, transaction by transaction: what each commit takes, what stays until a checkpoint, and what `checkpoint()` gives back (needs numpy and psutil) |
| `lexical_edges.py DIR FIXTURES OUT.json` | commits of more chunks than a batch holds, one row of 68,000 chunks, very frequent terms, rows without a term, files of 0.13.0 written to and vacuumed; run it with two builds and `cmp` what they wrote |
| `kill_load.py DIR` | a load killed at a dozen moments (`KILL_BUDGET` for the loader) |
| `processes.py DIR [ROUNDS] [SEED]` | several processes on one file: reads and writes across them, a held transaction, writers killed at random |
| `unix_typecheck.py REPO DIR [TARGET]` | no flow: type-checks the Unix half of `store/coord.rs`, which Windows does not compile, for an installed Unix target |
| `upgrade.py FIXTURE DIR` | a file of 0.13.0 under what this version added, then `VACUUM` |
| `as_sqlite_355.py [EXE DIR]` | what SQLite's versions answer differently (a REAL as a text, dates, `printf`, `inf`, IN, `x.*`, an upsert's `excluded`), asked through `qsql.connect`, `qsql.dbapi2` and the server, and of `sqlite3` where it is 3.55 |
| `local_time.py [MOMENTS] [SEED]` | `'localtime'` and `'utc'` beside sqlite3, in the machine's time zone and in children under other `TZ` values: run it with each SQLite version |
| `reads_as_loaded.py DIR [ROUNDS]` | queries on rows that were loaded and not yet checkpointed, and after a checkpoint, beside sqlite3: run it with two builds in turn |
| `primary_replica.py PRIMARY REPLICA DIR BUDGET BUDGET` | sessions, probes, a Python process that reads and writes beside the server, a replica that follows, `VACUUM`, both killed and started |
| `log_after_restart.py EXE DIR STEPS` | what a primary hands out of its log around a kill |
| `restart_under_load.py PRIMARY REPLICA DIR [ROUNDS] [SEED] [CHECKPOINT_BYTES]` | a primary ended while clients write, round after round, and what becomes of its replica |
| `log_beside_background.py PRIMARY REPLICA DIR [SECONDS]` | the answers about the log, and a replica, while the background thread commits |
| `relational_budget.py`, `retrieval_budget.py` | the relational benchmark and a small retrieval database under a budget (need the harness's environment) |

A budget of `-` names none. Run them with `-X utf8`.

## Gotchas

- `python -I` ignores `PYTHONIOENCODING`; use `-X utf8` or Chinese output is mojibake.
- The scratch directory does not outlive a session of several days: on 2026-12-14 every
  file in it older than that morning was gone in the middle of a run (the builds of both
  commits, every flow script, the files of 0.13.0), and the first sign was a flow that
  failed for no reason of its own (a child that could not start, so the parent opened a
  new empty file and found no table). When a flow fails, check first that the build
  under test still imports. Then export the staged files again (`git write-tree` says
  whether they are the same) and go on from there. Since then the scripts are kept in
  `flows/`; a script written for one run and worth running again goes there with the
  change it was written for.
- A probe that makes qsql-server start (e.g. an accepted `--embedder` value) never exits:
  use `Popen` with a timeout and kill it, and check for leftover `qsql-server.exe`
  processes afterwards (`tasklist /FI "IMAGENAME eq qsql-server.exe"`).
- The CI workflow (`.github/workflows/wheels.yml`) can only be observed after a push, and
  it is the only place where three things are run at all, so a push that follows a change
  to them is watched to its end (`gh run watch`, then `--log-failed` of each job). The
  first push of 0.14.0's work (2026-12-22) failed in every job for reasons no run on
  this machine could show:
  - macOS: nothing here compiles for it. `libc`'s types differ there (`F_RDLCK` is a
    `c_short`, a `c_int` on Linux): code under `#[cfg(unix)]` gives such a number its
    type itself (`store/coord.rs`, `RDLCK`). `flows/unix_typecheck.py REPO DIR` at
    least type-checks the Unix half of that file here, its Linux arms and its other
    arms, for an installed Android target. And a test that passed five runs in a row
    failed the sixth (2026-12-31, `writers_in_eight_processes_take_turns`: eight
    processes open a file nobody has, and one got `Invalid argument`): a job that
    fails there in a test of several processes is read before it is run again.
  - The time zone: CI runs in UTC, this machine does not. A statement of `tests/sql`
    whose answer depends on it (`'utc'`, `'localtime'` shown as a time) is right here and
    wrong there: write it as a comparison that holds anywhere
    (`datetime(x, 'utc') = datetime(y, 'utc')`); `test_local_time_is_the_machines`
    compares the conversions themselves with `sqlite3` in the same process.
  - SQLite: every job compares with the `sqlite3` of the Python it runs, and they are not
    the same one. On 2026-12-30: 3.55.0 on Linux under Python 3.13 (the 3.13.18 that uv
    installs there), 3.50.4 under the other Pythons that uv installs, 3.43.2 under the
    Python 3.9 of macOS; the wheel jobs print it before each test run, and so does the
    header of a pytest run (`tests/conftest.py`). 3.55 answers otherwise than 3.49 to
    3.53 in some thirty corners (the table is in ROADMAP.md), and Qsql answers as 3.55
    does. So a test that compares with `sqlite3` has to hold beside every one of them:
    it compares what all versions answer alike, or asks `sqlite3.sqlite_version_info`
    first. 85145e0 passed everything here and failed on Linux in CI, on a 29th of
    February that 3.55 writes as the 1st of March. To have 3.55 at hand, take the Python
    3.13.18 of python-build-standalone (its release 20261215; a uv that does not know
    that version yet does not install it, the archive of the release does), make a
    virtual environment of it and run the tests, `funcfuzz` and `sql_golden.py` on a
    copy of `tests/sql` with it.
- A build of another commit for a before/after comparison needs its own `CARGO_TARGET_DIR`:
  with a shared one cargo took the other copy's artifacts for fresh, and "before" ran the
  new code (same numbers on both sides is the sign).
- A child started through the `Scripts/python.exe` of another virtual environment may
  live on after `kill()` (that file can be a launcher of the interpreter): the file it
  holds then stays busy. Kill the tree (`taskkill /F /T /PID`), and wait until the file
  opens.
- To read what qsql-server printed, send its output to a file: after
  `communicate(timeout=...)` has timed out the pipe cannot be read any more.
- Writes take turns in the order they asked (`src/fair.rs`, `begin`). In the Python package
  that shows as the order of waiting threads: one thread holds a transaction, eight others
  start a write 30 ms apart; after its commit they must get the transaction in the order
  they began to wait, in every round (a build without it: in no round of 45). What a
  writer without a pause makes another one wait measures the same with or without it at
  both surfaces on Windows (Python threads already take turns through the interpreter's
  lock, HTTP round trips space the server's clients); `cargo test -p qsql-core --test
  threads` holds that part, and fails on a build without it. Check at the surfaces that
  nothing got slower (32 clients writing at once: 1,800 to 2,000 rows a second together).
  One place was slower by it: qsql-server, eight clients writing without a pause into a
  table with an ASYNC index whose endpoint answers at once, about 7% fewer rows (the
  background thread's commits get their turn). The background thread's pause (next item)
  took that back.
- Once the background thread has caught up with the writers it waits 10 ms before it looks
  for more chunks (`GATHER`, `Core::embed_round`), unless a generation is being built or
  waits for its switch. At the server, eight clients writing for 3 s into an ASYNC index
  whose endpoint answers at once: the endpoint must get as many texts as rows were
  written, in some 220 requests (without the pause 1,700), and the rows written are some
  3,900 (without it 3,700; medians of seven alternating runs); with 32 clients some 5,700
  (4,300). In the Python package, one thread writing for 2 s beside the background
  thread: some 4,100 rows in 160 requests (2,900 in 1,440). REBUILD, a burst of writes
  from 32 clients and SWITCH asked every 10 ms: it switches some 45 ms after the burst
  ends, as without the pause (the pause is off while a generation is built). How many
  attempts that takes says nothing: it grows with the rows there are to embed. Compare
  it with the same number of rows on both builds, and over twenty runs: one run of eight
  took 271 ms and the medians were equal.
- What the pause costs is how soon a row's vector is there while writes keep coming. In
  the Python package, from the commit until `retrieval_indexes()[0]["pending"]` is 0, with
  an endpoint that answers at once: a write alone 2 ms (as without the pause); writes 3
  to 12 ms apart, median 8 ms and at most 20 (without it 1.7 and 2.4); writes 0 to 30 ms
  apart, median 2 ms and at most 26. More than 10 ms because a wait of 10 ms takes 10.5
  to 16 ms on Windows. Poll with a sleep of 0.2 ms between the calls: a poll that spins
  keeps the interpreter's lock from the stand-in endpoint, and every build then shows 4 ms
  and more.
- The numbers of rows above are of one day. On another day the same machine gave 3,500
  and 3,700 for eight clients, 4,100 and 5,450 for 32, 2,700 and 3,950 in the Python
  package: what holds is the relation between the two builds run in turn.
- A server is listening when it has printed `qsql-server listening on`, not when a
  connection to its port is accepted: whatever listens there accepts it. The replica
  test failed once in CI on Linux (`Connection refused` from a server that had been
  waited for, and nothing in the log to say which, or what it had printed); that test
  picked its ports by binding port 0 and letting go, long before the replica's was
  used and across the primary's restarts, while the other tests of the program did
  the same, and a replica that could not listen ran on. What fits is one test given
  the port of another (Linux draws from some 7,000), talking to that one's server
  until it was stopped; it could not be shown. The test now hands every port out
  once, waits for the server's own line, and prints what a server said when a request
  to it fails; a server's output goes to a file for that, as said above.
- `bindings/node/build/qsql.node` is built by hand (`node scripts/build.js` in
  `bindings/node`) and is in no commit: the Python tests run docs/node.md with whatever
  lies there, and one from before the last change to `engine/crates/qsql-node` fails them
  (`TypeError: native.aggregate is not a function`). An export has none, and skips them.
- `cargo test` links qsql-server again: give it a `CARGO_TARGET_DIR` of its own, or it
  fails with "failed to remove file ... qsql-server.exe" while a probe has that server
  running, and replaces the program the flows were driven with.
- The Python tests (`engine/crates/qsql-py/tests`) skip docs/server.md when no server is
  built beside them, which is the case in an export: set `QSQL_SERVER_EXE`, and 24 pass
  instead of 23 with one skipped.
- The harness tests need the harness's own environment (`harness/.venv`). To run them
  against the build under test without installing into it: copy the installed `qsql`
  folder alone into an empty directory, put that directory and the export's `harness/src`
  first on `PYTHONPATH`, and check `qsql.__file__` before trusting the result (33 pass,
  3 skipped for PostgreSQL).
- Throughput of one build differs by some 10% between runs. Compare medians of several
  runs that alternate between the builds: three runs once showed 9% that twelve did not.
- A stand-in endpoint that answers at once was asked some 600 times a second by the
  background thread of builds before its pause (now some 75 times), a connection each
  (Python's `http.server` closes after every answer). About ten such runs of an older
  build within two minutes use up the ports of Windows (`WinError 10048`), and a probe
  whose output is filtered then prints nothing: pause between the runs.
- Request counts over rejected texts differ by one between runs of the same build, and
  that is not a change: the texts tried alone start at a place drawn at every opening of
  the file, and when all of them are rejected the word `hello` is one more request (bad,
  bad, good, bad: 5 or 6). What must not differ is how many end up embedded, failed and
  waiting.
