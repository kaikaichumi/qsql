"""The edges of writing the text index, driven through the package: a transaction of more
chunks than one batch of pending changes holds (65,536) against the same rows in small ones,
one row of 68,000 chunks, a term more often than 65,535 times, 140,000 rows without a term,
texts read back before and after a checkpoint, and files of 0.13.0 that are written to and
vacuumed with the new chunks still in memory. `check()` after every step.

    python -X utf8 lexical_edges.py DIR FIXTURES OUT.json

FIXTURES is engine/crates/qsql-core/tests/data. Ends in `BAD: []`; OUT.json holds every answer
with its scores, and is the same bytes from every build that answers alike (`cmp`).
"""
import hashlib, json, random, shutil, sys, time
from pathlib import Path

import qsql

work, fixtures, out = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
work.mkdir(parents=True)
res, bad = {}, []
W = ["颱風", "停班停課", "公告", "所得稅", "申報", "捷運", "路線", "半導體", "製程", "憲法", "alpha", "beta", "gamma-7", "𠮷野家", "🙂"]


def body(i, v=0):
    r = random.Random(i * 31 + v)
    return " ".join(r.choice(W) for _ in range(r.randint(1, 6))) + f" w{i % 997}"


def ask(db, index="t_ri", table="t"):
    a = {}
    for q in ["颱風", "停班停課 公告", "alpha w7", "𠮷野家", "w996 🙂 半導體", "zzz", "憲法 gamma-7 製程 beta"]:
        a[q] = [[c if not isinstance(c, float) else round(c, 9) for c in r] for r in db.execute(f"SELECT id, score FROM retrieve({index}, text => ?) ORDER BY score DESC, id LIMIT 50", (q,)).rows]
    a["sum"] = [list(r) for r in db.execute(f"SELECT count(*), sum(id), sum(length(body)) FROM {table}").rows]
    ix = [i for i in db.retrieval_indexes() if i["name"] == index][0]
    a["ix"] = [ix["documents"], ix["chunks"]]
    return a


def stage(name, db, **k):
    t = time.perf_counter()
    res[name] = ask(db, **k)
    db.check()
    print(name, res[name]["ix"], "%.2fs" % (time.perf_counter() - t), flush=True)


def same(x, y):
    if res[x] != res[y]:
        bad.append(f"{x} != {y}: {[q for q in res[x] if res[x][q] != res[y][q]]}")


N = 70_000
# 1: a transaction of more chunks than one batch holds, against the same rows in small ones
for name, txn in (("one", N), ("small", 1000)):
    p = work / f"many-{name}.qsql"
    db = qsql.connect(str(p))
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX t_ri ON t (body)")
    t = time.perf_counter()
    for s in range(0, N, txn):
        db.executemany("INSERT INTO t VALUES (?, ?)", [(i, body(i)) for i in range(s, min(N, s + txn))])
    print(name, "load %.2fs" % (time.perf_counter() - t))
    stage(f"many-{name}-insert", db)
    for s in range(0, N, txn):
        db.executemany("UPDATE t SET body = ? WHERE id = ?", [(body(i, 1), i) for i in range(s, min(N, s + txn))])
    stage(f"many-{name}-update", db)
    # everything rolled back: nothing of it
    db.begin()
    db.execute("DELETE FROM t")
    db.executemany("INSERT INTO t VALUES (?, ?)", [(i, "zzz " + body(i)) for i in range(N)])
    db.rollback()
    stage(f"many-{name}-rolled-back", db)
    with db.transaction():
        db.execute("DELETE FROM t WHERE id % 2 = 0")
        db.executemany("INSERT INTO t VALUES (?, ?)", [(i, body(i, 2)) for i in range(0, N, 4)])
        db.execute("DELETE FROM t WHERE id % 8 = 0")
        db.executemany("INSERT INTO t VALUES (?, ?)", [(i, body(i, 3)) for i in range(0, N, 16)])
    stage(f"many-{name}-mixed", db)
    db.close()
    db = qsql.connect(str(p))
    stage(f"many-{name}-opened", db)
    db.close()
    same(f"many-{name}-update", f"many-{name}-rolled-back")
    same(f"many-{name}-mixed", f"many-{name}-opened")
for s in ("insert", "update", "mixed", "opened"):
    same(f"many-one-{s}", f"many-small-{s}")

# 2: one row of more chunks than a batch holds
db = qsql.connect(str(work / "long.qsql"))
db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX t_ri ON t (body) CHUNK 20")
db.execute("INSERT INTO t VALUES (1, ?)", ("".join(f"第{i}段颱風停課公告，路線{i % 89}w{i % 997}改道行駛。\n" for i in range(68_000)),))
db.executemany("INSERT INTO t VALUES (?, ?)", [(i, body(i)) for i in range(2, 500)])
stage("long", db)
db.execute("UPDATE t SET body = replace(body, '改道', '照常') WHERE id = 1")
stage("long-update", db)
res["long-text"] = [[r[0], r[1], hashlib.md5(r[2].encode()).hexdigest()] for r in db.execute("SELECT doc_id, ordinal, text FROM retrieve(t_ri, text => '第67999段 照常') LIMIT 20").rows]
db.execute("DELETE FROM t WHERE id = 1")
stage("long-deleted", db)
db.close()

