"""model_fails.py DIR: a model that gives no answer, rejects some texts, fails a query or a commit;
and the texts a chunked index sends it."""
import json, os, sys, threading, time
from http.server import BaseHTTPRequestHandler, HTTPServer

import qsql

work = sys.argv[1]
os.makedirs(work)
BAD = []
S = {"mode": "ok", "requests": 0, "texts": []}
DIM = 8


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        texts = body["input"] if isinstance(body["input"], list) else [body["input"]]
        S["requests"] += 1
        code = 200
        if S["mode"] in ("503", "429", "401", "500"):
            code = int(S["mode"])
        elif S["mode"] == "marker" and any("壞掉" in t for t in texts):
            code = 400
        if code != 200:
            out = json.dumps({"error": {"message": f"stand-in says {code}"}}).encode()
        else:
            S["texts"].extend(texts)
            out = json.dumps({"data": [{"index": i, "embedding": [float((len(t) * (k + 3)) % 11) for k in range(DIM)]} for i, t in enumerate(texts)]}).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


srv = HTTPServer(("127.0.0.1", 0), H)
threading.Thread(target=srv.serve_forever, daemon=True).start()
URL = f"http://127.0.0.1:{srv.server_port}/v1/embeddings"


def want(name, ok, shown=None):
    if not ok:
        BAD.append((name, shown))
    print(("ok  " if ok else "BAD ") + name, "" if shown is None else shown)


def state(db):
    r = db.retrieval_indexes()[0]
    return r["chunks"], r["current"], r["pending"], r["failed"]


def fresh(name, extra="ASYNC"):
    d = qsql.connect(os.path.join(work, name), background=False)
    d.register_http_embedder("m", DIM, URL)
    d.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
    d.execute(f"CREATE RETRIEVAL INDEX ri ON t (body) EMBED WITH 'm' {extra}")
    return d


# no answer: one request per embed_pending(), nothing marked as failed
for mode in ("503", "429"):
    d = fresh(f"none_{mode}.qsql")
    d.executemany("INSERT INTO t VALUES (?, ?)", [(i, f"第 {i} 段") for i in range(40)])
    S.update(mode=mode, requests=0)
    for _ in range(3):
        try:
            d.embed_pending()
        except qsql.Error:
            pass
    want(f"{mode}: one request per embed_pending(), nothing failed", S["requests"] == 3 and state(d) == (40, 0, 40, 0), (S["requests"], state(d)))
    S.update(mode="ok")
    time.sleep(1.2)
    for _ in range(5):
        d.embed_pending()
    want(f"{mode}: once the model answers every chunk gets its vector", state(d) == (40, 40, 0, 0), state(d))
    d.close()

# rejected texts are marked, the others are not kept waiting
d = fresh("marker.qsql")
rows = [(i, ("壞掉的文字 " if i % 7 == 0 else "正常的文字 ") + str(i)) for i in range(60)]
d.executemany("INSERT INTO t VALUES (?, ?)", rows)
S.update(mode="marker", requests=0, texts=[])
for _ in range(30):
    try:
        d.embed_pending()
    except qsql.Error:
        pass
    if state(d)[2] == 0:
        break
bad = sum(1 for i, _ in rows if i % 7 == 0)
want("rejected texts are marked failed, the rest embedded", state(d) == (60, 60 - bad, 0, bad), state(d))
want("last_error says why", "400" in str(d.retrieval_indexes()[0]["last_error"]), d.retrieval_indexes()[0]["last_error"])
# queries: without a mode, answered from the text alone when the model fails
S.update(mode="500")
time.sleep(1.2)
found = d.execute("SELECT id FROM retrieve(ri, text => ?) LIMIT 3", ("正常的文字",))
want("a query without mode falls back to the text", len(found) == 3 and found.fallback is not None, found.fallback)
try:
    d.execute("SELECT id FROM retrieve(ri, mode => 'hybrid', text => ?) LIMIT 3", ("正常的文字",)).fetchall()
    got = "answered"
except qsql.Error as e:
    got = type(e).__name__
want("with mode => 'hybrid' it is an error", got != "answered", got)
S.update(mode="ok", requests=0)
time.sleep(1.2)
found = d.execute("SELECT id FROM retrieve(ri, text => ?) LIMIT 3", ("正常的文字",))
want("once the model answers the query is hybrid again", found.fallback is None and S["requests"] == 1, (found.fallback, S["requests"]))
d.close()

# a commit the model fails (synchronous index): the statement fails, nothing is written, a later write works
S.update(mode="ok")
d = fresh("sync.qsql", extra="")
d.execute("INSERT INTO t VALUES (1, '第一列')")
S.update(mode="500")
try:
    d.execute("INSERT INTO t VALUES (2, '第二列')")
    got = "written"
except qsql.Error as e:
    got = type(e).__name__
want("a single statement the model fails: an error, not in a transaction, row not written", got != "written" and not d.in_transaction and d.execute("SELECT count(*) FROM t").scalar() == 1, got)
d.begin()
d.execute("INSERT INTO t VALUES (3, '第三列')")
try:
    d.commit()
    got = "committed"
except qsql.Error as e:
    got = type(e).__name__ + ": " + str(e)[:160]
want("begin()/commit() the model fails: the caller's transaction stays open and the message says so", got != "committed" and d.in_transaction, got)
S.update(mode="ok")
time.sleep(1.2)
d.commit()
d.execute("INSERT INTO t VALUES (4, '第四列')")
want("then the commit and a later write work", d.execute("SELECT count(*) FROM t").scalar() == 3 and state(d)[:3] == (3, 3, 0), (d.execute("SELECT count(*) FROM t").scalar(), state(d)))
d.close()

# a chunked index: the model gets the chunks, each a piece of the row's text
S.update(mode="ok", requests=0, texts=[])
d = fresh("chunks.qsql", extra="CHUNK 40 OVERLAP 8")
long = "颱風來襲時，各機關停班停課的標準與通報流程如下。\n\n第一，中央氣象署發布陸上颱風警報後，地方政府依風力與雨量預報決定是否停止上班上課。\n第二，決定應於前一日晚間十時前公告。第三，交通中斷的地區可以另行宣布。"
d.execute("INSERT INTO t VALUES (1, ?)", (long,))
d.execute("INSERT INTO t VALUES (2, '短的一列')")
n = state(d)[0]
sent = list(S["texts"])
want("N chunks cost N texts", len(sent) == n and n > 3, (len(sent), n))
want("every text sent is a piece of its row", all(t in long or t == "短的一列" for t in sent), [t for t in sent if t not in long and t != "短的一列"])
want("no chunk is longer than asked for", all(len(t) <= 40 for t in sent), [len(t) for t in sent])
d.close()
d = qsql.connect(os.path.join(work, "chunks.qsql"), background=False)
d.register_http_embedder("m", DIM, URL)
want("after closing and opening the chunks are there", state(d)[:3] == (n, n, 0), state(d))
r = d.execute("SELECT id FROM retrieve(ri, text => '晚間十時前公告') LIMIT 1").fetchall()
want("and a query finds the row", [tuple(x) for x in r] == [(1,)], r)
d.execute("UPDATE t SET body = body || '。補充一句。' WHERE id = 2")
want("check()", d.execute("SELECT check()").scalar() == 1)
d.close()
print("BAD:", BAD)
