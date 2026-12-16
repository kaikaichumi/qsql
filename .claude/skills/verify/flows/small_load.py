"""What a load that fits the budget many times over takes, transaction by transaction, and
what a checkpoint after it gives back.

    python -X utf8 small_load.py FILE PASSAGES.jsonl VECTORS.npy ROWS DIM ROWS_A_TRANSACTION [BUDGET] [novec]

The build under test is the interpreter that runs this (it needs numpy and psutil). FILE must
not exist. DIM takes the first DIM numbers of every vector; `novec` loads the texts alone.
BUDGET is a size such as 192M, or `default`.

No checkpoint happens during such a load (one is due at 64 MiB of log, or when what waits
for it is more than a quarter of the budget), so what the text index holds of the rows stays
in memory as it is while it can change: `resident` after the last transaction. `over
before` is what the commit of a transaction took on top of the level before it, sampled
every 5 ms. The figures of the process are what it allocated (private bytes) over its
level before `qsql.connect`; the settled ones are read 1.5 s later.
"""
import json
import os
import sys
import threading
import time

import numpy as np
import psutil

import qsql

M = 2**20


def main(path, passages, npy, n, dim, txn, budget="default", what=""):
    n, dim, txn = int(n), int(dim), int(txn)
    texts = []
    with open(passages, encoding="utf-8") as f:
        for line in f:
            texts.append(json.loads(line)["text"])
            if len(texts) == n:
                break
    vecs = np.array(np.load(npy, mmap_mode="r")[:n, :dim], dtype=np.float32)
    me = psutil.Process()
    private = lambda: me.memory_info().private
    base = private()
    high = [base]

    def watch():
        while True:
            high[0] = max(high[0], private())
            time.sleep(0.005)

    threading.Thread(target=watch, daemon=True).start()
    mib = lambda b: round(b / M, 1)
    db = qsql.connect(path) if budget == "default" else qsql.connect(path, memory_budget=budget)
    if what == "novec":
        db.execute("CREATE TABLE passages (id TEXT PRIMARY KEY, source TEXT NOT NULL, bucket INTEGER NOT NULL, body TEXT)")
        db.execute("CREATE RETRIEVAL INDEX p_ri ON passages (body) FILTER (source, bucket)")
        sql = "INSERT INTO passages VALUES (?, ?, ?, ?)"
        row = lambda i: (f"p{i:07d}", f"s{i % 7}", i % 100, texts[i])
    else:
        db.execute(f"CREATE TABLE passages (id TEXT PRIMARY KEY, source TEXT NOT NULL, bucket INTEGER NOT NULL, body TEXT, emb VECTOR({dim}))")
        db.execute("CREATE RETRIEVAL INDEX p_ri ON passages (body) VECTOR emb FILTER (source, bucket)")
        sql = "INSERT INTO passages VALUES (?, ?, ?, ?, ?)"
        row = lambda i: (f"p{i:07d}", f"s{i % 7}", i % 100, texts[i], vecs[i])

    def state(what, **more):
        st = db.status()["storage"]
        print(json.dumps({"": what, **more, "resident": mib(st["resident_bytes"]), "pool": mib(st["pool_pages"] * 16384), "file": mib(os.path.getsize(path)), "checkpoints": st["checkpoints"]}))

    def queries():
        for i in range(200):
            db.execute("SELECT id, score FROM retrieve(p_ri, text => ?) LIMIT 10", (texts[i * 13 % n][:12],)).rows
            if what != "novec":
                db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) LIMIT 10", (vecs[i * 7 % n],)).rows

    print(json.dumps({"rows": n, "text MiB": mib(sum(len(t.encode()) for t in texts)), "vectors MiB": 0 if what == "novec" else mib(vecs.nbytes)}))
    highest = 0
    started = time.perf_counter()
    for s in range(0, n, txn):
        rows = [row(i) for i in range(s, min(n, s + txn))]
        before = private()
        high[0] = before
        db.executemany(sql, rows)
        highest = max(highest, high[0] - base)
        state(f"transaction from row {s}", **{"over before": mib(high[0] - before), "process": mib(private() - base)})
        del rows
    took = time.perf_counter() - started
    time.sleep(1.5)
    state("loaded, settled", seconds=round(took, 2), highest=mib(highest), process=mib(private() - base))
    queries()
    time.sleep(1.5)
    state("after 200 rounds of queries", process=mib(private() - base))
    started = time.perf_counter()
    db.checkpoint()
    took = time.perf_counter() - started
    time.sleep(1.5)
    state("after checkpoint()", seconds=round(took, 2), process=mib(private() - base))
    queries()
    time.sleep(1.5)
    state("after 200 rounds of queries", process=mib(private() - base))
    started = time.perf_counter()
    db.close()
    print(json.dumps({"": "closed", "seconds": round(time.perf_counter() - started, 2), "file": mib(os.path.getsize(path))}))


if __name__ == "__main__":
    main(*sys.argv[1:])
