"""What a primary hands out of its log after it was killed and started again.
    python log_after_restart.py <exe> <new base dir> <steps> [budget]

Steps are `rows`, `big`, `checkpoint` and `vacuum` with commas between them; steps after a
`/` are taken after the start (`rows,checkpoint,rows/vacuum`)."""
import json, os, socket, subprocess, sys, time, urllib.error, urllib.request

exe, base = sys.argv[1], sys.argv[2]
steps, _, later = sys.argv[3].partition("/")
steps, later = steps.split(","), [s for s in later.split(",") if s]
extra = ["--memory-budget", sys.argv[4]] if len(sys.argv) > 4 else []
os.makedirs(base)
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    P = s.getsockname()[1]


def start():
    out = open(os.path.join(base, "out.txt"), "a")
    proc = subprocess.Popen([exe, "--data-dir", base, "--port", str(P), "--log-retain", str(64 << 20), *extra], stdout=out, stderr=out)
    t0 = time.time()
    while True:
        try:
            socket.create_connection(("127.0.0.1", P), timeout=0.2).close()
            return proc
        except OSError:
            if time.time() - t0 > 20:
                raise SystemExit("did not start")
            time.sleep(0.05)


def call(method, path, body=None):
    req = urllib.request.Request(f"http://127.0.0.1:{P}{path}", method=method, data=None if body is None else json.dumps(body).encode())
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read())


def sql(text, params=None):
    code, ans = call("POST", "/db/kb/sql", {"sql": text, "params": params or []})
    assert code == 200, (text, code, ans)
    return ans


def log(after):
    code, ans = call("GET", f"/db/kb/log?after={after}")
    return f"after={after}: {code} retained={ans.get('retained')} csn={ans.get('csn')} frames={[f['csn'] for f in ans.get('frames', [])][:6]}{'...' if len(ans.get('frames', [])) > 6 else ''}"


proc = start()
try:
    call("POST", "/db/kb", {"dim": 0})
    sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
    n = 0

    def take(step):
        global n
        if step in ("rows", "big"):         # 18 KB of log, or 1.8 MB (segments were a megabyte until 0.14.0)
            for _ in range(30):
                n += 1
                sql("INSERT INTO t VALUES (?, ?)", [n, "颱風公告" * (5000 if step == "big" else 50)])
        elif step == "checkpoint":
            sql("CHECKPOINT")
        elif step == "vacuum":
            sql("VACUUM")
        else:
            raise SystemExit(f"no step {step!r}")

    for step in steps:
        take(step)
    csn = call("GET", "/db/kb/status")[1]["csn"]
    print(f"before the kill, commit {csn}:", log(csn - 2), "|", log(csn))
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
    proc.wait()
    proc = start()
    st = call("GET", "/db/kb/status")[1]
    print(f"started again, commit {st['csn']}:", log(csn - 2), "|", log(csn))
    for step in later:
        take(step)
        now = call("GET", "/db/kb/status")[1]["csn"]
        print(f"then {step}, commit {now}:", log(csn - 2), "|", log(csn), "|", log(now))
    sql("INSERT INTO t VALUES (?, ?)", [n + 1, "重啟之後"])
    print("one more row:", log(csn - 2), "|", log(csn), "| rows", sql("SELECT count(*) FROM t")["results"][-1]["rows"])
    sql("INSERT INTO t VALUES (?, ?)", [n + 2, "再一筆"])
    print("and one more:", log(csn), "|", log(csn + 1))
finally:
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
