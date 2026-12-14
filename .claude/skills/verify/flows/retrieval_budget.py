"""A small retrieval database (passages with vectors of 1024), loaded and queried with or without a memory budget.
    python retrieval_budget.py <default | unlimited | size> <file> <passages.jsonl> <vectors.npy> [rows]"""
import json, os, sys, time

import numpy as np
import psutil
import qsql

mode, path, passages, npy = sys.argv[1:5]
N = int(sys.argv[5]) if len(sys.argv) > 5 else 20000
budget = None if mode == "default" else mode
texts = []
with open(passages, encoding="utf-8") as f:
    for line in f:
        texts.append(json.loads(line)["text"])
        if len(texts) == N:
            break
vecs = np.array(np.load(npy, mmap_mode="r")[:N], dtype=np.float32)
dim = vecs.shape[1]
me = psutil.Process()
base = me.memory_info().private
if os.path.exists(path):
    os.remove(path)
out = {"mode": mode}
t0 = time.perf_counter()
db = qsql.connect(path, memory_budget=budget)
db.execute(f"CREATE TABLE p (id INTEGER PRIMARY KEY, bucket INTEGER NOT NULL, body TEXT, emb VECTOR({dim}))")
db.execute("CREATE RETRIEVAL INDEX p_ri ON p (body) VECTOR emb FILTER (bucket)")
for s in range(0, N, 1000):
    with db.transaction():
        db.executemany("INSERT INTO p VALUES (?, ?, ?, ?)", [(i, i % 100, texts[i], vecs[i].tolist()) for i in range(s, min(N, s + 1000))])
out["load_s"] = round(time.perf_counter() - t0, 2)
db.close()
out["file_mb"] = round(os.path.getsize(path) / 1e6, 1)
t0 = time.perf_counter()
db = qsql.connect(path, memory_budget=budget)
db.execute("SELECT count(*) FROM p").rows
out["open_ms"] = round((time.perf_counter() - t0) * 1000, 1)
words = ["颱風", "所得稅 申報", "捷運 路線", "半導體 製程", "憲法 條文", "健保 給付", "地震 災害", "大學 入學", "選舉 投票", "鐵路 車站"]
probes = [vecs[(i * 997) % N].tolist() for i in range(40)]


def timed(name, n, fn):
    for label in ("first", "again"):
        t = time.perf_counter()
        for i in range(n):
            fn(i)
        out[f"{name} ms ({label})"] = round((time.perf_counter() - t) * 1000 / n, 3)


timed("lexical top 10", 300, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'lexical', text => ?) LIMIT 10", (words[i % 10],)).rows)
timed("dense exact top 10", 40, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) LIMIT 10", (probes[i],)).rows)
timed("hybrid top 10", 40, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, text => ?, vector => ?) LIMIT 10", (words[i % 10], probes[i])).rows)
timed("dense, bucket < 10", 40, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) WHERE bucket < 10 LIMIT 10", (probes[i],)).rows)
timed("row by key", 20000, lambda i: db.execute("SELECT body FROM p WHERE id = ?", ((i * 7919) % N,)).rows)
st = db.status()["storage"]
mi = me.memory_info()
out["private_mb"] = round((mi.private - base) / 2**20)
out["peak_private_mb"] = round((mi.peak_pagefile - base) / 2**20)
out["pool_mb"] = round(st["pool_pages"] * 16 / 1024)
out["engine_mb"] = round(st["resident_bytes"] / 2**20)
db.close()
print(json.dumps(out, ensure_ascii=False))
