"""Plain relational SQL, Qsql against SQLite: the same statements, the same rows, from Python,
each system in a process of its own.

    qsql-at bench relational [--rows 200000]

Both are used with their defaults, where a commit is on disk when it returns (Qsql always;
SQLite's default rollback journal with synchronous = FULL). SQLite in WAL mode (still
synchronous = FULL, so still durable) is the common tuning and runs as a third column. Every
query's answer is compared between the systems; a difference is reported, not hidden.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

import numpy as np

from .systems import disk_bytes, remove

SCHEMA = [
    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT NOT NULL, tier INTEGER NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL, amount REAL NOT NULL, status TEXT NOT NULL, created INTEGER NOT NULL, note TEXT)",
    "CREATE INDEX orders_customer ON orders (customer_id)",
    "CREATE INDEX orders_created ON orders (created)",
]
CITIES = ["臺北", "新北", "桃園", "臺中", "臺南", "高雄", "基隆", "新竹", "嘉義", "宜蘭", "花蓮", "臺東"]
STATUS = ["paid", "shipped", "delivered", "returned", "cancelled"]
BATCH = 5000


def make_rows(n_orders: int, seed: int = 1):
    r = np.random.default_rng(seed)
    n_cust = max(100, n_orders // 10)
    customers = [(i + 1, f"客戶{i + 1:06d}", CITIES[int(r.integers(len(CITIES)))], int(r.integers(1, 4))) for i in range(n_cust)]
    cust = r.integers(1, n_cust + 1, n_orders)
    amount = np.round(r.gamma(2.0, 600.0, n_orders), 2)
    status = r.integers(0, len(STATUS), n_orders)
    created = np.sort(r.integers(1_700_000_000, 1_730_000_000, n_orders))
    orders = [(i + 1, int(cust[i]), float(amount[i]), STATUS[int(status[i])], int(created[i]), f"訂單備註 {i + 1}：請於上班時間送達") for i in range(n_orders)]
    return customers, orders


class Sqlite:
    def __init__(self, path: Path, wal: bool):
        import sqlite3

        self.c = sqlite3.connect(str(path), isolation_level=None)
        if wal:
            self.c.execute("PRAGMA journal_mode = wal")

    def run(self, sql, params=()):
        return self.c.execute(sql, params).fetchall()

    def many(self, sql, rows):
        self.c.execute("BEGIN")
        self.c.executemany(sql, rows)
        self.c.execute("COMMIT")

    def close(self):
        self.c.close()

    def info(self):
        import sqlite3

        return {"sqlite": sqlite3.sqlite_version, "journal_mode": self.c.execute("PRAGMA journal_mode").fetchone()[0],
                "synchronous": self.c.execute("PRAGMA synchronous").fetchone()[0]}


class Qsql:
    def __init__(self, path: Path):
        import qsql

        self.db = qsql.connect(str(path))

    def run(self, sql, params=()):
        return [tuple(r) for r in self.db.execute(sql, params)]

    def many(self, sql, rows):
        self.db.executemany(sql, rows)

    def close(self):
        self.db.close()

    def info(self):
        import qsql

        return {"qsql": qsql.__version__}


def _open(system: str, path: Path):
    return Qsql(path) if system == "qsql" else Sqlite(path, wal=system == "sqlite-wal")


def one(system: str, n_orders: int, work: Path) -> dict:
    work.mkdir(parents=True, exist_ok=True)
    path = work / f"rel-{system}.db"
    remove(path)
    customers, orders = make_rows(n_orders)
    r = np.random.default_rng(2)
    out: dict = {"system": system, "orders": n_orders, "customers": len(customers), "ops": {}, "answers": {}}

    def timed(name, fn, n_ops):
        t0 = time.perf_counter()
        ans = fn()
        dt = time.perf_counter() - t0
        out["ops"][name] = {"seconds": dt, "ops": n_ops, "ops_per_s": n_ops / dt if dt else None, "ms_per_op": dt * 1000 / n_ops}
        return ans

    db = _open(system, path)
    out["info"] = db.info()
    for s in SCHEMA:
        db.run(s)

    def bulk():
        for i in range(0, len(customers), BATCH):
            db.many("INSERT INTO customers VALUES (?, ?, ?, ?)", customers[i:i + BATCH])
        for i in range(0, len(orders), BATCH):
            db.many("INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?)", orders[i:i + BATCH])

    timed("bulk insert (5,000 rows per transaction)", bulk, len(customers) + len(orders))

    extra = [(n_orders + 1 + i, int(r.integers(1, len(customers) + 1)), 100.0 + i, "paid", 1_730_000_000 + i, "單筆寫入") for i in range(300)]
    timed("single-row insert, one commit each", lambda: [db.run("INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?)", row) for row in extra], len(extra))

    ids = r.integers(1, n_orders + 1, 20000)
    out["answers"]["point"] = timed("point select by primary key", lambda: sum(len(db.run("SELECT * FROM orders WHERE id = ?", (int(i),))) for i in ids), len(ids))

    cust = r.integers(1, len(customers) + 1, 5000)
    out["answers"]["by_customer"] = timed("indexed lookup + aggregate (customer_id = ?)",
                                         lambda: round(sum(db.run("SELECT count(*), sum(amount) FROM orders WHERE customer_id = ?", (int(c),))[0][0] for c in cust), 2), len(cust))

    starts = r.integers(1_700_000_000, 1_729_000_000, 2000)
    out["answers"]["range"] = timed("index range + ORDER BY + LIMIT 50",
                                    lambda: sum(len(db.run("SELECT id, amount FROM orders WHERE created BETWEEN ? AND ? ORDER BY created LIMIT 50", (int(s), int(s) + 86400 * 3))) for s in starts), len(starts))

    out["answers"]["group"] = timed("full scan GROUP BY", lambda: [db.run("SELECT status, count(*), round(sum(amount), 2) FROM orders GROUP BY status ORDER BY status") for _ in range(10)][-1], 10)

    out["answers"]["join"] = timed("join + filter + GROUP BY + ORDER BY", lambda: [db.run(
        "SELECT c.city, count(*), round(sum(o.amount), 2) FROM orders o JOIN customers c ON c.id = o.customer_id "
        "WHERE c.tier = 1 GROUP BY c.city ORDER BY 3 DESC LIMIT 5") for _ in range(10)][-1], 10)

    upd = [(STATUS[int(x) % len(STATUS)], int(i)) for x, i in zip(r.integers(0, 5, 20000), r.integers(1, n_orders + 1, 20000))]
    timed("update by primary key (20,000 in one transaction)", lambda: db.many("UPDATE orders SET status = ? WHERE id = ?", upd), len(upd))

    cutoff = 1_703_000_000
    timed("delete a range (about 10% of orders)", lambda: db.run("DELETE FROM orders WHERE created < ?", (cutoff,)), 1)
    out["answers"]["after"] = db.run("SELECT count(*), round(sum(amount), 2) FROM orders")
    db.close()
    out["bytes"] = disk_bytes(path)
    t0 = time.perf_counter()
    db = _open(system, path)
    first = db.run("SELECT count(*) FROM orders WHERE customer_id = ?", (1,))
    out["reopen_first_query_ms"] = (time.perf_counter() - t0) * 1000
    db.close()
    out["answers"]["reopened"] = first
    remove(path)
    return out


def run(n_orders: int, out_dir: str) -> dict:
    out = Path(out_dir)
    res = {}
    for system in ("qsql", "sqlite", "sqlite-wal"):
        path = out / "results" / f"relational-{system}.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        print(f"[{time.strftime('%H:%M:%S')}] relational {system} ...", flush=True)
        subprocess.run([sys.executable, "-X", "utf8", "-W", "ignore", "-m", "qsql_at.compare.relational", system, str(n_orders), str(out / "work"), str(path)], check=True)
        res[system] = json.loads(path.read_text(encoding="utf-8"))
    base = res["sqlite"]["answers"]
    for system, r in res.items():
        r["same_answers_as_sqlite"] = {k: json.dumps(v) == json.dumps(base[k]) for k, v in r["answers"].items()}
        (out / "results" / f"relational-{system}.json").write_text(json.dumps(r, ensure_ascii=False, indent=1), encoding="utf-8")
        print(system, {k: round(v["ops_per_s"] or 0, 1) for k, v in r["ops"].items()}, r["same_answers_as_sqlite"], flush=True)
    return res


if __name__ == "__main__":
    system, n, work, out_json = sys.argv[1:5]
    res = one(system, int(n), Path(work))
    Path(out_json).write_text(json.dumps(res, ensure_ascii=False, indent=1, default=float), encoding="utf-8")
