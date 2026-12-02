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
- One opener per file: a second process gets `BusyError`; killing the holder (even mid
  transaction) releases the lock, leaves no lock file and loses the uncommitted rows.
  Keep a reference to the holder's connection: a discarded `qsql.connect(...)` is closed.
- qsql-server: `GET /health`, `POST /db/NAME`, SQL with `?` params, sessions
  (`X-Qsql-Session`: other session's write -> 409), `--embedder NAME=MODEL,DIM,URL` with
  `QSQL_EMBEDDER_KEY` (endpoint sees `Bearer <key>`; the key must not appear in the server's
  output), probes (malformed JSON, missing `sql`, unknown db, bad name, existing db), a
  second server or Python opening a file the server holds -> busy.

## Gotchas

- `python -I` ignores `PYTHONIOENCODING`; use `-X utf8` or Chinese output is mojibake.
- A probe that makes qsql-server start (e.g. an accepted `--embedder` value) never exits:
  use `Popen` with a timeout and kill it, and check for leftover `qsql-server.exe`
  processes afterwards (`tasklist /FI "IMAGENAME eq qsql-server.exe"`).
- The CI workflow (`.github/workflows/wheels.yml`) can only be observed after a push.
