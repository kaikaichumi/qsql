"""readme_quickstart.py DIR: README 五分鐘上手 end to end with a stand-in embedding endpoint, and
what that endpoint receives (N rows cost N texts, with the background thread and without)."""
import json, os, sys, threading, time, hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer

import qsql

DIM = 1024
seen = {"requests": 0, "texts": 0, "auth": set()}


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(n))
        texts = body["input"] if isinstance(body["input"], list) else [body["input"]]
        seen["requests"] += 1
        seen["texts"] += len(texts)
        seen["auth"].add(self.headers.get("Authorization"))
        data = []
        for i, t in enumerate(texts):
            h = hashlib.sha256(t.encode("utf-8")).digest()
            v = [((h[j % 32] + j) % 17 - 8) / 8.0 for j in range(DIM)]
            data.append({"index": i, "embedding": v})
        out = json.dumps({"data": data}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


srv = HTTPServer(("127.0.0.1", 0), H)
threading.Thread(target=srv.serve_forever, daemon=True).start()
URL = f"http://127.0.0.1:{srv.server_port}/v1/embeddings"
work = sys.argv[1]
os.makedirs(work)
BAD = []


def want(name, got, exp):
    if got != exp:
        BAD.append((name, got, exp))
    print(("ok  " if got == exp else "BAD ") + name, got)


print("qsql", qsql.__version__, qsql.__file__)
db = qsql.connect(os.path.join(work, "notes.qsql"))
db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, dept TEXT NOT NULL, year INTEGER NOT NULL, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX notes_ri ON notes (body) FILTER (dept, year)")
db.executemany("INSERT INTO notes VALUES (?, ?, ?, ?)", [
    (1, "人事", 2025, "颱風來襲時，各機關停班停課的標準與通報流程"),
    (2, "財務", 2025, "營業稅申報期限，以及申請延期的條件"),
    (3, "人事", 2024, "請假規則：事假、病假與颱風假的差別"),
    (4, "資訊", 2025, "遠距辦公的資安規範與 VPN 使用方式"),
    (5, "人事", 2025, "颱風過後的補班補課安排"),
])
rows = [tuple(r) for r in db.execute("SELECT id, body, round(score, 2) FROM retrieve(notes_ri, text => ?) LIMIT 3", ("颱風 停班",))]
want("step 1", rows, [
    (1, "颱風來襲時，各機關停班停課的標準與通報流程", 5.16),
    (5, "颱風過後的補班補課安排", 2.8),
    (3, "請假規則：事假、病假與颱風假的差別", 1.65),
])
rows = [tuple(r) for r in db.execute("SELECT id, body FROM retrieve(notes_ri, text => '颱風') WHERE dept = '人事' AND year = 2025 LIMIT 2")]
want("step 2", rows, [(5, "颱風過後的補班補課安排"), (1, "颱風來襲時，各機關停班停課的標準與通報流程")])
found = db.execute("SELECT id FROM retrieve(notes_ri, text => '颱風') WHERE dept = '人事' AND year = 2025 LIMIT 2")
want("eligible", f"{found.eligible} 列符合條件；回傳 {len(found)} 列", "2 列符合條件；回傳 2 列")

db.register_http_embedder("bge-m3", DIM, URL)
db.execute("ALTER RETRIEVAL INDEX notes_ri REBUILD EMBED WITH 'bge-m3'")
db.embed_pending()
db.execute("ALTER RETRIEVAL INDEX notes_ri SWITCH")
want("texts for 5 rows (background, embed_pending)", seen["texts"], 5)
before = seen["texts"]
rows = [tuple(r) for r in db.execute("SELECT id, body FROM retrieve(notes_ri, text => ?) LIMIT 3", ("放颱風假的規定",))]
want("hybrid rows", len(rows), 3)
want("query cost one text", seen["texts"] - before, 1)
print("   hybrid:", rows)

before = seen["texts"]
with db.transaction():
    db.execute("INSERT INTO notes VALUES (?, ?, ?, ?)", (6, "財務", 2025, "差旅費報支要點"))
    db.execute("UPDATE notes SET year = 2026 WHERE id = 2")
want("step 4 count", db.execute("SELECT count(*) FROM notes").scalar(), 6)
want("one new row costs one text", seen["texts"] - before, 1)
ri = db.retrieval_indexes()[0]
print("   index:", {k: ri[k] for k in ("chunks", "with_vectors", "pending", "failed") if k in ri} or ri)
db.close()

# N rows, N texts: an ASYNC index, with the background thread and without it
for background in (True, False):
    seen["texts"] = 0
    seen["requests"] = 0
    path = os.path.join(work, f"async_{background}.qsql")
    d = qsql.connect(path, background=background)
    d.register_http_embedder("m", DIM, URL)
    d.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
    d.execute("CREATE RETRIEVAL INDEX ri ON t (body) EMBED WITH 'm' ASYNC")
    N = 137
    d.executemany("INSERT INTO t VALUES (?, ?)", [(i, f"第 {i} 段文字 number {i}") for i in range(N)])
    for _ in range(200):
        d.embed_pending()
        if d.retrieval_indexes()[0]["pending"] == 0:
            break
        time.sleep(0.02)
    time.sleep(0.3)
    want(f"background={background}: texts for {N} rows", seen["texts"], N)
    print("   requests:", seen["requests"], "index:", d.retrieval_indexes()[0])
    d.close()

print("BAD:", BAD)
