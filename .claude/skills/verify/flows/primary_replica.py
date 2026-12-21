"""A primary and a replica, each of a given build and with a given --memory-budget: requests,
sessions, the replica following, a kill and a new start.

    python primary_replica.py <primary exe> <replica exe> <new base dir> <primary's budget or -> <replica's budget or ->
"""
import json, os, shutil, socket, subprocess, sys, time, urllib.error, urllib.request

import qsql

pexe, rexe, base, pb, rb = sys.argv[1:6]
bad, notes = [], []


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


P, R = free_port(), free_port()
pdir, rdir = os.path.join(base, "p"), os.path.join(base, "r")
os.makedirs(pdir), os.makedirs(rdir)
running = []


def start(exe, args, log):
    out = open(os.path.join(base, log), "a")
    proc = subprocess.Popen([exe, *args], stdout=out, stderr=out)
    running.append(proc)
    port = int(args[args.index("--port") + 1])
    t0 = time.time()
    while True:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
            return proc
        except OSError:
            if time.time() - t0 > 30 or proc.poll() is not None:
                raise SystemExit(f"{exe} did not start: {open(os.path.join(base, log)).read()[:400]}")
            time.sleep(0.05)


def stop(proc):
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
    proc.wait()


def call(port, method, path, body=None, session=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method, data=None if body is None else json.dumps(body).encode())
    req.add_header("Content-Type", "application/json")
    if session:
        req.add_header("X-Qsql-Session", session)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read())


def sql(port, text, params=None, session=None):
    return call(port, "POST", "/db/kb/sql", {"sql": text, "params": params or []}, session)


def rows(port, text, params=None):
    code, ans = sql(port, text, params)
    if code != 200:
        return (code, ans)
    return [[round(v, 4) if isinstance(v, float) else v for v in r] for r in ans["results"][-1]["rows"]]


def vec(i):
    return [((i * 37 + k * 11) % 23 - 11) / 11 for k in range(16)]


QUERIES = [
    ("SELECT count(*), sum(length(body)), sum(id) FROM t", None),
    ("SELECT id, note FROM from_python", None),
    ("SELECT id, score FROM retrieve(t_ri, mode => 'lexical', text => '颱風 公告') LIMIT 10", None),
    ("SELECT id, score FROM retrieve(t_ri, mode => 'dense', vector => ?) WHERE kind = 'k1' LIMIT 10", [vec(5)]),
    ("SELECT id, score FROM retrieve(t_ri, text => '捷運', vector => ?) LIMIT 10", [vec(9)]),
]


def answers(port):
    return [rows(port, q, p) for q, p in QUERIES]


def budget_args(b):
    return [] if b == "-" else ["--memory-budget", b]


