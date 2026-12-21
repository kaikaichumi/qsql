"""Several processes on one file, as the documentation promises it (docs/operations.md, "檔案").

    python -X utf8 processes.py DIR [ROUNDS] [SEED]

Run it with the python.exe of the build under test; DIR must not exist. It starts children
of the same interpreter and prints `BAD: []` when everything held:

1. a reader in another process sees a commit with its next statement, and never waits for a
   writer's open transaction;
2. three writers at once: every row that was acknowledged is there, none twice, and a writer
   that finds another one's transaction open waits `busy_timeout` and then gets BusyError;
3. a process killed in the middle of a transaction, and one killed while it commits again
   and again (ROUNDS times, at random moments): the others go on at once, what the dead
   one had been told was committed is there, nothing of its open transaction is, no lock
   file is left, and `check()` passes;
4. `PRAGMA data_version` changes for a process when another one commits;
5. the file opened read-only by two processes at once, and then nobody can open it to write.
"""
import os
import random
import subprocess
import sys
import time
from pathlib import Path

import qsql

WRITER = r"""
import sys, time, qsql
path, name, rows, pause = sys.argv[1], sys.argv[2], int(sys.argv[3]), float(sys.argv[4])
db = qsql.connect(path, busy_timeout=20)
print("ready", flush=True)
for i in range(rows):
    db.execute("INSERT INTO t (who, n, body) VALUES (?, ?, ?)", (name, i, f"{name} 寫的第 {i} 列"))
    print("acked", i, flush=True)
    if pause:
        time.sleep(pause)
db.close()
print("done", flush=True)
"""

HOLDER = r"""
import sys, time, qsql
db = qsql.connect(sys.argv[1], busy_timeout=20)
db.execute("INSERT INTO t (who, n, body) VALUES ('holder', 0, '提交了的')")
db.begin()
db.execute("INSERT INTO t (who, n, body) VALUES ('holder', 1, '沒有提交的')")
print("holding", flush=True)
time.sleep(600)
"""

READER = r"""
import sys, qsql
db = qsql.connect(sys.argv[1], read_only=True)
print(db.execute("SELECT count(*) FROM t").scalar(), flush=True)
sys.stdin.readline()
"""


def child(code, *args, **kw):
    return subprocess.Popen([sys.executable, "-X", "utf8", "-c", code, *map(str, args)], stdout=subprocess.PIPE, stdin=subprocess.PIPE, text=True, encoding="utf-8", **kw)


def line(p):
    return p.stdout.readline().strip()


