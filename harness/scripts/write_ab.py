"""Indexed writes through the Python binding, for comparing engine versions with one program.

    python write_ab.py CORPUS.jsonl [--rows 50000] [--budget-mb 256] [--dim 128] [--index vector|lexical]

Run it once per installed version of the `qsql` wheel (each in its own virtual environment):
the Rust benchmarks are built against one engine, this runs against whichever wheel is installed.
The rows are read from the file as they are written, so the process holds none of the corpus
(the binding's allocator counts only the engine's own memory anyway).
"""

import argparse
import json
import random
import tempfile
import time
from pathlib import Path

import qsql


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("corpus")
    ap.add_argument("--rows", type=int, default=50_000)
    ap.add_argument("--budget-mb", type=int, default=0)
    ap.add_argument("--dim", type=int, default=128)
    ap.add_argument("--index", default="vector", choices=["vector", "lexical", "none"])
    ap.add_argument("--txn", type=int, default=5000)
    args = ap.parse_args()

    rng = random.Random(7)
    budget = {"memory_budget": args.budget_mb << 20} if args.budget_mb else {}
    with tempfile.TemporaryDirectory() as tmp:
        db = qsql.Database.create(str(Path(tmp) / "ab.qsql"), 0, [], "zh_tw", "global", manual_embedding=True, **budget)
        db.sql(f"CREATE TABLE articles (id INTEGER PRIMARY KEY, title TEXT, body TEXT, dept TEXT NOT NULL, year INTEGER NOT NULL, emb VECTOR({args.dim}))")
        if args.index == "vector":
            db.sql("CREATE RETRIEVAL INDEX ri ON articles (title, body) VECTOR emb FILTER (dept, year)")
        elif args.index == "lexical":
            db.sql("CREATE RETRIEVAL INDEX ri ON articles (title, body) FILTER (dept, year)")
        per = 50  # rows per INSERT statement
        statement = "INSERT INTO articles VALUES " + ", ".join("(" + ", ".join(f"${r * 6 + i + 1}" for i in range(6)) + ")" for r in range(per))
        engine = 0.0
        started = time.perf_counter()
        with open(args.corpus, encoding="utf-8") as f:
            i = 0
            while i < args.rows:
                db.sql("BEGIN")
                for _ in range(args.txn // per):
                    params: list = []
                    for _ in range(per):
                        row = json.loads(f.readline())
                        vector = [rng.uniform(-1.0, 1.0) for _ in range(args.dim)] if args.index == "vector" else None
                        params += [i, row.get("title", ""), row.get("text", ""), f"d{i % 10}", 2000 + i % 25, vector]
                        i += 1
                    t = time.perf_counter()
                    db.sql(statement, params)
                    engine += time.perf_counter() - t
                t = time.perf_counter()
                db.sql("COMMIT")
                engine += time.perf_counter() - t
        total = time.perf_counter() - started
        version = getattr(qsql, "__version__", "?")
        print(f"qsql {version}: {args.rows} rows, index {args.index}, budget {args.budget_mb or 'none'} MB: {args.rows / engine:,.0f} rows/s in the engine's calls ({engine:.1f} s of {total:.1f} s)")


if __name__ == "__main__":
    main()