try:
    primary = start(pexe, ["--data-dir", pdir, "--port", str(P), "--log-retain", str(64 << 20), *budget_args(pb)], "primary.log")
    first = open(os.path.join(base, "primary.log")).readline().strip()
    notes.append("primary's first line ends: " + (first.split(", memory budget")[1] if ", memory budget" in first else "(no budget named in it)"))
    health = call(P, "GET", "/health")
    created = call(P, "POST", "/db/kb", {"dim": 0})
    again = call(P, "POST", "/db/kb", {"dim": 0})
    if health[0] != 200 or created[0] != 201 or again[0] != 409:
        bad.append(("health/create", health, created, again))
    for s in ["CREATE TABLE t (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, body TEXT, emb VECTOR(16))",
              "CREATE RETRIEVAL INDEX t_ri ON t (body) VECTOR emb FILTER (kind)"]:
        code, ans = sql(P, s)
        if code != 200:
            bad.append((s, code, ans))
    words = ["颱風", "停班", "公告", "所得稅", "申報", "捷運", "路線", "半導體"]
    code, _ = sql(P, "BEGIN", session="a")
    for i in range(300):
        c, a = sql(P, "INSERT INTO t VALUES (?, ?, ?, ?)", [i, f"k{i % 3}", "".join(words[(i + k * (i % 3 + 1)) % 8] for k in range(12)), vec(i)], session="a")
        if c != 200:
            bad.append(("insert in a", i, c, a))
            break
    meanwhile = sql(P, "INSERT INTO t VALUES (9001, 'k1', '別的 session', ?)", [vec(1)], session="b")[0]
    seen_by_b = rows(P, "SELECT count(*) FROM t")
    commit = sql(P, "COMMIT", session="a")[0]
    then = sql(P, "INSERT INTO t VALUES (9001, 'k1', '別的 session', ?)", [vec(1)], session="b")[0]
    twice = sql(P, "COMMIT", session="a")
    notes.append(f"a's transaction of 300 rows; b's write meanwhile {meanwhile}, b reads {seen_by_b}; a commits {commit}; b's write then {then}; a commits again {twice[0]}")
    if (meanwhile, commit, then, twice[0]) != (409, 200, 200, 400) or seen_by_b != [[0]]:
        bad.append("sessions")
    probes = [call(P, "POST", "/db/kb/sql", {"params": []})[0], call(P, "POST", "/db/nosuch/sql", {"sql": "SELECT 1"})[0], sql(P, "SELECT nothing FROM t")[0]]
    notes.append(f"missing sql, unknown database, unknown column: {probes}")
    if probes != [400, 404, 400]:
        bad.append(("probes", probes))
    st = call(P, "GET", "/db/kb/status")[1]
    notes.append(f"primary's database: memory_budget {st['storage']['memory_budget']}, commit {st['csn']}")
    # another process beside the server (since 0.14.0; before, it got BusyError): it reads
    # what the server committed and writes, and the server answers with its row
    in_server = rows(P, "SELECT count(*) FROM t")
    beside = qsql.connect(os.path.join(pdir, "kb.qsql"))
    in_python = beside.execute("SELECT count(*) FROM t").scalar()
    beside.execute("CREATE TABLE from_python (id INTEGER PRIMARY KEY, note TEXT)")
    beside.execute("INSERT INTO from_python VALUES (1, 'written beside the server')")
    beside.close()
    its_row = rows(P, "SELECT note FROM from_python")
    notes.append(f"Python beside the server: it reads {in_python} rows of t (the server {in_server}); the server reads its row {its_row}")
    if in_server != [[in_python]] or its_row != [["written beside the server"]]:
        bad.append("Python beside the server")
    # a replica from a copy of the primary's file
    sql(P, "CHECKPOINT")
    shutil.copyfile(os.path.join(pdir, "kb.qsql"), os.path.join(rdir, "kb.qsql"))
    replica = start(rexe, ["--data-dir", rdir, "--port", str(R), "--replica-of", f"http://127.0.0.1:{P}", "--db", "kb", "--pull-ms", "100", *budget_args(rb)], "replica.log")
    rst = call(R, "GET", "/db/kb/status")[1]
    notes.append(f"replica's database: memory_budget {rst['storage']['memory_budget']}")
    for i in range(300, 420):
        sql(P, "INSERT INTO t VALUES (?, ?, ?, ?)", [i, f"k{i % 3}", "".join(words[(i + k) % 8] for k in range(10)), vec(i)])
    sql(P, "UPDATE t SET body = body || '補充', emb = ? WHERE id % 50 = 7", [vec(777)])
    sql(P, "DELETE FROM t WHERE id % 40 = 3")
    freed = rows(P, "VACUUM")

    def follows(seconds=15):
        t0 = time.time()
        while time.time() - t0 < seconds:
            if answers(R) == answers(P):
                return True
            time.sleep(0.1)
        return False

    ok = follows()
    checks = (rows(P, "SELECT check()"), rows(R, "SELECT check()"))
    write_to_replica = sql(R, "INSERT INTO t VALUES (99999, 'k1', 'x', ?)", [vec(1)])
    notes.append(f"after 120 inserts, updates, deletes and VACUUM ({freed}): replica follows {ok}; answers {answers(P)[0]}; check() {checks}; a write to the replica: {write_to_replica[0]}")
    if not ok or checks != ([[1]], [[1]]) or write_to_replica[0] != 400 or any(not a for a in answers(P)):
        bad.append(("follow", answers(P), answers(R)))
    before = (answers(P), call(P, "GET", "/db/kb/status")[1]["csn"])
    stop(primary)
    primary = start(pexe, ["--data-dir", pdir, "--port", str(P), "--log-retain", str(64 << 20), *budget_args(pb)], "primary.log")
    after = (answers(P), call(P, "GET", "/db/kb/status")[1]["csn"])
    sql(P, "INSERT INTO t VALUES (7777, 'k1', '重啟之後 颱風 公告', ?)", [vec(5)])
    ok2 = follows()
    stop(replica)
    replica = start(rexe, ["--data-dir", rdir, "--port", str(R), "--replica-of", f"http://127.0.0.1:{P}", "--db", "kb", "--pull-ms", "100", *budget_args(rb)], "replica.log")
    sql(P, "INSERT INTO t VALUES (7778, 'k2', '副本重啟之後', ?)", [vec(6)])
    ok3 = follows()
    notes.append(f"primary killed and started: the same answers and commit {before == after} ({after[1]}); one more row, the replica follows {ok2}; replica killed and started, one more row, it follows {ok3}; check() {rows(P, 'SELECT check()')} {rows(R, 'SELECT check()')}")
    if before != after or not ok2 or not ok3 or rows(R, "SELECT check()") != [[1]]:
        bad.append(("restart", before[1], after[1], ok2, ok3))
finally:
    for proc in running:
        if proc.poll() is None:
            stop(proc)
for n in notes:
    print(n)
print("BAD:", bad)
