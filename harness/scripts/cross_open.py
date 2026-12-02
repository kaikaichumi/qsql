"""A file written by one version of the engine, opened by another.

    python cross_open.py write FILE     # with the writing version installed
    python cross_open.py read FILE      # with the reading version installed

`write` makes a table with a retrieval index (text and the rows' own vectors), changes it over
several commits and checkpoints, and stores the answers to a few questions beside the file.
`read` opens the file, checks it, asks the same questions and compares every id and score;
then it writes more rows, checkpoints, and checks again.
"""

import json
import random
import sys
from pathlib import Path

import qsql

DIM = 8
QUESTIONS = ["颱風 停班停課", "營業稅 申報", "颱風", "申報 期限", "停班"]
WORDS = ["颱風", "停班停課", "營業稅", "申報", "期限", "補助", "公告", "交通", "學校", "風雨", "稅額", "扣繳"]


def body(rng: random.Random) -> str:
    return "".join(rng.choice(WORDS) + ("，" if rng.random() < 0.3 else "") for _ in range(rng.randint(4, 14))) + "。"


def vector(rng: random.Random) -> list[float]:
    return [rng.uniform(-1.0, 1.0) for _ in range(DIM)]


def answers(db) -> list:
    out = []
    for q in QUESTIONS:
        rows = json.loads(db.sql("SELECT id, score FROM retrieve(ri, mode => 'lexical', text => $1) LIMIT 10", [q]))[-1]["rows"]
        out.append(rows)
    probe = [0.25] * DIM
    out.append(json.loads(db.sql("SELECT id, score FROM retrieve(ri, vector => $1) LIMIT 10", [probe]))[-1]["rows"])
    out.append(json.loads(db.sql("SELECT count(*), sum(id) FROM articles"))[-1]["rows"])
    return out


def write_rows(db, rng: random.Random, first: int, n: int) -> None:
    db.sql("BEGIN")
    for i in range(first, first + n):
        db.sql("INSERT INTO articles VALUES ($1, $2, $3)", [i, body(rng), vector(rng)])
    for _ in range(n // 10):
        db.sql("UPDATE articles SET body = $1 WHERE id = $2", [body(rng), rng.randrange(first + n)])
    for _ in range(n // 25):
        db.sql("DELETE FROM articles WHERE id = $1", [rng.randrange(first + n)])
    db.sql("COMMIT")


def main() -> None:
    mode, path = sys.argv[1], Path(sys.argv[2])
    version = getattr(qsql, "__version__", "?")
    if mode == "write":
        path.unlink(missing_ok=True)
        db = qsql.Database.create(str(path), 0, [], "zh_tw", "global", manual_embedding=True)
        db.sql(f"CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT, emb VECTOR({DIM}))")
        db.sql("CREATE RETRIEVAL INDEX ri ON articles (body) VECTOR emb")
        rng = random.Random(11)
        for c in range(12):
            write_rows(db, rng, c * 400, 400)
            answers(db)  # queries between the commits, as E12 hands their runs around
            if c % 4 == 3:
                db.checkpoint()
        write_rows(db, rng, 4800, 200)  # left in the log: the reader replays it
        expected = answers(db)
        path.with_suffix(".answers.json").write_text(json.dumps({"version": version, "answers": expected}), encoding="utf-8")
        print(f"qsql {version} wrote {path.name}: {expected[-1]}")
        return
    stored = json.loads(path.with_suffix(".answers.json").read_text(encoding="utf-8"))
    db = qsql.Database.open(str(path), manual_embedding=True)
    got = answers(db)
    assert got == stored["answers"], f"qsql {version} reads a file of {stored['version']} differently:\n{got}\n{stored['answers']}"
    db.check()
    rng = random.Random(12)
    write_rows(db, rng, 5000, 300)
    answers(db)
    db.checkpoint()
    db.check()
    after = answers(db)
    del db
    db = qsql.Database.open(str(path), manual_embedding=True, memory_budget=32 << 20)
    assert answers(db) == after, "the answers change when the file is opened again"
    db.check()
    print(f"qsql {version} opened a file written by {stored['version']}: the same {sum(len(a) for a in got)} answers, bit for bit; wrote 300 rows more, checkpointed, checked, reopened")


if __name__ == "__main__":
    main()