# 3: a term more often than 65,535 times, a text of more than 65,535 terms
db = qsql.connect(str(work / "tf.qsql"))
db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX t_ri ON t (body)")
db.executemany("INSERT INTO t VALUES (?, ?)", [(1, "zzz " * 70_000), (2, "zzz " * 65_535), (3, "zzz " * 65_536 + "颱風"), (4, "zzz 颱風"), (5, " ".join(f"u{i}" for i in range(200_000)) + " zzz")] + [(i, body(i)) for i in range(6, 400)])
stage("tf", db)
res["tf-u"] = [list(r) for r in db.execute("SELECT id, round(score, 9) FROM retrieve(t_ri, text => 'u199999 u0 u65536') LIMIT 5").rows]
db.close(); db = qsql.connect(str(work / "tf.qsql")); stage("tf-opened", db); same("tf", "tf-opened")
db.execute("DELETE FROM t WHERE id IN (1, 5)"); stage("tf-deleted", db); db.close()

# 4: chunks without a term: more of them than a batch holds, and rows with text among them
db = qsql.connect(str(work / "empty.qsql"))
db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX t_ri ON t (body)")
db.executemany("INSERT INTO t VALUES (?, ?)", [(i, ["。！", "", None, "  "][i % 4]) if i % 20_000 else (i, body(i)) for i in range(140_000)])
stage("empty", db)
db.execute("DELETE FROM t WHERE id % 3 = 0"); stage("empty-deleted", db)
db.execute("UPDATE t SET body = '颱風 🙂' WHERE id % 1000 = 1"); stage("empty-filled", db)
db.close()

# 5: texts come back as they went in before any checkpoint, after one, and after opening
texts = {i: t for i, t in enumerate(["𠮷" * 300 + " q0", "e\u0301 cafe\u0301 q1", "\u0000nul\u0000 q2", "🙂👨‍👩‍👧 q3", "行\r\n尾\t q4", "a" * 100_000 + " q5", "q6"])}
db = qsql.connect(str(work / "texts.qsql"))
db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)")
db.execute("CREATE RETRIEVAL INDEX t_ri ON t (body)")
db.executemany("INSERT INTO t VALUES (?, ?)", list(texts.items()))
for when in ("fresh", "checkpoint", "opened"):
    if when == "checkpoint": db.checkpoint()
    if when == "opened": db.close(); db = qsql.connect(str(work / "texts.qsql"))
    for i, t in texts.items():
        got = [r[0] for r in db.execute("SELECT text FROM retrieve(t_ri, text => ?) WHERE id = ? LIMIT 3", (f"q{i}", i)).rows]
        if got != [t]: bad.append(f"text {i} {when}: {len(got)} {[g[:20] for g in got]}")
db.close()

# 6: a file of 0.13.0, written to and then vacuumed with the new chunks still in memory
def v8(k): return [((k * k + k * 37 + d * 29 + d * d * k) % 211) / 211.0 for d in range(8)]
def papers(db):
    return dict(
        t=[list(r) for r in db.execute("SELECT id, round(score, 9), text FROM retrieve(papers_ri, text => '颱風 w17 詞5 zznew') LIMIT 30").rows],
        v=[list(r) for r in db.execute("SELECT id, round(score, 6) FROM retrieve(papers_ri, vector => ?) LIMIT 30", (v8(77),)).rows],
        h=[list(r) for r in db.execute("SELECT id FROM retrieve(papers_ri, text => 'zznew w123', vector => ?) LIMIT 30", (v8(9),)).rows],
        s=[list(r) for r in db.execute("SELECT count(*), sum(length(body)) FROM papers").rows])
for src in ("e11_clean.qsql", "e11_log.qsql"):
    p = work / src
    shutil.copyfile(fixtures / src, p)
    db = qsql.connect(str(p))
    cols = len(db.execute("SELECT * FROM papers LIMIT 1").rows[0])
    with db.transaction():
        db.executemany("INSERT INTO papers VALUES (?, ?, ?, ?, ?)", [(10_000 + i, f"題目 {i}", f"zznew 颱風 w{i % 50} " * (1 + i % 40), v8(i), f"t{i % 10}") for i in range(3000)])
        db.execute("UPDATE papers SET body = body || ' zznew' WHERE id < 60")
        db.execute("DELETE FROM papers WHERE id % 9 = 4")
    a = papers(db); st = db.status()["storage"]
    res[src] = a
    print(src, "older_layouts", st["older_layouts"], a["s"], flush=True)
    freed = db.vacuum(); db.check()
    if papers(db) != a: bad.append(f"{src}: answers differ after vacuum")
    if db.status()["storage"]["older_layouts"]: bad.append(f"{src}: still older")
    db.execute("UPDATE papers SET body = 'zznew 之後' WHERE id = 10001"); b = papers(db)
    db.close(); db = qsql.connect(str(p)); db.check()
    if papers(db) != b: bad.append(f"{src}: answers differ after opening")
    res[src + "-b"] = b
    if db.vacuum() < 0: bad.append("vacuum")
    db.close()
    # and kept in the old layout by a checkpoint instead
    shutil.copyfile(fixtures / src, p)
    db = qsql.connect(str(p), keep_free_pages=True)
    db.execute("INSERT INTO papers VALUES (?, ?, ?, ?, ?)", (9999, "x", "zznew 舊 格式", v8(3), "t1"))
    a = papers(db); db.checkpoint(); c = papers(db); db.close(); db = qsql.connect(str(p), keep_free_pages=True); o = papers(db)
    if not a == c == o: bad.append(f"{src}: old layout checkpoint")
    print("  after a checkpoint older_layouts", db.status()["storage"]["older_layouts"], "freed", freed)
    db.close()

json.dump(res, open(out, "w", encoding="utf-8"), ensure_ascii=False)
print("sizes", {p.name: p.stat().st_size for p in sorted(work.iterdir())})
print("BAD:", bad)
