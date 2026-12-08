---
name: verify
description: How to verify a Qsql change at its real surfaces (the installed Python package and the qsql-server binary), built from exactly what will be committed.
---

# Verifying a Qsql change

Surfaces: the Python package as a user installs it (`import qsql`, `qsql.connect`), and
`qsql-server` over HTTP. Internal Rust functions are reached through one of these.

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
- One opener per file: a second process gets `BusyError`; killing the holder (even mid
  transaction) releases the lock, leaves no lock file and loses the uncommitted rows.
  Keep a reference to the holder's connection: a discarded `qsql.connect(...)` is closed.
- qsql-server: `GET /health`, `POST /db/NAME`, SQL with `?` params, sessions
  (`X-Qsql-Session`: other session's write -> 409), `--embedder NAME=MODEL,DIM,URL` with
  `QSQL_EMBEDDER_KEY` (endpoint sees `Bearer <key>`; the key must not appear in the server's
  output), probes (malformed JSON, missing `sql`, unknown db, bad name, existing db), a
  second server or Python opening a file the server holds -> busy.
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
- `docs/check_examples.py` runs every example of the documentation; for docs/server.md it
  starts `engine/target/release/qsql-server` unless `QSQL_SERVER_EXE` names another: set it
  to the build under test, or the examples run against whatever was built there last.

## Gotchas

- `python -I` ignores `PYTHONIOENCODING`; use `-X utf8` or Chinese output is mojibake.
- A probe that makes qsql-server start (e.g. an accepted `--embedder` value) never exits:
  use `Popen` with a timeout and kill it, and check for leftover `qsql-server.exe`
  processes afterwards (`tasklist /FI "IMAGENAME eq qsql-server.exe"`).
- The CI workflow (`.github/workflows/wheels.yml`) can only be observed after a push.
- A build of another commit for a before/after comparison needs its own `CARGO_TARGET_DIR`:
  with a shared one cargo took the other copy's artifacts for fresh, and "before" ran the
  new code (same numbers on both sides is the sign).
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
- `cargo test` links qsql-server again: give it a `CARGO_TARGET_DIR` of its own, or it
  fails with "failed to remove file ... qsql-server.exe" while a probe has that server
  running, and replaces the program the flows were driven with.
- The Python tests (`engine/crates/qsql-py/tests`) skip docs/server.md when no server is
  built beside them, which is the case in an export: set `QSQL_SERVER_EXE`, and 21 pass
  instead of 20 with one skipped.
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
