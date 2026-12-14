"""A primary that is killed while clients write and started again, round after round, and
a replica behind it.

Four clients write rows of a kilobyte; the primary checkpoints by itself every 256 KiB of
log, and in some rounds one more client sends `CHECKPOINT` or `VACUUM` in the middle. After
0.3 to 1.5 s the primary's process is ended and a new one started. Then, every round:

- every row a client got an answer for is in the primary;
- the replica answers as the primary does within some seconds, or it has ended with code 2
  and `copy the file again`. It is then started from a new copy. A replica that runs on
  without what the primary has is the failure this is here for;
- a replica that ended was behind the primary's last checkpoint, which is asked of the
  primary itself (the lowest `after` its log is retained for): one that had that commit
  and was told to start over would be the other failure.

    python restart_under_load.py <primary exe> <replica exe> <new base dir> [rounds, 12] [seed, 1] [bytes of log between the primary's checkpoints, 262144]
"""
import json, os, random, shutil, socket, subprocess, sys, threading, time, urllib.error, urllib.request

pexe, rexe, base = sys.argv[1:4]
rounds = int(sys.argv[4]) if len(sys.argv) > 4 else 12
rng = random.Random(int(sys.argv[5]) if len(sys.argv) > 5 else 1)
checkpoint_bytes = sys.argv[6] if len(sys.argv) > 6 else str(256 << 10)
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
                raise SystemExit(f"{exe} did not start: {open(os.path.join(base, log)).read()[-400:]}")
            time.sleep(0.05)


def stop(proc):
    subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
    proc.wait()


def call(port, method, path, body=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method, data=None if body is None else json.dumps(body).encode())
    req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read())


def rows(port, text, params=None):
    code, ans = call(port, "POST", "/db/kb/sql", {"sql": text, "params": params or []})
    assert code == 200, (text, code, ans)
    return ans["results"][-1]["rows"]


def csn(port):
    return call(port, "GET", "/db/kb/status")[1]["csn"]


def primary():
    return start(pexe, ["--data-dir", pdir, "--port", str(P), "--log-retain", str(256 << 20), "--checkpoint-bytes", checkpoint_bytes], "primary.log")


def replica():
    return start(rexe, ["--data-dir", rdir, "--port", str(R), "--replica-of", f"http://127.0.0.1:{P}", "--db", "kb", "--pull-ms", "50"], "replica.log")


def checkpoint_csn(at):
    """The commit of the primary's last checkpoint: the lowest one its log is retained after."""
    lo, hi = 0, at
    while lo < hi:
        mid = (lo + hi) // 2
        if call(P, "GET", f"/db/kb/log?after={mid}")[1]["retained"]:
            hi = mid
        else:
            lo = mid + 1
    return lo


SUMS = "SELECT count(*), sum(id), sum(length(body)) FROM t"

