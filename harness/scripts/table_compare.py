"""The same table workload through Python on Qsql and on SQLite (file databases; SQLite in WAL
mode): a rough reference for the numbers in engine/README.md, not a benchmark suite.

    .venv/Scripts/python.exe scripts/table_compare.py [rows]
"""
import json
import os
import random
import sqlite3
import statistics
import sys
import tempfile
import time

import qsql

N = int(sys.argv[1]) if len(sys.argv) > 1 else 300_000
d = tempfile.mkdtemp(prefix="qsql-compare-")
qp, sp = os.path.join(d, "cmp.qsql"), os.path.join(d, "cmp.sqlite")
for p in (qp, sp, sp + "-journal", sp + "-wal", sp + "-shm"):
    if os.path.exists(p):
        os.remove(p)
body = "內文" * 33
rng = random.Random(1)
rows = [(i, f"c{rng.randrange(100)}", rng.randrange(100), f"標題 {i}", body) for i in range(N)]
DDL = "CREATE TABLE items (id INTEGER PRIMARY KEY, cat TEXT, n INTEGER, title TEXT, body TEXT)"

db = qsql.Database.create(qp, 4, [])
lite = sqlite3.connect(sp, isolation_level=None)
lite.execute("PRAGMA journal_mode = WAL")


def q(sql, params=None):
    return json.loads(db.sql(sql, params))[-1]["rows"]


def s(sql, params=()):
    return lite.execute(sql, params).fetchall()


def timed(f):
    t = time.perf_counter()
    f()
    return time.perf_counter() - t


def load_q():
    db.sql(DDL)
    for start in range(0, N, 10_000):
        db.sql("BEGIN")
        for r in rows[start:start + 10_000]:
            db.sql("INSERT INTO items VALUES ($1, $2, $3, $4, $5)", list(r))
        db.sql("COMMIT")


def load_s():
    lite.execute(DDL)
    for start in range(0, N, 10_000):
        lite.execute("BEGIN")
        for r in rows[start:start + 10_000]:
            lite.execute("INSERT INTO items VALUES (?, ?, ?, ?, ?)", r)
        lite.execute("COMMIT")


def med(f, n):
    out = []
    for i in range(n):
        t = time.perf_counter()
        f(i)
        out.append(time.perf_counter() - t)
    return statistics.median(out)


print(f"rows {N}; SQLite {sqlite3.sqlite_version}; qsql {qsql.__version__}")
tq, ts = timed(load_q), timed(load_s)
print(f"insert (one statement per row, 10,000 per transaction): qsql {N / tq:,.0f} rows/s, sqlite {N / ts:,.0f} rows/s")
tq = timed(lambda: db.sql("CREATE INDEX items_cat ON items (cat, n)"))
ts = timed(lambda: lite.execute("CREATE INDEX items_cat ON items (cat, n)"))
print(f"create index: qsql {tq:.2f} s, sqlite {ts:.2f} s")
ids = [rng.randrange(N) for _ in range(3000)]
tq = med(lambda i: q("SELECT title FROM items WHERE id = $1", [ids[i]]), 3000)
ts = med(lambda i: s("SELECT title FROM items WHERE id = ?", (ids[i],)), 3000)
print(f"point lookup: qsql {tq * 1e6:.1f} us, sqlite {ts * 1e6:.1f} us")
keys = [(f"c{rng.randrange(100)}", rng.randrange(100)) for _ in range(300)]
tq = med(lambda i: q("SELECT id, title FROM items WHERE cat = $1 AND n = $2", list(keys[i])), 300)
ts = med(lambda i: s("SELECT id, title FROM items WHERE cat = ? AND n = ?", keys[i]), 300)
print(f"index lookup (about {N // 10_000} rows): qsql {tq * 1e6:.0f} us, sqlite {ts * 1e6:.0f} us")
for name, sql in [
    ("scan with a filter, two aggregates", "SELECT count(*), sum(n) FROM items WHERE n < 50"),
    ("group by 100 categories", "SELECT cat, count(*), avg(n) FROM items GROUP BY cat"),
    ("self join on the index, 1% of the rows", "SELECT count(*) FROM items a JOIN items b ON b.cat = a.cat AND b.n = a.n WHERE a.id < 100"),
    ("count of a text scan", "SELECT count(*) FROM items WHERE title LIKE '%99'"),
]:
    a, b = q(sql), s(sql)
    assert sorted(map(tuple, a)) == sorted(b), (name, a[:3], b[:3])
    tq = med(lambda i: q(sql), 3)
    ts = med(lambda i: s(sql), 3)
    print(f"{name}: qsql {tq * 1e3:.1f} ms, sqlite {ts * 1e3:.1f} ms")
db = None
lite.close()
print(f"file: qsql {os.path.getsize(qp) / 1e6:.0f} MB, sqlite {os.path.getsize(sp) / 1e6:.0f} MB")
for p in (qp, sp, sp + "-wal", sp + "-shm"):
    if os.path.exists(p):
        os.remove(p)
