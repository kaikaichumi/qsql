"""python_surface.py DIR: threads and their transactions, ORDER BY along a key (EXPLAIN and the
rows, beside sqlite3), VACUUM, a session that only read, read_only, bulk inserts beside sqlite3."""
import hashlib, os, sqlite3, sys, threading, time
from concurrent.futures import ThreadPoolExecutor

import qsql
from qsql import dbapi2

work = sys.argv[1]
os.makedirs(work)
BAD = []


def want(name, ok, shown=None):
    if not ok:
        BAD.append((name, shown))
    print(("ok  " if ok else "BAD ") + name, "" if shown is None else shown)


def sha(p):
    return hashlib.sha256(open(p, "rb").read()).hexdigest()


# ---- threads
p = os.path.join(work, "threads.qsql")
db = qsql.connect(p, busy_timeout=0.4)
want("a new database is 64 KiB (four pages and the head of the log)", os.path.getsize(p) // 1024 == 64, os.path.getsize(p))
db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
db.execute("INSERT INTO t VALUES (1, 'a')")
db.begin()
db.execute("INSERT INTO t VALUES (2, 'b')")
out = {}


def other():
    t0 = time.perf_counter()
    out["read"] = db.execute("SELECT count(*) FROM t").scalar()
    out["read_s"] = time.perf_counter() - t0
    t0 = time.perf_counter()
    try:
        db.execute("INSERT INTO t VALUES (3, 'c')")
        out["write"] = "went through"
    except qsql.BusyError as e:
        out["write"] = "BusyError"
    out["write_s"] = time.perf_counter() - t0


th = threading.Thread(target=other)
th.start()
th.join()
want("another thread reads committed rows without waiting", out["read"] == 1 and out["read_s"] < 0.2, out)
want("another thread's write waits busy_timeout, then BusyError", out["write"] == "BusyError" and 0.35 < out["write_s"] < 1.5)
db.commit()
want("the owner's commit", db.execute("SELECT count(*) FROM t").scalar() == 2)


# a thread that ends inside its transaction
def ends():
    db.begin()
    db.execute("INSERT INTO t VALUES (10, 'lost')")


th = threading.Thread(target=ends)
th.start()
th.join()
t0 = time.perf_counter()
db.execute("INSERT INTO t VALUES (11, 'after')")
took = time.perf_counter() - t0
ids = [r[0] for r in db.execute("SELECT id FROM t ORDER BY id")]
want("a write after a thread ended in its transaction goes through at once", took < 0.2 and ids == [1, 2, 11], (round(took, 3), ids))

# a thread of a pool that lives on keeps its transaction
pool = ThreadPoolExecutor(1)


def holds():
    db.begin()
    db.execute("INSERT INTO t VALUES (20, 'held')")


pool.submit(holds).result()
try:
    db.execute("INSERT INTO t VALUES (21, 'x')")
    got = "went through"
except qsql.BusyError:
    got = "BusyError"
want("a pooled thread that lives on keeps its transaction", got == "BusyError", got)
pool.submit(db.rollback).result()
pool.shutdown()
db.execute("INSERT INTO t VALUES (21, 'x')")
want("after its rollback the write works", [r[0] for r in db.execute("SELECT id FROM t ORDER BY id")] == [1, 2, 11, 21])

# a second open in this process is one more connection
again = qsql.connect(p)
want("a second connect in the process is the same database", again.raw is db.raw)
again.close()
db.close()

# ---- ORDER BY along a key
p = os.path.join(work, "order.qsql")
db = qsql.connect(p)
db.execute("CREATE TABLE e (id INTEGER PRIMARY KEY, created INTEGER, note TEXT)")
db.execute("CREATE INDEX e_created ON e (created)")
db.executemany("INSERT INTO e VALUES (?, ?, ?)", [(i, (i * 7919) % 5000, f"n{i % 13}") for i in range(20000)])


def plan(sql, args=()):
    return "\n".join(str(r[0]) for r in db.execute("EXPLAIN " + sql, args))


q = "SELECT id, created FROM e WHERE created BETWEEN ? AND ? ORDER BY created LIMIT 50"
pl = plan(q, (100, 900))
want("range + ORDER BY + LIMIT: nothing to sort", "the rows come in the order asked for: 50 read, nothing to sort" in pl and "sort:" not in pl, pl if "nothing to sort" not in pl else None)
pl = plan(q.replace("ORDER BY created", "ORDER BY created DESC"), (100, 900))
want("DESC: from the last entry down", "from the last entry down" in pl, None if "from the last entry down" in pl else pl)
pl = plan("SELECT id FROM e WHERE created BETWEEN ? AND ? ORDER BY created LIMIT 20 OFFSET 1000", (0, 4999))
want("OFFSET: 1000 passed over, 20 read", "1000 passed over, 20 read" in pl, None if "1000 passed over" in pl else pl)
pl = plan("SELECT id FROM e ORDER BY id DESC LIMIT 3")
want("by primary key", "read in the order of the primary key" in pl, None if "primary key" in pl else pl)
pl = plan("SELECT id FROM e ORDER BY note, id LIMIT 10")
want("an order no key holds sorts", "sort: the first 10 of" in pl, None if "sort: the first 10" in pl else pl)
qs = [
    ("SELECT id, created FROM e WHERE created BETWEEN 100 AND 900 ORDER BY created LIMIT 50", ()),
    ("SELECT id, created FROM e WHERE created BETWEEN 100 AND 900 ORDER BY created DESC LIMIT 50", ()),
    ("SELECT id, created FROM e WHERE created BETWEEN 0 AND 4999 ORDER BY created LIMIT 20 OFFSET 1000", ()),
    ("SELECT id FROM e ORDER BY id DESC LIMIT 3", ()),
]
with_index = [[tuple(r) for r in db.execute(s, a)] for s, a in qs]
lite = sqlite3.connect(":memory:")
lite.execute("CREATE TABLE e (id INTEGER PRIMARY KEY, created INTEGER, note TEXT)")
lite.executemany("INSERT INTO e VALUES (?, ?, ?)", [(i, (i * 7919) % 5000, f"n{i % 13}") for i in range(20000)])
db.execute("DROP INDEX e_created")
without = [[tuple(r) for r in db.execute(s, a)] for s, a in qs]
want("the same rows in the same order after DROP INDEX", with_index == without)
# rows equal in created come by primary key: spell that out for SQLite
spelled = [s.replace("ORDER BY created DESC", "ORDER BY created DESC, id DESC").replace("ORDER BY created LIMIT", "ORDER BY created, id LIMIT") for s, _ in qs]
want("and they are SQLite's rows", with_index == [lite.execute(s).fetchall() for s in spelled])
db.close()

# ---- a file that gets smaller
p = os.path.join(work, "vac.qsql")
db = qsql.connect(p, keep_free_pages=True)
db.execute("CREATE TABLE big (id INTEGER PRIMARY KEY, body TEXT)")
db.executemany("INSERT INTO big VALUES (?, ?)", [(i, chr(65 + i % 26) * 30000) for i in range(300)])
db.execute("DELETE FROM big WHERE id % 4 <> 0")
total = db.execute("SELECT count(*), sum(length(body)) FROM big").fetchone()
before = os.path.getsize(p)
freed = db.vacuum()
after = os.path.getsize(p)
want("vacuum() returns what the file lost, more than half", freed == before - after and freed > before / 2, (before, after, freed))
r = db.execute("VACUUM").fetchone()
want("a second VACUUM gives 0", tuple(r) == (0,) and os.path.getsize(p) == after, tuple(r))
want("the rows are the same", tuple(db.execute("SELECT count(*), sum(length(body)) FROM big").fetchone()) == tuple(total))
db.begin()
db.execute("INSERT INTO big VALUES (100001, 'open')")
db.vacuum()
db.commit()
want("an open transaction survives a vacuum", db.execute("SELECT body FROM big WHERE id = 100001").scalar() == "open")
want("check()", db.execute("SELECT check()").scalar() is not None)
db.close()

# a new empty file never gets longer by vacuum
p2 = os.path.join(work, "empty.qsql")
d = qsql.connect(p2)
sizes = [os.path.getsize(p2)]
for _ in range(3):
    d.vacuum()
    sizes.append(os.path.getsize(p2))
d.close()
want("vacuum() of an empty file leaves its length", len(set(sizes)) == 1, sizes)

# ---- a session that only read leaves the file as it is
h = sha(p)
d = qsql.connect(p)
d.execute("SELECT count(*), max(length(body)) FROM big").fetchone()
d.execute("SELECT check()").fetchone()
d.begin()
d.execute("SELECT 1").fetchone()
d.rollback()
d.execute("DELETE FROM big WHERE id = -5")
d.execute("CREATE TABLE IF NOT EXISTS big (id INTEGER PRIMARY KEY, body TEXT)")
d.close()
want("a session that only read leaves the same bytes", sha(p) == h)
d = qsql.connect(p, read_only=True)
try:
    d.execute("INSERT INTO big VALUES (-1, 'x')")
    got = "written"
except qsql.InvalidError:
    got = "InvalidError"
d.close()
want("read_only refuses a write and leaves the bytes", got == "InvalidError" and sha(p) == h, got)

# ---- bulk inserts
N = 100000
rows = [(i, i * 3 % 1000, f"name{i}", i * 0.5) for i in range(N)]


def load(mod, path, indexes):
    con = mod.connect(path)
    con.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c REAL)")
    if indexes:
        con.execute("CREATE INDEX t_a ON t (a)")
        con.execute("CREATE INDEX t_b ON t (b)")
    t0 = time.perf_counter()
    con.executemany("INSERT INTO t VALUES (?, ?, ?, ?)", rows)
    con.commit()
    took = time.perf_counter() - t0
    got = con.execute("SELECT count(*), sum(a), sum(c), max(b) FROM t").fetchone()
    con.close()
    return N / took, tuple(got)