def main():
    work = Path(sys.argv[1])
    rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 12
    rnd = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
    work.mkdir(parents=True)
    path = work / "shared.qsql"
    bad = []
    db = qsql.connect(str(path), busy_timeout=20)
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, who TEXT, n INTEGER, body TEXT)")
    db.execute("CREATE INDEX t_who ON t (who, n)")
    db.execute("CREATE RETRIEVAL INDEX t_ri ON t (body)")

    # 1 and 4: another process's commit is there with the next statement
    version = db.execute("PRAGMA data_version").scalar()
    w = child(WRITER, path, "first", 5, 0)
    out, _ = w.communicate(timeout=60)
    if "done" not in out:
        bad.append(f"a second process could not write: {out!r}")
    if db.execute("SELECT count(*) FROM t WHERE who = 'first'").scalar() != 5:
        bad.append("the rows another process committed are not there with the next statement")
    if db.execute("PRAGMA data_version").scalar() == version:
        bad.append("PRAGMA data_version did not change after another process committed")
    hits = db.execute("SELECT count(*) FROM (SELECT id FROM retrieve(t_ri, text => '寫的第 3 列') LIMIT 3)").scalar()
    if hits == 0:
        bad.append("the text another process wrote is not found by retrieve()")

    # 1 and 2: a transaction held open by another process: reads go on, a write waits and is busy
    h = child(HOLDER, path)
    if line(h) != "holding":
        bad.append("the holder did not start")
    t = time.perf_counter()
    seen = db.execute("SELECT count(*) FROM t WHERE who = 'holder'").scalar()
    if seen != 1 or time.perf_counter() - t > 1:
        bad.append(f"a read beside another process's open transaction: {seen} row(s) of it after {time.perf_counter() - t:.2f} s (1 at once is right)")
    db.execute("PRAGMA busy_timeout = 500")
    t = time.perf_counter()
    try:
        db.execute("INSERT INTO t (who, n, body) VALUES ('main', -1, '不該寫得進去')")
        bad.append("a write went through while another process held the write transaction")
    except qsql.BusyError:
        waited = time.perf_counter() - t
        if not 0.3 <= waited <= 3:
            bad.append(f"BusyError after {waited:.2f} s with a busy_timeout of 0.5 s")
    db.execute("PRAGMA busy_timeout = 20000")

    # 3: the holder is killed in the middle of its transaction
    h.kill()
    h.wait()
    t = time.perf_counter()
    db.execute("INSERT INTO t (who, n, body) VALUES ('main', 0, '在別人被終止之後')")
    if time.perf_counter() - t > 2:
        bad.append(f"the first write after a process was killed took {time.perf_counter() - t:.2f} s")
    rows = db.execute("SELECT n FROM t WHERE who = 'holder' ORDER BY n").fetchall()
    if [r[0] for r in rows] != [0]:
        bad.append(f"after the kill, the holder's rows are {rows} (only the committed one is right)")

    # 2: three writers at once
    ws = [child(WRITER, path, f"w{i}", 150, 0) for i in range(3)]
    outs = [p.communicate(timeout=300)[0] for p in ws]
    for i, out in enumerate(outs):
        if "done" not in out:
            bad.append(f"writer {i} did not finish: {out[-200:]!r}")
        got = [r[0] for r in db.execute("SELECT n FROM t WHERE who = ? ORDER BY n", (f"w{i}",)).fetchall()]
        if got != list(range(150)):
            bad.append(f"writer {i}: {len(got)} rows, {len(set(got))} different (150 of each is right)")

    # 3: writers killed at random moments while they commit
    for r in range(rounds):
        name = f"k{r}"
        p = child(WRITER, path, name, 100000, 0)
        if line(p) != "ready":
            bad.append(f"round {r}: the writer did not start")
        time.sleep(rnd.uniform(0.02, 0.6))
        p.kill()
        out = p.stdout.read()
        p.wait()
        acked = [int(x.split()[1]) for x in out.splitlines() if x.startswith("acked")]
        t = time.perf_counter()
        db.execute("INSERT INTO t (who, n, body) VALUES ('main', ?, '又一列')", (r + 1,))
        took = time.perf_counter() - t
        got = [x[0] for x in db.execute("SELECT n FROM t WHERE who = ? ORDER BY n", (name,)).fetchall()]
        # every row it was told about is there, and at most the one it was committing besides
        if got[: len(acked)] != acked or len(got) > len(acked) + 1 or got != list(range(len(got))):
            bad.append(f"round {r}: acknowledged {len(acked)}, found {len(got)}")
        if took > 2:
            bad.append(f"round {r}: the write after the kill took {took:.2f} s")
    try:
        db.check()
    except Exception as e:  # noqa: BLE001
        bad.append(f"check(): {e}")
    total = db.execute("SELECT count(*) FROM t").scalar()
    indexed = db.retrieval_indexes()[0]["chunks"]
    if indexed != total:
        bad.append(f"{total} rows and {indexed} chunks in the retrieval index")
    db.close()
    left = sorted(f.name for f in work.iterdir())
    if left != ["shared.qsql"]:
        bad.append(f"files beside the database: {left}")

    # opened again by one process alone: the same rows
    db = qsql.connect(str(path))
    if db.execute("SELECT count(*) FROM t").scalar() != total:
        bad.append("another count after every process had closed the file")
    db.check()
    db.close()

    # 5: read-only by two processes, and then nobody writes
    a, b = child(READER, path), child(READER, path)
    counts = [line(a), line(b)]
    if counts != [str(total)] * 2:
        bad.append(f"two read-only openers read {counts}, {total} is right")
    try:
        qsql.connect(str(path), busy_timeout=0.3)
        bad.append("the file was opened to write while two processes held it read-only")
    except qsql.BusyError:
        pass
    for p in (a, b):
        p.stdin.write("\n")
        p.stdin.flush()
        p.wait(timeout=30)
    print(f"{total} rows, {rounds} writers killed")
    print("BAD:", bad)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
