"""A load in large transactions (rows, documents, vectors), its process killed at a dozen moments:
every time the file opens, holds whole transactions only, and answers and loads on.

    python kill_load.py <new work dir>      (KILL_BUDGET=24M or another size for the loader; unset: the default)
"""
import os, random, subprocess, sys, time
import qsql

work = sys.argv[1]
TXN, DIM, TXNS = 1500, 256, 40
WORDS = ["颱風", "停班", "停課", "公告", "所得稅", "申報", "期限", "捷運", "路線", "半導體", "製程", "憲法"]


def row(i):
    r = random.Random(i)
    return (i, f"d{i % 3}", "".join(r.choice(WORDS) for _ in range(40)), [r.uniform(-1, 1) for _ in range(DIM)])


if len(sys.argv) > 2:
    path = sys.argv[2]
    db = qsql.connect(path, **({} if os.environ.get("KILL_BUDGET", "-") == "-" else {"memory_budget": os.environ["KILL_BUDGET"]}))
    db.execute("CREATE TABLE IF NOT EXISTS p (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, body TEXT, emb VECTOR(256))")
    db.execute("CREATE RETRIEVAL INDEX IF NOT EXISTS p_ri ON p (body) VECTOR emb FILTER (dept)")
    start = db.execute("SELECT count(*) FROM p").rows[0][0]
    print("ready", start, flush=True)
    for t in range(start // TXN, TXNS):
        with db.transaction():
            db.executemany("INSERT INTO p VALUES (?, ?, ?, ?)", [row(i) for i in range(t * TXN, (t + 1) * TXN)])
    print("done", flush=True)
    time.sleep(60)
    sys.exit(0)

os.makedirs(work)
out, bad = [], []
for k, wait in enumerate([0.05, 0.12, 0.2, 0.3, 0.42, 0.55, 0.7, 0.9, 1.1, 1.4, 1.8, 2.3]):
    path = os.path.join(work, f"k{k}.qsql")
    child = subprocess.Popen([sys.executable, "-X", "utf8", __file__, work, path], stdout=subprocess.PIPE, text=True)
    child.stdout.readline()
    time.sleep(wait)
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(child.pid)], capture_output=True)
    child.wait()
    for attempt in range(100):
        try:
            db = qsql.connect(path)
            break
        except qsql.BusyError:
            time.sleep(0.1)
    n, ids, chars = db.execute("SELECT count(*), sum(id), sum(length(body)) FROM p").rows[0]
    whole = n % TXN == 0 and (ids or 0) == n * (n - 1) // 2 and (chars or 0) == sum(len(row(i)[2]) for i in range(n))
    probe = row(n - 1)[3] if n else None
    near = db.execute("SELECT id FROM retrieve(p_ri, mode => 'dense', vector => ?) LIMIT 1", (probe,)).rows if n else [(-1,)]
    text = len(db.execute("SELECT id FROM retrieve(p_ri, mode => 'lexical', text => '颱風') LIMIT 1000000").rows) if n else 0
    check = db.execute("SELECT check()").rows
    log = db.status()["storage"]["wal_bytes_since_checkpoint"]
    db.close()
    # the load goes on where the file stands, in another process, and ends whole
    child = subprocess.Popen([sys.executable, "-X", "utf8", __file__, work, path], stdout=subprocess.PIPE, text=True)
    child.stdout.readline()
    child.stdout.readline()
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(child.pid)], capture_output=True)
    child.wait()
    for attempt in range(100):
        try:
            db = qsql.connect(path)
            break
        except qsql.BusyError:
            time.sleep(0.1)
    n2, ids2 = db.execute("SELECT count(*), sum(id) FROM p").rows[0]
    check2 = db.execute("SELECT check()").rows
    db.close()
    ok = whole and near == [(n - 1,)] or n == 0
    ok = ok and check == [(1,)] and check2 == [(1,)] and n2 == TXN * TXNS and ids2 == n2 * (n2 - 1) // 2
    out.append((wait, n // TXN, log >> 10, text, ok))
    if not ok:
        bad.append((wait, n, ids, chars, near, check, n2, check2))
print("killed after (s), transactions there, KiB of log replayed, rows the text query finds, all as it should be:")
print(out)
print("BAD:", bad)