for indexes in (False, True):
    best = {}
    answers = set()
    for r in range(3):
        for name, mod in (("sqlite3", sqlite3), ("qsql.dbapi2", dbapi2)):
            path = os.path.join(work, f"bulk_{name}_{indexes}_{r}.db")
            rate, got = load(mod, path, indexes)
            answers.add(got)
            best[name] = max(best.get(name, 0), rate)
    print(f"   bulk insert, {'two indexes' if indexes else 'no index'}: " + ", ".join(f"{k} {v:,.0f} rows/s" for k, v in best.items()))
    want("bulk insert answers agree with sqlite3", len(answers) == 1, answers if len(answers) > 1 else None)

# rows not in key order, rows that are there already, after a DELETE of the last ones
for name, mod in (("sqlite3", sqlite3), ("qsql.dbapi2", dbapi2)):
    con = mod.connect(os.path.join(work, f"order_{name}.db"))
    con.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
    con.execute("CREATE TABLE s (id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT)")
    con.executemany("INSERT INTO t VALUES (?, ?)", [(i, "a") for i in (5, 3, 9, 1, 7)])
    con.executemany("INSERT OR REPLACE INTO t VALUES (?, ?)", [(i, "b") for i in (9, 10, 3, 11)])
    con.executemany("INSERT INTO t VALUES (?, ?) ON CONFLICT (id) DO UPDATE SET v = v || excluded.v", [(i, "c") for i in (11, 12, 1)])
    con.execute("DELETE FROM t WHERE id >= 11")
    con.executemany("INSERT INTO t (v) VALUES (?)", [("d",), ("e",)])
    con.executemany("INSERT INTO s (v) VALUES (?)", [("x",), ("y",), ("z",)])
    con.execute("DELETE FROM s WHERE id = 3")
    con.execute("INSERT INTO s (v) VALUES ('w')")
    con.execute("UPDATE sqlite_sequence SET seq = 1 WHERE name = 's'")
    try:
        con.execute("INSERT INTO s (v) VALUES ('v')")
        err = None
    except Exception as e:
        err = type(e).__name__ + ": " + str(e)
    try:
        con.executemany("INSERT INTO t VALUES (?, ?)", [(20, "f"), (21, "g"), (20, "h")])
    except Exception as e:
        err = (err, type(e).__name__ + ": " + str(e))
    con.commit()
    got = (con.execute("SELECT * FROM t ORDER BY id").fetchall(), con.execute("SELECT * FROM s ORDER BY id").fetchall(), err)
    con.close()
    if name == "sqlite3":
        exp = got
    else:
        want("keys out of order, replaced, deleted, AUTOINCREMENT: as sqlite3", got == exp, None if got == exp else (got, exp))

print("BAD:", BAD)
