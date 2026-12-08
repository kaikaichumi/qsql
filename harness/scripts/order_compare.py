"""ORDER BY with and without LIMIT through Python on Qsql and on SQLite (file databases, the
tables of `qsql-at bench relational`): a rough reference for the numbers in engine/README.md
and docs/sql.md, not a benchmark suite.

    .venv/Scripts/python.exe scripts/order_compare.py [orders]

Every query is run for at most a second and a half, three times; the median time of one
execution is printed, and whether both systems gave the same rows in the same order. To
compare two builds of Qsql, run it once in an environment with each.
"""
import os
import statistics
import sys
import tempfile
import time
from pathlib import Path

import numpy as np

from qsql_at.compare.relational import BATCH, SCHEMA, _open, make_rows

N = int(sys.argv[1]) if len(sys.argv) > 1 else 200_000
work = Path(tempfile.mkdtemp(prefix="qsql-order-"))
customers, orders = make_rows(N)
r = np.random.default_rng(2)
cust = [int(c) for c in r.integers(1, len(customers) + 1, 2000)]
starts = [int(s) for s in r.integers(1_700_000_000, 1_729_000_000, 2000)]
days3 = [(s, s + 86400 * 3) for s in starts]
# every ORDER BY ends in a column that tells the rows apart where the query does not say which
# of two equal rows comes first, so that the two systems have one right answer
QUERIES = [
    ("range of an index, in its order, LIMIT 50", "SELECT id, amount FROM orders WHERE created BETWEEN ? AND ? ORDER BY created, id LIMIT 50", days3),
    ("the same, descending", "SELECT id, amount FROM orders WHERE created BETWEEN ? AND ? ORDER BY created DESC, id DESC LIMIT 50", days3),
    ("the same range without ORDER BY, LIMIT 50", "SELECT id, amount FROM orders WHERE created BETWEEN ? AND ? LIMIT 50", days3),
    ("the latest 10 orders of a customer", "SELECT id, amount FROM orders WHERE customer_id = ? ORDER BY created DESC, id DESC LIMIT 10", [(c,) for c in cust]),
    ("the latest 20 orders, by primary key", "SELECT id, amount FROM orders ORDER BY id DESC LIMIT 20", [()] * 2000),
    ("the latest 20 orders, by an indexed column", "SELECT id, amount FROM orders ORDER BY created DESC, id DESC LIMIT 20", [()] * 2000),
    ("page 51 of that: LIMIT 20 OFFSET 1000", "SELECT id FROM orders ORDER BY created, id LIMIT 20 OFFSET 1000", [()] * 2000),
    ("page 501: LIMIT 20 OFFSET 10000", "SELECT id FROM orders ORDER BY created, id LIMIT 20 OFFSET 10000", [()] * 500),
    ("a condition that is no key, latest 20", "SELECT id FROM orders WHERE status = ? ORDER BY created DESC, id DESC LIMIT 20", [("paid",), ("returned",)] * 500),
    ("the same, no row passes (the table is read)", "SELECT id FROM orders WHERE note = ? ORDER BY created, id LIMIT 5", [("x",)] * 5),
    ("top 10 by a column without an index", "SELECT id, amount FROM orders ORDER BY amount DESC, id LIMIT 10", [()] * 5),
    ("every row by a column without an index", "SELECT id FROM orders ORDER BY amount, id", [()] * 3),
    ("every row of an index's range, by another", "SELECT id, amount FROM orders WHERE customer_id < ? ORDER BY amount DESC, id DESC", [(4000,)] * 20),
]


def measure(system: str) -> dict:
    path = work / f"order-{system}.db"
    db = _open(system, path)
    for s in SCHEMA:
        db.run(s)
    db.run("CREATE INDEX orders_customer_created ON orders (customer_id, created)")
    for i in range(0, len(customers), BATCH):
        db.many("INSERT INTO customers VALUES (?, ?, ?, ?)", customers[i:i + BATCH])
    for i in range(0, len(orders), BATCH):
        db.many("INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?)", orders[i:i + BATCH])
    out = {}
    for name, sql, params in QUERIES:
        times = []
        for _ in range(3):
            t0 = time.perf_counter()
            done = 0
            for p in params:
                db.run(sql, p)
                done += 1
                if time.perf_counter() - t0 > 1.5:
                    break
            times.append((time.perf_counter() - t0) / done)
        out[name] = (statistics.median(times) * 1000, [db.run(sql, p) for p in params[:3]])
    db.close()
    for f in os.listdir(work):
        if f.startswith(path.name):
            os.remove(work / f)
    return out


def main() -> None:
    import qsql
    import sqlite3

    res = {system: measure(system) for system in ("qsql", "sqlite-wal")}
    print(f"{N:,} orders; Qsql {qsql.__version__}, SQLite {sqlite3.sqlite_version} (WAL); milliseconds for one execution")
    print(f"{'':46s}{'Qsql':>10s}{'SQLite':>10s}  same rows")
    for name, _, _ in QUERIES:
        (q_ms, q_rows), (s_ms, s_rows) = res["qsql"][name], res["sqlite-wal"][name]
        # without ORDER BY the systems may give different rows of the range: both are right
        same = "-" if "without ORDER BY" in name else ("yes" if q_rows == s_rows else "NO")
        print(f"{name:46s}{q_ms:10.3f}{s_ms:10.3f}  {same}")


if __name__ == "__main__":
    main()
