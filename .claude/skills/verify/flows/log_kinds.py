"""Every kind of operation a commit can log, written through the package by one build under one
memory budget and left in the log by a killed process, then opened by another build under
another budget: the same answers, the same counts.

    python log_kinds.py <file> <python of the writing build> <writer's budget> <opener's budget>

A budget is `-` (none named: the build's default), a number of bytes, or text such as
`unlimited` or `8M` (builds that read it).
"""
import hashlib
import json
import os
import socket
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import qsql

path = sys.argv[1]
DIM = 24


def budget(text):
    if text == "-":
        return {}
    return {"memory_budget": int(text) if text.isdigit() else text}


def vec(text, dim=DIM):
    h = hashlib.sha256(text.encode()).digest()
    return [(h[i % 32] - 127.5) / 127.5 for i in range(dim)]


class Model(BaseHTTPRequestHandler):
    def do_POST(self):  # noqa: N802
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        texts = body["input"] if isinstance(body["input"], list) else [body["input"]]
        if any("壞掉" in t for t in texts):
            out, code = json.dumps({"error": {"message": "this text is refused"}}).encode(), 400
        else:
            out, code = json.dumps({"data": [{"index": i, "embedding": vec(t)} for i, t in enumerate(texts)]}).encode(), 200
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *args):
        pass


def model():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    srv = ThreadingHTTPServer(("127.0.0.1", port), Model)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{port}/v1/embeddings"


PROBE = vec("颱風 停課 公告")
Q = [
    ("rows", "SELECT count(*), sum(length(body)), sum(id), sum(year) FROM a", ()),
    ("long rows", "SELECT count(*), sum(length(blob)) FROM l", ()),
    ("text", "SELECT id, score FROM retrieve(a_ri, mode => 'lexical', text => '颱風 停課 公告') LIMIT 12", ()),
    ("text as amy", "SELECT id, score FROM retrieve(a_ri, mode => 'lexical', text => '颱風 停課 公告') AS PRINCIPAL 'amy' LIMIT 12", ()),
    ("text as bob", "SELECT id, score FROM retrieve(a_ri, mode => 'lexical', text => '所得稅 申報') AS PRINCIPAL 'bob' LIMIT 12", ()),
    ("text, filtered", "SELECT id, score FROM retrieve(a_ri, mode => 'lexical', text => '所得稅 申報') WHERE year = 2025 LIMIT 12", ()),
    ("vector", "SELECT id, score FROM retrieve(a_ri, mode => 'dense', vector => ?, model => 'm') LIMIT 12", (PROBE,)),
    ("both", "SELECT id, score FROM retrieve(a_ri, text => '颱風 停課', vector => ?, model => 'm') LIMIT 12", (PROBE,)),
    ("both, calibrated", "SELECT id, score FROM retrieve(a_ri, text => '颱風 停課', vector => ?, model => 'm', fusion => calibrated) LIMIT 12", (PROBE,)),
    ("given vectors", "SELECT id, score FROM retrieve(g_ri, mode => 'dense', vector => ?) LIMIT 8", (PROBE,)),
    ("given vectors, both", "SELECT id, score FROM retrieve(g_ri, text => '捷運 路線', vector => ?) WHERE kind = 'k1' LIMIT 8", (PROBE,)),
    ("second generation", "SELECT id, score FROM retrieve(s_ri, mode => 'lexical', text => '半導體 製程') LIMIT 8", ()),
]


def answers(db):
    out = {}
    for name, sql, params in Q:
        rows = db.execute(sql, params).rows
        out[name] = [[round(v, 5) if isinstance(v, float) else v for v in r] for r in rows]
    out["indexes"] = sorted(
        [ix["name"], ix["generation"], ix["role"], ix["chunks"], ix["current"], ix["pending"], ix["failed"]] for ix in db.retrieval_indexes()
    )
    return out