try:
    p = primary()
    assert call(P, "POST", "/db/kb", {"dim": 0})[0] == 201
    rows(P, "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
    rows(P, "INSERT INTO t VALUES (0, '第一列')")
    rows(P, "CHECKPOINT")
    shutil.copyfile(os.path.join(pdir, "kb.qsql"), os.path.join(rdir, "kb.qsql"))
    r = replica()
    answered = set()
    next_id = [1]
    lock = threading.Lock()
    followed = copied = 0
    for rnd in range(rounds):
        going = threading.Event()
        going.set()

        def write():
            while going.is_set():
                with lock:
                    i = next_id[0]
                    next_id[0] += 1
                try:
                    rows(P, "INSERT INTO t VALUES (?, ?)", [i, f"{i} " + "颱風停班停課公告" * rng.choice([20, 120, 400])])
                except Exception:
                    return                  # the primary is gone: nobody answered for this row
                with lock:
                    answered.add(i)

        def meanwhile(statement, after):
            time.sleep(after)
            try:
                rows(P, statement)
            except Exception:
                pass

        writing = rng.uniform(0.3, 1.5)
        threads = [threading.Thread(target=write) for _ in range(4)]
        extra = [None, "CHECKPOINT", "VACUUM"][rnd % 3]
        if extra:
            threads.append(threading.Thread(target=meanwhile, args=(extra, writing * rng.uniform(0.2, 0.98))))
        [t.start() for t in threads]
        time.sleep(writing)
        stop(p)
        going.clear()
        [t.join() for t in threads]
        p = primary()
        at = csn(P)
        checkpoint = checkpoint_csn(at)
        have = {row[0] for row in rows(P, "SELECT id FROM t")}
        missing = answered - have
        if missing:
            bad.append((rnd, "rows that were answered for are gone", sorted(missing)[:5]))
        rows(P, "INSERT INTO t VALUES (?, ?)", [1_000_000 + rnd, "重啟之後"])
        answered.add(1_000_000 + rnd)
        # the replica: where the primary is, or ended and saying why
        t0, outcome = time.time(), None
        while time.time() - t0 < 15:
            if r.poll() is not None:
                outcome = "ended"
                break
            try:
                if csn(R) == csn(P) and rows(R, SUMS) == rows(P, SUMS):
                    outcome = "follows"
                    break
            except OSError:
                pass                        # the replica ended while it was asked
            time.sleep(0.05)
        if outcome == "follows":
            followed += 1
        elif outcome == "ended":
            said = open(os.path.join(base, "replica.log"), encoding="utf-8", errors="replace").read().splitlines()[-1]
            if r.returncode != 2 or "no longer retains the log" not in said or "copy the file again" not in said:
                bad.append((rnd, "the replica ended otherwise", r.returncode, said))
            else:
                was_at = int(said.split("after csn ")[1].split(";")[0])
                outcome = f"ended at commit {was_at}"
                if was_at >= checkpoint:
                    bad.append((rnd, "told to start over with the checkpoint's commit in hand", was_at, checkpoint))
            copied += 1
            rows(P, "CHECKPOINT")
            shutil.copyfile(os.path.join(pdir, "kb.qsql"), os.path.join(rdir, "kb.qsql"))
            r = replica()
        else:
            bad.append((rnd, "the replica runs on without what the primary has", csn(R), csn(P)))
            stop(r)
            rows(P, "CHECKPOINT")
            shutil.copyfile(os.path.join(pdir, "kb.qsql"), os.path.join(rdir, "kb.qsql"))
            r = replica()
        notes.append(f"round {rnd}: {writing:.2f} s of writes{' with ' + extra if extra else ''}, primary back at commit {at} with {len(have)} rows and its checkpoint at {checkpoint}, the replica {outcome or 'RUNS ON BEHIND'}")
    rows(P, "INSERT INTO t VALUES (?, ?)", [2_000_000, "最後一列"])
    t0 = time.time()
    while time.time() - t0 < 15 and not (r.poll() is None and csn(R) == csn(P)):
        time.sleep(0.05)
    same = r.poll() is None and rows(R, SUMS) == rows(P, SUMS) and rows(R, "SELECT id FROM t ORDER BY id DESC LIMIT 20") == rows(P, "SELECT id FROM t ORDER BY id DESC LIMIT 20")
    checks = (rows(P, "SELECT check()"), rows(R, "SELECT check()") if r.poll() is None else "ended")
    said = [l for l in open(os.path.join(base, "replica.log"), encoding="utf-8", errors="replace").read().splitlines() if l.startswith("replica:")]
    for n in notes:
        print(n)
    print(f"{rounds} rounds: the replica followed {followed}, was started from a new copy {copied}; rows {rows(P, SUMS)}; at the end the same {same}, check() {checks}")
    # while the primary is away the replica says that it cannot reach it, every time it asks
    away = [l for l in said if l.startswith("replica: pull:") and "answered" not in l]
    other = [l for l in said if l not in away and "no longer retains" not in l]
    print(f"the replica said {len(said)} lines: {len(away)} that the primary could not be reached, {len(said) - len(away) - len(other)} 'no longer retains', others {other[:3]}")
    if not same or checks != ([[1]], [[1]]):
        bad.append("the end")
    if other:
        bad.append("the replica said something else")
finally:
    for proc in running:
        if proc.poll() is None:
            stop(proc)
print("BAD:", bad)
