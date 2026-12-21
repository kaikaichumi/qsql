"""server_surface.py EXE DIR: probes, parameters by name, violated constraints, what a session
keeps, a held transaction, the embedder's key, a Python process beside the server, VACUUM."""
import json, os, socket, subprocess, sys, threading, time, urllib.request, urllib.error
from http.server import BaseHTTPRequestHandler, HTTPServer

exe, base = sys.argv[1], sys.argv[2]
os.makedirs(base)
BAD = []
KEY = "not-a-real-key-0123456789"
seen = {"auth": set(), "texts": 0}


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        texts = body["input"] if isinstance(body["input"], list) else [body["input"]]
        seen["auth"].add(self.headers.get("Authorization"))
        seen["texts"] += len(texts)
        out = json.dumps({"data": [{"index": i, "embedding": [float(len(t) % 7), 1.0, 0.5, 0.25]} for i, t in enumerate(texts)]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


emb = HTTPServer(("127.0.0.1", 0), H)
threading.Thread(target=emb.serve_forever, daemon=True).start()


def free():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


P = free()


def call(method, path, body=None, session=None, raw=None):
    data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
    req = urllib.request.Request(f"http://127.0.0.1:{P}{path}", data=data, method=method)
    if session:
        req.add_header("X-Qsql-Session", session)
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        t = e.read()
        try:
            return e.code, json.loads(t)
        except Exception:
            return e.code, t.decode("utf-8", "replace")


def sql(text, params=None, session=None):
    b = {"sql": text}
    if params is not None:
        b["params"] = params
    return call("POST", "/db/kb/sql", b, session)


def rows(ans):
    return ans[1]["results"][-1]["rows"] if ans[0] == 200 else ans


def want(name, ok, shown=None):
    if not ok:
        BAD.append((name, shown))
    print(("ok  " if ok else "BAD ") + name, "" if shown is None else shown)


log = open(os.path.join(base, "server.log"), "w")
env = dict(os.environ, QSQL_EMBEDDER_KEY=KEY)
srv = subprocess.Popen([exe, "--data-dir", os.path.join(base, "data"), "--port", str(P), "--embedder", f"m=model-x,4,http://127.0.0.1:{emb.server_port}/v1/embeddings"], stdout=log, stderr=subprocess.STDOUT, env=env)
try:
    for _ in range(200):
        if "qsql-server listening on" in open(os.path.join(base, "server.log")).read():
            break
        time.sleep(0.05)
    want("health", call("GET", "/health")[0] == 200)
    want("create", call("POST", "/db/kb", {"dim": 0})[0] == 201)
    want("bad name", call("POST", "/db/..%2Fx", {"dim": 0})[0] in (400, 404))
    want("malformed JSON", call("POST", "/db/kb/sql", raw=b"{not json")[0] == 400)
    want("missing sql", call("POST", "/db/kb/sql", {"params": []})[0] == 400)
    want("unknown database", call("POST", "/db/nosuch/sql", {"sql": "SELECT 1"})[0] == 404)
    sql("CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE)")
    sql("CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p (id), n INTEGER CHECK (n > 0))")
    want("? parameters", sql("INSERT INTO p VALUES (?, ?)", [1, "amy"])[0] == 200)
    want(":name parameters", sql("INSERT INTO p VALUES (:id, :name)", {"id": 2, "name": "bob"})[0] == 200)
    a = sql("SELECT name FROM p WHERE id = :id", {"id": 2})
    want("read by :name", rows(a) == [["bob"]], rows(a))
    a = sql("SELECT name FROM p WHERE id = :id", {"nope": 2})
    want("a missing name is 400 and says which", a[0] == 400 and ":id" in json.dumps(a[1]), a)
    for name, s, p in [("UNIQUE", "INSERT INTO p VALUES (3, 'amy')", None), ("PRIMARY KEY", "INSERT INTO p VALUES (1, 'x')", None), ("NOT NULL", "INSERT INTO p VALUES (4, NULL)", None), ("CHECK", "INSERT INTO c VALUES (1, 1, 0)", None)]:
        a = sql(s, p)
        want(f"a violated {name} is 400 with SQLite's words", a[0] == 400 and "constraint failed" in json.dumps(a[1]), a)
    # foreign keys are a setting of the session
    b0 = sql("PRAGMA foreign_keys = OFF", session="off")
    a = sql("INSERT INTO c VALUES (1, 99, 1)", session="off")
    b = sql("INSERT INTO c VALUES (2, 98, 1)", session="on")
    c = sql("INSERT INTO c VALUES (3, 97, 1)", session="off")
    want("foreign_keys is on by default and kept per session", (a[0], b0[0], b[0], c[0]) == (200, 200, 400, 200) and "FOREIGN KEY" in json.dumps(b[1]), (a[0], b0[0], b, c[0]))
    sql("INSERT INTO p VALUES (10, 'x10')", session="s1")
    sql("INSERT INTO p VALUES (20, 'x20')", session="s2")
    a, b = rows(sql("SELECT last_insert_rowid()", session="s1")), rows(sql("SELECT last_insert_rowid()", session="s2"))
    want("last_insert_rowid() is the session's own", (a, b) == ([[10]], [[20]]), (a, b))
    # sessions: one holds a transaction, the other's write is 409
    sql("BEGIN", session="s1")
    sql("INSERT INTO p VALUES (30, 'x30')", session="s1")
    a = sql("INSERT INTO p VALUES (31, 'x31')", session="s2")
    r = rows(sql("SELECT count(*) FROM p WHERE id >= 30", session="s2"))
    sql("COMMIT", session="s1")
    b = sql("INSERT INTO p VALUES (31, 'x31')", session="s2")
    want("another session's write is 409 while one holds a transaction, then 200", (a[0], r, b[0]) == (409, [[0]], 200), (a, r, b[0]))
    # the embedder and its key
    a = sql("CREATE TABLE d (id INTEGER PRIMARY KEY, body TEXT)")
    a = sql("CREATE RETRIEVAL INDEX d_ri ON d (body) EMBED WITH 'm'")
    want("an index with the server's embedder", a[0] == 200, a)
    a = sql("INSERT INTO d VALUES (1, '颱風停班公告'), (2, '所得稅申報期限'), (3, '捷運路線圖')")
    want("three rows cost three texts", a[0] == 200 and seen["texts"] == 3, (a[0], seen["texts"]))
    a = sql("SELECT id FROM retrieve(d_ri, text => '颱風') LIMIT 2")
    want("a hybrid query is answered", a[0] == 200 and len(rows(a)) == 2, a)
    want("the endpoint saw the key as a Bearer token", seen["auth"] == {"Bearer " + KEY}, seen["auth"] if seen["auth"] != {"Bearer " + KEY} else None)
    st = call("GET", "/db/kb/status")
    want("status", st[0] == 200 and KEY not in json.dumps(st[1]))
    # another process beside the server
    import qsql
    con = qsql.connect(os.path.join(base, "data", "kb.qsql"))
    n = con.execute("SELECT count(*) FROM p").scalar()
    con.execute("INSERT INTO p VALUES (500, 'from python')")
    con.close()
    a = rows(sql("SELECT name FROM p WHERE id = 500"))
    want("Python beside the server reads and writes, and the server sees it", n == 6 and a == [["from python"]], (n, a))
    a = rows(sql("VACUUM"))
    want("VACUUM answers freed_bytes", isinstance(a, list) and len(a) == 1, a)
    want("check()", rows(sql("SELECT check()")) == [[1]])
finally:
    srv.kill()
    srv.wait()
    log.close()
out = open(os.path.join(base, "server.log"), encoding="utf-8", errors="replace").read()
want("the key is not in what the server printed", KEY not in out)
print("   server said:", out.strip().splitlines()[:3])
print("BAD:", BAD)