WORDS = ["颱風", "停班", "停課", "公告", "所得稅", "申報", "期限", "捷運", "路線", "半導體", "製程", "憲法", "條文"]


def body(i, n=24):
    return "".join(WORDS[(i * 7 + k * (i % 5 + 1)) % len(WORDS)] for k in range(n))


if len(sys.argv) > 5 and sys.argv[5] == "child":
    if os.path.exists(path):
        os.remove(path)
    url = model()
    db = qsql.connect(path, keep_free_pages=True, background=False, **budget(sys.argv[3]))
    db.register_http_embedder("m", DIM, url)
    # tables, an index whose model is asked later, one whose vectors are given, one that is rebuilt
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, body TEXT, year INTEGER NOT NULL, org TEXT NOT NULL, groups JSON)")
    db.execute("CREATE RETRIEVAL INDEX a_ri ON a (body) EMBED WITH 'm' ASYNC FILTER (year) ACL groups")
    db.execute("CREATE TABLE g (id INTEGER PRIMARY KEY, kind TEXT NOT NULL, body TEXT, emb VECTOR(24))")
    db.execute("CREATE RETRIEVAL INDEX g_ri ON g (body) VECTOR emb FILTER (kind)")
    db.execute("CREATE TABLE s (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX s_ri ON s (body) EMBED WITH 'm'")
    db.execute("CREATE TABLE l (id INTEGER PRIMARY KEY, tag TEXT, blob TEXT)")
    db.execute("CREATE INDEX l_tag ON l (tag)")
    groups = ['["員工"]', '["財務組"]', '["員工", "財務組"]', None]
    with db.transaction():
        db.executemany("INSERT INTO a VALUES (?, ?, ?, ?, ?)", [(i, body(i), 2024 + i % 2, "總部", groups[i % 4]) for i in range(200)])
        db.executemany("INSERT INTO g VALUES (?, ?, ?, ?)", [(i, f"k{i % 3}", body(i + 3), vec(body(i + 3))) for i in range(120)])
    db.executemany("INSERT INTO s VALUES (?, ?)", [(i, body(i + 11)) for i in range(60)])          # the model is asked at commit
    db.executemany("INSERT INTO l VALUES (?, ?, ?)", [(i, f"t{i % 7}", body(i, 2000 + 700 * (i % 5))) for i in range(40)])
    db.execute("SET MEMBERSHIP 'amy' GROUPS ('員工')")
    db.execute("SET MEMBERSHIP 'bob' GROUPS ('財務組', '員工')")
    db.execute("""SET FUSION PROFILE '{"bias": 0.2, "slope": -3, "pivot": 0.6}' ON a_ri""")
    db.execute("""SET FUSION PROFILE '{"bias": -0.4, "slope": -5, "pivot": 0.7}'""")
    db.execute("SET FUSION PROFILE NONE")
    db.embed_pending()                                                                             # vectors arrive
    db.executemany("INSERT INTO a VALUES (?, ?, ?, ?, ?)", [(1000 + i, "壞掉" + body(i), 2025, "總部", '["員工"]') for i in range(5)])
    db.execute("INSERT INTO a VALUES (2000, ?, 2025, '總部', NULL)", (body(77),))
    db.embed_pending()                                                                             # five are refused, one arrives
    db.execute("REFRESH RETRIEVAL INDEX a_ri")                                                     # they wait again
    db.embed_pending()                                                                             # and are refused again
    db.execute("UPDATE a SET groups = '[\"財務組\"]' WHERE id < 20")                                # who may read, nothing else
    db.execute("UPDATE a SET year = 2030 WHERE id BETWEEN 20 AND 29")                              # a filter value alone
    db.execute("UPDATE a SET body = body || '補充說明' WHERE id BETWEEN 30 AND 39")                 # the text
    db.execute("DELETE FROM a WHERE id BETWEEN 40 AND 59")
    db.execute("UPDATE g SET emb = ?, body = '捷運路線公告' WHERE id = 7", (PROBE,))
    db.execute("DELETE FROM g WHERE id % 10 = 9")
    db.execute("UPDATE l SET blob = blob || '尾' WHERE id % 2 = 0")
    db.execute("DELETE FROM l WHERE tag = 't3'")
    db.embed_pending()
    db.execute("ALTER RETRIEVAL INDEX s_ri REBUILD EMBED WITH 'm' ASYNC")                          # a second generation
    db.embed_pending()
    db.execute("INSERT INTO s VALUES (500, '半導體製程在重建期間寫入')")
    db.embed_pending()
    db.execute("ALTER RETRIEVAL INDEX s_ri SWITCH")
    db.execute("INSERT INTO s VALUES (501, '半導體製程在切換之後寫入')")
    db.embed_pending()
    db.execute("ALTER RETRIEVAL INDEX s_ri ROLLBACK")
    db.execute("ALTER RETRIEVAL INDEX s_ri SWITCH")
    db.execute("ALTER RETRIEVAL INDEX s_ri DROP GENERATION 1")
    db.execute("CREATE TABLE gone (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX gone_ri ON gone (body)")
    db.execute("INSERT INTO gone VALUES (1, '會被丟掉')")
    db.execute("DROP RETRIEVAL INDEX gone_ri")
    db.execute("DROP TABLE gone")
    st = db.status()
    print(json.dumps({"csn": st["csn"], "log": st["storage"]["wal_bytes_since_checkpoint"], "budget": st["storage"]["memory_budget"], "answers": answers(db)}), flush=True)
    time.sleep(120)
    sys.exit(0)

