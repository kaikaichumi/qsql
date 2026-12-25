"""reads_as_loaded.py DIR [ROUNDS]: what queries cost on rows that were loaded and are not yet
checkpointed, and on the same rows once they are in pages, beside sqlite3 (WAL).

Run it with the build under test and with the build before, in turn: the times of one build
say little, the two side by side say whether reading what a commit left in memory got slower.
The best of ROUNDS (5) is printed for each query, in milliseconds. The answers of the two
states and of sqlite3 have to be the same (`BAD: []`)."""
import os, random, sqlite3, sys, time

import qsql

work = sys.argv[1]
rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 5
os.makedirs(work)
BAD = []

CUSTOMERS, ORDERS = 20_000, 200_000
r = random.Random(7)
cities = ["台北", "新北", "桃園", "台中", "台南", "高雄", "新竹", "基隆"]
statuses = ["new", "paid", "shipped", "done", "cancelled"]
customers = [(i, f"customer {i}", r.choice(cities), r.randrange(4)) for i in range(CUSTOMERS)]
orders = [(i, r.randrange(CUSTOMERS), r.randrange(100000) / 100, r.choice(statuses), 1_700_000_000 + r.randrange(86400 * 365), None if i % 3 == 0 else f"note {i % 1000}") for i in range(ORDERS)]
ids = [r.randrange(ORDERS) for _ in range(20_000)]
SCHEMA = [
    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT NOT NULL, tier INTEGER NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL, amount REAL NOT NULL, status TEXT NOT NULL, created INTEGER NOT NULL, note TEXT)",
    "CREATE INDEX orders_customer ON orders (customer_id)",
    "CREATE INDEX orders_created ON orders (created)",
]


def best(f):
    out, took = None, float("inf")
    for _ in range(rounds):
        t = time.perf_counter()
        out = f()
        took = min(took, time.perf_counter() - t)
    return out, took * 1e3


def queries(run):
    """The answers, and the milliseconds of each query."""
    point, t_point = best(lambda: sum(len(run("SELECT * FROM orders WHERE id = ?", (i,))) for i in ids))
    lookup, t_lookup = best(lambda: round(sum(run("SELECT count(*), sum(amount) FROM orders WHERE customer_id = ?", (i % CUSTOMERS,))[0][0] for i in ids[:5000]), 2))
    span, t_span = best(lambda: sum(len(run("SELECT id, amount FROM orders WHERE created BETWEEN ? AND ? ORDER BY created LIMIT 50", (1_700_000_000 + i * 150, 1_700_000_000 + i * 150 + 86400 * 3))) for i in ids[:2000]))
    group, t_group = best(lambda: run("SELECT status, count(*), round(sum(amount), 2) FROM orders GROUP BY status ORDER BY status"))
    join, t_join = best(lambda: run("SELECT c.city, count(*), round(sum(o.amount), 2) FROM orders o JOIN customers c ON c.id = o.customer_id WHERE c.tier = 1 GROUP BY c.city ORDER BY 3 DESC LIMIT 5"))
    return (point, lookup, span, [tuple(x) for x in group], [tuple(x) for x in join]), (t_point, t_lookup, t_span, t_group, t_join)


def show(label, times, load=None):
    names = ("by key", "by index", "index range", "GROUP BY", "join")
    print(f"{label:28}" + "".join(f"  {n} {t:7.1f}" for n, t in zip(names, times)) + ("" if load is None else f"   (loaded in {load:.0f} ms)"))


# ---- qsql: in transactions of 5,000 rows, as a load does
db = qsql.connect(os.path.join(work, "q.qsql"))
for s in SCHEMA:
    db.execute(s)
t = time.perf_counter()
for rows, text in ((customers, "INSERT INTO customers VALUES (?, ?, ?, ?)"), (orders, "INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?)")):
    for i in range(0, len(rows), 5000):
        db.begin()
        db.executemany(text, rows[i:i + 5000])
        db.commit()
load = (time.perf_counter() - t) * 1e3
run = lambda sql, params=(): db.execute(sql, params).fetchall()
loaded, times = queries(run)
show(f"qsql {qsql.__version__}, as loaded", times, load)
db.checkpoint()
paged, times = queries(run)
show("qsql, after a checkpoint", times)
if loaded != paged:
    BAD.append("the answers differ once the rows are in pages")
ok = db.execute("SELECT check()").fetchone()
db.close()

# ---- sqlite3
con = sqlite3.connect(os.path.join(work, "s.db"), isolation_level=None)
con.execute("PRAGMA journal_mode = WAL")
con.execute("PRAGMA synchronous = FULL")
for s in SCHEMA:
    con.execute(s)
t = time.perf_counter()
for rows, text in ((customers, "INSERT INTO customers VALUES (?, ?, ?, ?)"), (orders, "INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?)")):
    for i in range(0, len(rows), 5000):
        con.execute("BEGIN")
        con.executemany(text, rows[i:i + 5000])
        con.execute("COMMIT")
load = (time.perf_counter() - t) * 1e3
theirs, times = queries(lambda sql, params=(): con.execute(sql, params).fetchall())
show(f"sqlite3 {sqlite3.sqlite_version} (WAL)", times, load)
con.close()
if loaded != theirs:
    BAD.append(("the answers differ from sqlite3's", [a == b for a, b in zip(loaded, theirs)]))
print("BAD:", BAD)
