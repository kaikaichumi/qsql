"""What a process holds after a load, after a large result and after closing the database:
read at once and 1.5 s later, beside what the engine counts as its own.

    python -X utf8 memory_after.py FILE PASSAGES.jsonl VECTORS.npy ROWS BUDGET ROWS_A_TRANSACTION

The build under test is the interpreter that runs this (it needs numpy and psutil). FILE must
not exist. BUDGET is a size such as 192M, or `default`. The table and the index are those of
`harness/scripts/budget_compare.py`.

At once the process still holds what it has just freed and Windows has not taken back: read
the second figure. What a change of the engine moves is its own count (`resident`: what it
holds outside its page pool).
"""
import gc
import json
import os
import sys
import time

import numpy as np
import psutil

import qsql

M = 2**20


def main(path, passages, npy, n, budget, txn):
    n, txn = int(n), int(txn)
    texts = []
    with open(passages, encoding="utf-8") as f:
        for line in f:
            texts.append(json.loads(line)["text"])
            if len(texts) == n:
                break
    vecs = np.array(np.load(npy, mmap_mode="r")[:n], dtype=np.float32)
    if os.path.exists(path):
        raise SystemExit(f"{path} exists")
    me = psutil.Process()
    base = me.memory_info().private
    db = qsql.connect(path, memory_budget=None if budget == "default" else budget)

    def held():
        return (me.memory_info().private - base) / M

    def say(what, counted=True):
        engine = ""
        if counted:
            s = db.status()["storage"]
            engine = f"   (the engine counts {(s['resident_bytes'] + s['pool_pages'] * 16384) / M:6.1f}: resident {s['resident_bytes'] / M:5.1f}, pool {s['pool_pages'] * 16384 / M:6.1f})"
        at_once = held()
        time.sleep(1.5)
        print(f"{what:<34} process {at_once:7.1f} MiB, 1.5 s later {held():7.1f}{engine}", flush=True)

    db.execute(f"CREATE TABLE passages (id TEXT PRIMARY KEY, source TEXT NOT NULL, bucket INTEGER NOT NULL, body TEXT, emb VECTOR({vecs.shape[1]}))")
    db.execute("CREATE RETRIEVAL INDEX p_ri ON passages (body) VECTOR emb FILTER (source, bucket)")
    t = time.perf_counter()
    for s in range(0, n, txn):
        db.executemany("INSERT INTO passages VALUES (?, ?, ?, ?, ?)", [(f"p{i:07d}", f"s{i % 7}", i % 100, texts[i], vecs[i]) for i in range(s, min(n, s + txn))])
    say(f"loaded in {time.perf_counter() - t:5.1f} s:")
    rows = db.execute(f"SELECT id, body, emb FROM passages LIMIT {min(n, 20000)}").rows
    del rows
    gc.collect()
    say("after a result of 20,000 rows:")
    db.close()
    say("closed:", counted=False)
    os.remove(path)


if __name__ == "__main__":
    main(*sys.argv[1:7])