writer, wb, ob = sys.argv[2], sys.argv[3], sys.argv[4]
child = subprocess.Popen([writer, "-X", "utf8", __file__, path, writer, wb, ob, "child"], stdout=subprocess.PIPE, text=True, encoding="utf-8")
line = child.stdout.readline()
subprocess.run(["taskkill", "/F", "/T", "/PID", str(child.pid)], capture_output=True)
child.wait()
if not line.strip():
    raise SystemExit("the writer printed nothing")
said = json.loads(line)
for attempt in range(100):
    try:
        db = qsql.connect(path, keep_free_pages=True, background=False, **budget(ob))
        break
    except qsql.BusyError:
        time.sleep(0.1)
else:
    raise SystemExit("the writer still holds the file")
got = answers(db)
st = db.status()
check = db.execute("SELECT check()").rows
differ = [name for name in said["answers"] if got.get(name) != said["answers"][name]]
empty = [name for name, rows in got.items() if not rows]
db.execute("INSERT INTO g VALUES (9000, 'k1', '重播之後寫入', ?)", (PROBE,))
db.close()
with qsql.connect(path, background=False, **budget(ob)) as db:
    last = db.execute("SELECT id FROM retrieve(g_ri, mode => 'dense', vector => ?) LIMIT 2", (PROBE,)).rows
    again = answers(db)
    check2 = db.execute("SELECT check()").rows
later = [name for name in said["answers"] if name not in ("given vectors", "given vectors, both", "indexes") and again.get(name) != said["answers"][name]]
ok = not (differ or later or empty or st["csn"] != said["csn"] or check != [(1,)] or check2 != [(1,)] or sorted(r[0] for r in last) != [7, 9000])
print(f"written under budget {said['budget']}: commit {said['csn']}, {said['log']} bytes of log; opened under budget {st['storage']['memory_budget']}: commit {st['csn']}, {st['storage']['wal_bytes_since_checkpoint']} bytes replayed; "
      f"indexes {got['indexes']}; rows {got['rows']}, long rows {got['long rows']}; answers with no row {empty}; answers that differ {differ}; check() {check} {check2}; "
      f"a row written after the replay is found: {sorted(r[0] for r in last) == [7, 9000]}; after closing and opening, answers that differ: {later} -> {'ok' if ok else 'BAD'}")
