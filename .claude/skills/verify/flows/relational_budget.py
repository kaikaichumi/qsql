"""The harness's relational benchmark on Qsql alone, with or without a memory budget.
    python relational_budget.py <default | unlimited | size> <work dir> [rows]"""
import functools, json, sys
from pathlib import Path

import psutil
import qsql
from qsql_at.compare import relational

mode, work = sys.argv[1], Path(sys.argv[2])
rows = int(sys.argv[3]) if len(sys.argv) > 3 else 200_000
if mode != "default":
    qsql.connect = functools.partial(qsql.connect, memory_budget=mode)
me = psutil.Process()
base = me.memory_info().private
out = relational.one("qsql", rows, work)
mi = me.memory_info()
print(json.dumps({"mode": mode, "ops": {k: round(v["ops_per_s"], 1) for k, v in out["ops"].items()}, "reopen_ms": round(out["reopen_first_query_ms"], 1),
                  "file_mb": round(out["bytes"] / 1e6, 1), "peak_private_mb": round((mi.peak_pagefile - base) / 2**20), "answers": str(out["answers"])[:0]}, ensure_ascii=False))
