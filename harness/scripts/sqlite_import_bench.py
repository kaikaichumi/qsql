"""Time and memory of bringing a SQLite database over (qsql.sqlite_import), beside copying the
same database with sqlite3 alone. Each copy runs in a process of its own.

    python -X utf8 scripts/sqlite_import_bench.py all DIR ROWS [ROUNDS]   # makes DIR/old.sqlite
    python -X utf8 scripts/sqlite_import_bench.py make FILE ROWS
    python -X utf8 scripts/sqlite_import_bench.py sqlite|attach|qsql FILE OUT [BUDGET]

The database: ROWS orders (an integer key, a customer, an amount, a status, a date, a note of
Chinese text; indexes on customer and date) and ROWS/10 customers (a unique e-mail).

    sqlite   a plain copy with the sqlite3 module: the same CREATE statements, the rows read and
             written 5,000 at a time, the indexes after the rows (what a person would write)
    attach   SQLite copying by itself: ATTACH and INSERT INTO ... SELECT (no Python per row)
    qsql     qsql.sqlite_import.import_sqlite: types chosen from the data, rows copied, then
             every row read back and compared; BUDGET is the new database's memory budget
             (`default`: the importer's, 64M; `unlimited`, or a size)

Memory is what the process allocated for itself (private bytes on Windows, the unique set
elsewhere) over its level just before the copy, sampled every 10 ms, and the peak Windows
reports. One line of JSON per copy; `all` prints a table of the medians.
"""
import json
import os
import random
import sqlite3
import statistics
import subprocess
import sys
import threading
import time

WORDS = ["颱風", "停班", "停課", "所得稅", "申報", "捷運", "路線", "半導體", "製程", "健保", "給付", "地震", "大學", "入學", "銀行", "利率", "電影", "棒球", "氣候", "變遷"]


