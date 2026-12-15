"""Memory and speed of Qsql under a memory budget, through Python: the numbers of the table in
docs/operations.md and of engine/README.md. One process loads, another queries, because what
a load leaves behind in the process would be counted with the queries otherwise.

    .venv/Scripts/python.exe scripts/budget_compare.py load  BUDGET FILE PASSAGES.jsonl VECTORS.npy ROWS [ROWS A TRANSACTION]
    .venv/Scripts/python.exe scripts/budget_compare.py query BUDGET FILE VECTORS.npy ROWS

BUDGET is `default` (no budget named: what `qsql.connect` gives), `unlimited`, or a size such
as `512M` or `4G`. PASSAGES.jsonl has one object with a `text` a line, VECTORS.npy the vectors
of those lines (eval/build/passages.all.jsonl and eval/vectors/*.npy). The table and the index
are the comparison's (qsql_at/compare/systems.py).

Memory is what the process allocated for itself (its private bytes) over its level just before
the file is opened, sampled every 20 ms. Not its working set: that also counts the pages of
the memory-mapped vector file this script has read. The level is read twice: at once, and
`settled`, 1.5 s later. At once it holds what the process has just freed (the last commit of
a load, a large result) and Windows has not taken back yet, which it does within a second:
150 to 180 MiB after a load in transactions of 5,000 rows, in most runs and not in all. So
compare the settled figures, and two builds or two budgets in runs that take turns. One line
of JSON is printed.
"""
import json
import os
import sys
import threading
import time

import numpy as np
import psutil

import qsql

WORDS = ["颱風", "所得稅 申報", "捷運 路線", "半導體 製程", "憲法 條文", "健保 給付", "地震 災害", "大學 入學", "選舉 投票", "鐵路 車站",
         "颱風 停班 停課", "銀行 利率", "電影 導演", "棒球 比賽", "氣候 變遷", "人工智慧 模型", "古蹟 修復", "河川 汙染", "疫苗 接種", "國會 法案"]


# How long after a load or a pass of queries the level of the process is read again.
SETTLE = 1.5


class Level:
    """The private bytes of this process over where they stood when this was made."""

    def __init__(self):
        self.me = psutil.Process()
        self.base = self.private()
        self.high = self.base
        threading.Thread(target=self.watch, daemon=True).start()

    def private(self):
        info = self.me.memory_info()
        # Windows says what the process allocated for itself; elsewhere what is resident and
        # not shared (file pages that are mapped are shared)
        return getattr(info, "private", None) or info.rss - getattr(info, "shared", 0)

    def watch(self):
        while True:
            self.high = max(self.high, self.private())
            time.sleep(0.02)

    def now(self):
        return round((self.private() - self.base) / 2**20)

    def highest(self):
        return round((max(self.high, self.private()) - self.base) / 2**20)


def mib(budget):
    return None if budget is None else budget >> 20


def load(budget, path, passages, npy, n, txn):
    texts = []
    with open(passages, encoding="utf-8") as f:
        for line in f:
            texts.append(json.loads(line)["text"])
            if len(texts) == n:
                break
    vecs = np.array(np.load(npy, mmap_mode="r")[:n], dtype=np.float32)
    if os.path.exists(path):
        os.remove(path)
    level = Level()
    t0 = time.perf_counter()
    db = qsql.connect(path, memory_budget=budget)
    out = {"budget MiB": mib(db.status()["storage"]["memory_budget"]), "rows a transaction": txn}
    db.execute(f"CREATE TABLE passages (id TEXT PRIMARY KEY, source TEXT NOT NULL, bucket INTEGER NOT NULL, body TEXT, emb VECTOR({vecs.shape[1]}))")
    db.execute("CREATE RETRIEVAL INDEX p_ri ON passages (body) VECTOR emb FILTER (source, bucket)")
    for s in range(0, n, txn):
        db.executemany("INSERT INTO passages VALUES (?, ?, ?, ?, ?)", [(f"p{i:07d}", f"s{i % 7}", i % 100, texts[i], vecs[i]) for i in range(s, min(n, s + txn))])
    out["load s"] = round(time.perf_counter() - t0, 1)
    out["MiB after the load"] = level.now()
    time.sleep(SETTLE)
    out["MiB after the load, settled"] = level.now()
    storage = db.status()["storage"]
    out["the engine's own count MiB"] = round((storage["pool_pages"] * 16384 + storage["resident_bytes"]) / 2**20)
    db.close()
    out["highest MiB"] = level.highest()
    out["file MiB"] = round(os.path.getsize(path) / 2**20)
    return out


def query(budget, path, npy, n):
    vecs = np.load(npy, mmap_mode="r")
    probes = [np.array(vecs[(i * 997 + 13) % n], dtype=np.float32) for i in range(40)]
    del vecs
    level = Level()
    t0 = time.perf_counter()
    db = qsql.connect(path, memory_budget=budget)
    rows = db.execute("SELECT count(*) FROM passages").scalar()
    out = {"budget MiB": mib(db.status()["storage"]["memory_budget"]), "open ms": round((time.perf_counter() - t0) * 1000, 1), "rows": rows}
    kinds = [
        ("lexical", 120, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'lexical', text => ?) LIMIT 100", (WORDS[i % 20],)).rows),
        ("dense", 40, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) LIMIT 100", (probes[i],)).rows),
        ("hybrid", 40, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, text => ?, vector => ?) LIMIT 100", (WORDS[i % 20], probes[i])).rows),
        ("dense, bucket < 10", 40, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?) WHERE bucket < 10 LIMIT 100", (probes[i],)).rows),
        ("lexical, bucket < 10", 120, lambda i: db.execute("SELECT id, score FROM retrieve(p_ri, mode => 'lexical', text => ?) WHERE bucket < 10 LIMIT 100", (WORDS[i % 20],)).rows),
        ("row by key", 5000, lambda i: db.execute("SELECT body FROM passages WHERE id = ?", (f"p{(i * 7919) % n:07d}",)).rows),
    ]
    for turn in ("first", "second", "third"):
        for name, count, fn in kinds:
            t = time.perf_counter()
            for i in range(count):
                fn(i)
            out[f"{name} ms ({turn})"] = round((time.perf_counter() - t) * 1000 / count, 3)
        out[f"MiB after the {turn} pass"] = level.now()
    time.sleep(SETTLE)
    out["MiB after the third pass, settled"] = level.now()
    storage = db.status()["storage"]
    out["the engine's own count MiB"] = round((storage["pool_pages"] * 16384 + storage["resident_bytes"]) / 2**20)
    out["highest MiB"] = level.highest()
    db.close()
    return out


def main(argv):
    if len(argv) < 5:
        raise SystemExit(__doc__)
    phase, mode, path = argv[:3]
    budget = None if mode == "default" else mode
    if phase == "load":
        out = load(budget, path, argv[3], argv[4], int(argv[5]), int(argv[6]) if len(argv) > 6 else 5000)
    elif phase == "query":
        out = query(budget, path, argv[3], int(argv[4]))
    else:
        raise SystemExit(__doc__)
    print(json.dumps({"phase": phase, "budget": mode, "qsql": qsql.__version__, **out}, ensure_ascii=False))


if __name__ == "__main__":
    main(sys.argv[1:])
