"""What a primary says about its log while its background thread commits beside the requests.

A table with an ASYNC retrieval index and a stand-in model that answers at once: every row
written is followed by a commit of the background thread (the vectors that arrived), which no
request waits for. Four clients write, two ask `GET /db/kb/log?after=N` without a pause, and
a replica pulls every millisecond.

Every answer about the log must name the commit its frames lead to (`csn` is the last frame's,
or `after` when there is none), and the replica must say nothing and end where the primary is.

    python log_beside_background.py <primary exe> <replica exe> <new base dir> [seconds, 20]
"""
import hashlib, json, os, shutil, socket, subprocess, sys, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

pexe, rexe, base = sys.argv[1:4]
seconds = float(sys.argv[4]) if len(sys.argv) > 4 else 20.0
DIM = 8
bad = []


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Model(BaseHTTPRequestHandler):
    texts = 0

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        inputs = body["input"] if isinstance(body["input"], list) else [body["input"]]
        Model.texts += len(inputs)
        data = []
        for i, text in enumerate(inputs):
            h = hashlib.sha256(text.encode()).digest()
            data.append({"index": i, "embedding": [(b - 127.5) / 127.5 for b in h[:DIM]]})
        out = json.dumps({"data": data}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *a):
        pass


E, P, R = free_port(), free_port(), free_port()
model = ThreadingHTTPServer(("127.0.0.1", E), Model)
threading.Thread(target=model.serve_forever, daemon=True).start()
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


try:
    start(pexe, ["--data-dir", pdir, "--port", str(P), "--log-retain", str(256 << 20), "--embedder", f"local=stand-in,{DIM},http://127.0.0.1:{E}/v1/embeddings"], "primary.log")
    assert call(P, "POST", "/db/kb", {"dim": 0})[0] == 201
    rows(P, "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
    rows(P, "CREATE RETRIEVAL INDEX notes_ri ON notes (body) EMBED WITH 'local' ASYNC")
    rows(P, "INSERT INTO notes VALUES (0, '颱風停班停課公告')")
    rows(P, "CHECKPOINT")
    shutil.copyfile(os.path.join(pdir, "kb.qsql"), os.path.join(rdir, "kb.qsql"))
    replica = start(rexe, ["--data-dir", rdir, "--port", str(R), "--replica-of", f"http://127.0.0.1:{P}", "--db", "kb", "--pull-ms", "1"], "replica.log")

    until = time.time() + seconds
    written = [0] * 4
    asked = [0, 0]
    beyond, ahead_and_empty, gaps, refused = [], [], [], []

    def write(w):
        while time.time() < until:
            written[w] += 1
            rows(P, "INSERT INTO notes VALUES (?, ?)", [1 + w + 4 * written[w], f"第 {w}-{written[w]} 則：水庫蓄水量與停班停課的公告 {written[w] % 97}"])

    def poll(k):
        after = csn(P)
        while time.time() < until:
            code, ans = call(P, "GET", f"/db/kb/log?after={after}")
            asked[k] += 1
            if code != 200 or ans.get("retained") is not True:
                refused.append((after, code, str(ans)[:120]))
                after = csn(P)
                continue
            frames = [f["csn"] for f in ans["frames"]]
            if frames != list(range(after + 1, after + 1 + len(frames))):
                gaps.append((after, frames[:4]))
            leads_to = frames[-1] if frames else after
            if ans["csn"] != leads_to:
                (beyond if frames else ahead_and_empty).append((after, ans["csn"], leads_to))
            after = leads_to

    threads = [threading.Thread(target=write, args=(w,)) for w in range(4)] + [threading.Thread(target=poll, args=(k,)) for k in range(2)]
    [t.start() for t in threads]
    [t.join() for t in threads]

    # the background thread catches up, then the replica
    t0, last, still = time.time(), -1, 0.0
    while time.time() - t0 < 30:
        now = csn(P)
        still = still + 0.1 if now == last else 0.0
        last = now
        if still >= 0.5 and replica.poll() is None and csn(R) == now:
            break
        time.sleep(0.1)
    status = rows(P, "SELECT count(*), sum(id), sum(length(body)) FROM notes")
    same = replica.poll() is None and csn(R) == csn(P) and rows(R, "SELECT count(*), sum(id), sum(length(body)) FROM notes") == status
    near = [1.0] + [0.0] * (DIM - 1)
    q = "SELECT id, round(score, 5) FROM retrieve(notes_ri, vector => ?, model => 'local') LIMIT 5"
    same_near = replica.poll() is None and rows(R, q, [near]) == rows(P, q, [near])
    check = (rows(P, "SELECT check()"), rows(R, "SELECT check()") if replica.poll() is None else "the replica ended")
    said = open(os.path.join(base, "replica.log"), encoding="utf-8", errors="replace").read()
    told = [l for l in said.splitlines() if "hands out nothing" in l or "no longer retains" in l or "apply csn" in l or "pull:" in l]

    print(f"rows written {sum(written)} in {seconds:.0f} s, texts the model got {Model.texts}, commit {csn(P)} (the replica: {csn(R) if replica.poll() is None else 'ended'})")
    print(f"answers about the log: {sum(asked)}; naming a commit beyond their frames: {len(beyond)} with frames, {len(ahead_and_empty)} with none {ahead_and_empty[:3]}; with a gap {len(gaps)}; refused {len(refused)} {refused[:2]}")
    print(f"the replica said: {told[:4]} ({len(told)} lines); same rows {same}; same nearest {same_near}; check() {check}")
    if beyond or ahead_and_empty:
        bad.append("an answer named a commit its frames do not lead to")
    if gaps or refused:
        bad.append("gaps or refusals")
    if told:
        bad.append("the replica had something to say")
    if not (same and same_near) or check != ([[1]], [[1]]):
        bad.append("the replica is not where the primary is")
    if Model.texts < sum(written):
        bad.append("the model got fewer texts than rows were written")
finally:
    for proc in running:
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
        proc.wait()
print("BAD:", bad)