def make(path, rows):
    if os.path.exists(path):
        os.remove(path)
    rnd = random.Random(1)
    con = sqlite3.connect(path)
    con.executescript(
        """
        CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT, email TEXT UNIQUE);
        CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL, amount REAL, status TEXT DEFAULT 'new',
                             created TEXT, note TEXT);
        CREATE INDEX orders_customer ON orders (customer_id);
        CREATE INDEX orders_created ON orders (created);
        """
    )
    n_customers = max(1, rows // 10)
    con.executemany("INSERT INTO customers VALUES (?, ?, ?, ?)", ((i, f"客戶{i}", rnd.choice(["台北", "台中", "高雄", "花蓮"]), f"c{i}@example.com") for i in range(1, n_customers + 1)))
    con.executemany(
        "INSERT INTO orders VALUES (?, ?, ?, ?, ?, ?)",
        (
            (i, rnd.randint(1, n_customers), round(rnd.uniform(10, 5000), 2), rnd.choice(["new", "paid", "sent"]), f"2025-{rnd.randint(1, 12):02d}-{rnd.randint(1, 28):02d}", "".join(rnd.choice(WORDS) for _ in range(rnd.randint(5, 30))))
            for i in range(1, rows + 1)
        ),
    )
    con.commit()
    con.close()


def private_bytes():
    import psutil

    info = psutil.Process().memory_info()
    return getattr(info, "private", None) or psutil.Process().memory_full_info().uss


def peak_private():
    import psutil

    return getattr(psutil.Process().memory_info(), "peak_pagefile", None)


def copy_sqlite(src, out):
    if os.path.exists(out):
        os.remove(out)
    a = sqlite3.connect(src)
    b = sqlite3.connect(out)
    schema = a.execute("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY rowid").fetchall()
    for kind, _name, sql in schema:
        if kind == "table":
            b.execute(sql)
    rows = 0
    for kind, name, _sql in schema:
        if kind != "table":
            continue
        n = len(a.execute(f'SELECT * FROM "{name}" LIMIT 0').description)
        cur = a.execute(f'SELECT * FROM "{name}"')
        insert = f'INSERT INTO "{name}" VALUES ({", ".join("?" * n)})'
        while True:
            batch = cur.fetchmany(5000)
            if not batch:
                break
            b.executemany(insert, batch)
            b.commit()
            rows += len(batch)
    for kind, _name, sql in schema:
        if kind == "index":
            b.execute(sql)
    b.commit()
    a.close()
    b.close()
    return rows


def copy_attach(src, out):
    if os.path.exists(out):
        os.remove(out)
    b = sqlite3.connect(out)
    b.execute("ATTACH ? AS old", (src,))
    schema = b.execute("SELECT type, name, sql FROM old.sqlite_master WHERE sql IS NOT NULL ORDER BY rowid").fetchall()
    rows = 0
    for kind, name, sql in schema:
        if kind == "table":
            b.execute(sql)
            rows += b.execute(f'INSERT INTO main."{name}" SELECT * FROM old."{name}"').rowcount
    for kind, _name, sql in schema:
        if kind == "index":
            b.execute(sql)
    b.commit()
    b.close()
    return rows


def copy_qsql(src, out, budget):
    from qsql import sqlite_import

    if os.path.exists(out):
        os.remove(out)
    phases = {}

    def progress(table, phase, done, total):
        phases.setdefault(phase, time.perf_counter())

    original = sqlite_import._Importer._verify
    spent = {"verify": 0.0}

    def timed(self, t):
        t0 = time.perf_counter()
        try:
            return original(self, t)
        finally:
            spent["verify"] += time.perf_counter() - t0

    sqlite_import._Importer._verify = timed
    options = {} if budget in (None, "default") else {"memory_budget": budget}
    report = sqlite_import.import_sqlite(src, out, progress=progress, **options)
    return report.rows, spent["verify"]


def one(kind, src, out, budget=None):
    import qsql  # noqa: F401  (loaded before the level is taken, as the other kinds load sqlite3)

    level = private_bytes()
    peak = [level]
    stop = threading.Event()

    def sample():
        while not stop.is_set():
            peak[0] = max(peak[0], private_bytes())
            time.sleep(0.01)

    th = threading.Thread(target=sample, daemon=True)
    th.start()
    t0 = time.perf_counter()
    verify = None
    if kind == "sqlite":
        rows = copy_sqlite(src, out)
    elif kind == "attach":
        rows = copy_attach(src, out)
    else:
        rows, verify = copy_qsql(src, out, budget)
    seconds = time.perf_counter() - t0
    stop.set()
    th.join()
    reported = peak_private()
    result = {
        "kind": kind if kind != "qsql" else f"qsql ({budget or 'default'})",
        "rows": rows,
        "seconds": round(seconds, 2),
        "verify_seconds": None if verify is None else round(verify, 2),
        "peak_mib": round((max(peak[0], reported or 0) - level) / 2**20, 1),
        "file_mib": round(os.path.getsize(out) / 2**20, 1),
    }
    print(json.dumps(result, ensure_ascii=False))


def main(argv):
    if argv[0] == "make":
        make(argv[1], int(argv[2]))
    elif argv[0] in ("sqlite", "attach", "qsql"):
        one(argv[0], argv[1], argv[2], argv[3] if len(argv) > 3 else None)
    elif argv[0] == "all":
        folder, rows = argv[1], int(argv[2])
        rounds = int(argv[3]) if len(argv) > 3 else 3
        os.makedirs(folder, exist_ok=True)
        src = os.path.join(folder, "old.sqlite")
        make(src, rows)
        print(f"{src}: {os.path.getsize(src) / 2**20:.1f} MiB, {rows:,} orders and {rows // 10:,} customers", flush=True)
        kinds = [("sqlite", None), ("attach", None), ("qsql", "default"), ("qsql", "1G")]
        results = {}
        for r in range(rounds):
            for kind, budget in kinds:
                out = os.path.join(folder, "copy." + ("sqlite" if kind != "qsql" else "qsql"))
                args = [sys.executable, "-X", "utf8", __file__, kind, src, out] + ([budget] if budget else [])
                line = subprocess.run(args, capture_output=True, text=True, check=True).stdout.strip().splitlines()[-1]
                result = json.loads(line)
                results.setdefault(result["kind"], []).append(result)
                print(line, flush=True)
        print()
        print(f"{'copy':<16} {'seconds':>8} {'of it verifying':>16} {'peak MiB':>9} {'file MiB':>9}   (medians of {rounds})")
        for kind, rs in results.items():
            verify = [x["verify_seconds"] for x in rs if x["verify_seconds"] is not None]
            print(f"{kind:<16} {statistics.median(x['seconds'] for x in rs):>8.2f} {(f'{statistics.median(verify):.2f}' if verify else '-'):>16} {statistics.median(x['peak_mib'] for x in rs):>9.1f} {statistics.median(x['file_mib'] for x in rs):>9.1f}")


if __name__ == "__main__":
    main(sys.argv[1:])
