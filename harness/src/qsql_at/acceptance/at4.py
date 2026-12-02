"""AT-4: a new generation of a retrieval index (another model, dimension, chunking or analyzer)
is started by one statement and built while the old one answers; the switch and the way back
are atomic and lose no write (spec AT-4, G1-G7).

The scenario brings its own table and talks SQL, so it runs against systems whose adapter has
the `generations` capability (`lab_sql`, `lab_model`, `embed_step`, `generations`). Three
databases receive the same writes: the one under test, one that keeps the old settings and one
that has the new settings from the start. Before the switch the system must answer exactly like
the first reference, after it exactly like the second, and after going back like the first
again, with every write made in between.
"""

from __future__ import annotations

import hashlib
import time
import zlib

import numpy as np

from ..corpus import rng
from . import capabilities
from .common import block, check

DIM, DIM_OTHER = 32, 16
WORDS = ["颱風", "停班停課", "所得稅", "申報", "期限", "公告", "補課", "安排", "規定", "標準", "延長", "說明", "防災", "應變", "退稅", "扣繳", "線上", "系統", "流程", "名單"]
QUERIES = [
    ("lexical", "颱風 停班停課 的 標準", ""),
    ("lexical", "所得稅 申報 期限", " WHERE cat = 'c1'"),
    ("lexical", "台风 停课 公告", ""),  # simplified: only an analyzer that folds scripts finds it
    ("dense", "補課 安排 公告", ""),
    ("hybrid", "延長 期限 的 規定", " WHERE cat <> 'c3'"),
]


def model_vector(model: str, text: str, dim: int) -> np.ndarray:
    """What the model `model` registered by `lab_model` returns for `text`."""
    v = np.random.default_rng(zlib.crc32(f"{model}|{text}".encode("utf-8"))).standard_normal(dim).astype("<f4")
    return v / max(float(np.linalg.norm(v)), 1e-6)


class _Db:
    def __init__(self, ctx, name: str):
        self.remote = ctx.adapter("AT-4", name, dim=DIM, attr_schema={}, lab=True)
        for model, dim in (("ma", DIM), ("mb", DIM), ("mc", DIM_OTHER)):
            self.remote.lab_model(name=model, dim=dim, delay_ms=0.0)

    def run(self, statements: list) -> list:
        out = self.remote.lab_sql(statements=[[s, p] for s, p in statements])
        for (sql, _), r in zip(statements, out):
            if "error" in r:
                raise RuntimeError(f"{sql}: {r['error']}")
        return out

    def sql(self, sql: str, params: list | None = None) -> list:
        return self.run([(sql, params)])[0]["rows"]

    def error(self, sql: str, params: list | None = None) -> str | None:
        """The error the statement fails with, or None if it succeeds."""
        return self.remote.lab_sql(statements=[[sql, params]])[0].get("error")

    def generation(self, number: int) -> dict | None:
        return next((g for g in self.remote.generations(index="ri") if g["generation"] == number), None)

    def answers(self, generation: int | None = None) -> tuple:
        """The answers to QUERIES as [(id, ordinal, score)], and the generations the rows name."""
        ask = "" if generation is None else f", generation => {generation}"
        out, named = [], set()
        for mode, text, where in QUERIES:
            rows = self.sql(f"SELECT id, ordinal, score, generation FROM retrieve(ri, mode => '{mode}', text => $1{ask}){where} LIMIT 10", [text])
            out.append([(r[0], r[1], r[2]) for r in rows])
            named.update(r[3] for r in rows)
        return out, named

    def close(self) -> None:
        self.remote.close()


def _body(r, i: int) -> str:
    return "".join(f"第{i}則{WORDS[int(r.integers(len(WORDS)))]}與{WORDS[int(r.integers(len(WORDS)))]}的{WORDS[int(r.integers(len(WORDS)))]}。" for _ in range(int(r.integers(3, 7))))


def _load(dbs: list, r, n: int, table: dict) -> None:
    for start in range(0, n, 1000):
        batch = []
        for i in range(start, min(n, start + 1000)):
            table[i] = (f"c{i % 4}", _body(r, i))
            batch.append(("INSERT INTO notes VALUES ($1, $2, $3)", [i, table[i][0], table[i][1]]))
        for db in dbs:
            db.run([("BEGIN", None), *batch, ("COMMIT", None)])


def _write(dbs: list, r, table: dict, next_id: list, drain: bool = False) -> int:
    """One transaction of 1-5 documents, the same for every database: new rows, rewritten
    text, a changed filter column, deletes. `drain` lets the background work catch up
    afterwards (never while a build is being stepped through)."""
    batch = []
    for _ in range(int(r.integers(1, 6))):
        kind = int(r.integers(4)) if table else 0
        if kind == 0:
            i = next_id[0]
            next_id[0] += 1
            table[i] = (f"c{i % 4}", _body(r, i))
            batch.append(("INSERT INTO notes VALUES ($1, $2, $3)", [i, table[i][0], table[i][1]]))
            continue
        ids = sorted(table)
        i = ids[int(r.integers(len(ids)))]
        if kind == 1:
            table[i] = (table[i][0], _body(r, i))
            batch.append(("UPDATE notes SET body = $2 WHERE id = $1", [i, table[i][1]]))
        elif kind == 2:
            table[i] = (f"c{int(r.integers(4))}", table[i][1])
            batch.append(("UPDATE notes SET cat = $2 WHERE id = $1", [i, table[i][0]]))
        else:
            del table[i]
            batch.append(("DELETE FROM notes WHERE id = $1", [i]))
    for db in dbs:
        db.run([("BEGIN", None), *batch, ("COMMIT", None)])
        if drain:
            db.remote.embed_pending()
    return len(batch)


def _covers(body: str, chunks: list[str]) -> bool:
    """Whether the chunks, in order, are pieces of the body that leave nothing but blanks out."""
    at = 0
    for c in chunks:
        found = body.find(c, max(0, at - len(c)))
        if found < 0 or body[at:found].strip():
            return False
        at = max(at, found + len(c))
    return not body[at:].strip()


def _content(db: _Db, table: dict, model: str | None, dim: int, whole: bool, r) -> list:
    """G3 by content: generation 2 holds, for every live row and no other, chunks cut from the
    row's latest text, and their vectors are the new model's vectors of those texts."""
    problems = []
    by_doc: dict[str, list] = {}
    for chunk_id, doc, _version in db.sql("SELECT scan('base', 'ri#2')"):
        by_doc.setdefault(doc, []).append(chunk_id)
    if set(by_doc) != {str(i) for i in table}:
        extra, missing = sorted(set(by_doc) - {str(i) for i in table})[:5], sorted({str(i) for i in table} - set(by_doc))[:5]
        problems.append({"kind": "documents differ", "only_in_generation": extra, "missing": missing})
    texts = {}
    for doc in sorted(by_doc, key=int):
        ids = sorted(by_doc[doc], key=lambda c: int(c.rsplit("#", 1)[1]))
        chunks = [db.sql(f"SELECT chunk_text('{c}', 'ri#2')")[0][0] for c in ids]
        body = table.get(int(doc), ("", ""))[1]
        same = (hashlib.sha1("\n".join(chunks).encode()).digest() == hashlib.sha1(body.encode()).digest()) if whole else _covers(body, chunks)
        if not same:
            problems.append({"kind": "chunks are not the row's latest text", "doc": doc})
        texts.update(zip(ids, chunks))
    if model is not None:
        ids = sorted(texts)
        for c in [ids[int(i)] for i in r.choice(len(ids), size=min(300, len(ids)), replace=False)]:
            hit = db.sql("SELECT chunk_id, score FROM retrieve(ri, mode => 'dense', vector => $1, model => $2, generation => 2) LIMIT 1", [model_vector(model, texts[c], dim).tolist(), model])
            if not hit or abs(hit[0][1]) > 1e-4 or texts.get(hit[0][0]) != texts[c]:
                problems.append({"kind": "the vector is not the new model's vector of the chunk's text", "chunk": c, "nearest": hit[:1]})
    return problems


def _flow(ctx, key: str, n: int, old: str, rebuild: str, new: str, new_model: tuple, whole: bool, full: bool) -> dict:
    """One scenario from the first row to the switch (and, `full`, back again)."""
    r = rng(ctx.seed, f"at4-{key}")
    out = {g: [] for g in ("G1", "G2", "G3", "G4", "G5", "G6", "G7")}
    info: dict = {"scenario": key, "rows": n}
    db, ref_old, ref_new = _Db(ctx, f"{key}_db"), _Db(ctx, f"{key}_old"), _Db(ctx, f"{key}_new")
    everyone = [db, ref_old, ref_new]
    try:
        for d, clauses in ((db, old), (ref_old, old), (ref_new, new)):
            d.run([("CREATE TABLE notes (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, body TEXT)", None), (f"CREATE RETRIEVAL INDEX ri ON notes (body) {clauses} FILTER (cat)", None)])
        table: dict = {}
        next_id = [n]
        _load(everyone, r, n, table)
        db.run([(f"ALTER RETRIEVAL INDEX ri REBUILD {rebuild}", None)])
        first = db.generation(2) or {}
        if first.get("role") != "building" or first.get("rows_done") != 0:
            out["G7"].append({"kind": "a generation just started should be building with no row done", "status": first})

        # the build, a step at a time, with writes and queries in between
        steps = written = compared = 0
        saw_eta = False
        while True:
            g = db.generation(2) or {}
            if g.get("role") != "building":
                break
            steps += 1
            if steps > 100_000:
                out["G7"].append({"kind": "the generation is never complete", "status": g})
                break
            for field in ("rows_total", "rows_done", "pending", "failed", "model_calls", "model_chars"):
                if not isinstance(g.get(field), int):
                    out["G7"].append({"kind": f"the status has no {field}", "status": g})
            saw_eta = saw_eta or g.get("eta_seconds") is not None
            db.remote.embed_step()
            if steps <= 15 or steps % 5 == 0:
                written += _write(everyone, r, table, next_id)
            got, named = db.answers()
            want, _ = ref_old.answers()
            compared += len(got)
            if got != want:
                out["G1"].append({"kind": "the old generation does not answer like a system with it alone", "step": steps})
            if named - {1}:
                out["G2"].append({"kind": "rows of another generation before the switch", "step": steps, "generations": sorted(named)})
        done = db.generation(2) or {}
        info.update(steps=steps, documents_written_during_build=written, query_lists_compared_before_switch=compared, built=dict((k, done.get(k)) for k in ("documents", "chunks", "pending", "failed", "model_calls", "model_chars")))
        if not saw_eta and steps > 3:
            out["G7"].append({"kind": "no estimate of the time left was ever shown"})
        if done.get("role") != "ready" or done.get("pending") or done.get("failed"):
            out["G3"].append({"kind": "the generation is not complete", "status": done})

        # G3: what the new generation holds, by content and by its answers
        out["G3"] += _content(db, table, new_model[0], new_model[1], whole, r)
        got, named = db.answers(2)
        want, _ = ref_new.answers()
        if got != want:
            out["G3"].append({"kind": "the new generation does not answer like a system built with the new settings"})
        # the comparisons mean something only if the two settings answer differently
        if want == ref_old.answers()[0] or not any(want):
            out["G3"].append({"kind": "the scenario cannot tell the generations apart: both references give the same answers, or none"})
        if named - {2}:
            out["G2"].append({"kind": "generation 2 asked for, another answered", "generations": sorted(named)})

        # G4: the switch is one commit; inside a transaction rolled back it never happened
        db.run([("BEGIN", None), ("ALTER RETRIEVAL INDEX ri SWITCH", None), ("ROLLBACK", None)])
        got, named = db.answers()
        if got != ref_old.answers()[0] or named - {1}:
            out["G4"].append({"kind": "a switch in a transaction that was rolled back took effect"})
        before = db.run([("SELECT 1", None)])[0]["csn"]
        after = db.run([("ALTER RETRIEVAL INDEX ri SWITCH", None)])[0]["csn"]
        if after != before + 1:
            out["G4"].append({"kind": "the switch is not one commit", "commits": after - before})
        got, named = db.answers()
        if got != want:
            out["G4"].append({"kind": "after the switch the answers are not the new generation's"})
        if named - {2}:
            out["G2"].append({"kind": "rows of another generation after the switch", "generations": sorted(named)})

        # G6: a query vector must say which model made it, and the model must be the generation's
        model, dim = new_model if new_model[0] else ("ma", DIM)
        v_new = model_vector(model, "颱風", dim).tolist()
        if db.error("SELECT id FROM retrieve(ri, vector => $1, model => $2) LIMIT 3", [v_new, model]) is not None:
            out["G6"].append({"kind": "a vector of the generation's own model is refused"})
        other = "ma" if model != "ma" else "mb"
        for what, sql, params in (
            ("a vector of another model of the same length", "SELECT id FROM retrieve(ri, vector => $1, model => $2) LIMIT 3", [model_vector(other, "颱風", dim).tolist(), other]),
            ("a vector that names no model", "SELECT id FROM retrieve(ri, vector => $1) LIMIT 3", [v_new]),
        ):
            if db.error(sql, params) is None:
                out["G6"].append({"kind": f"{what} was accepted"})

        if not full:
            return {"problems": out, "info": info}

        # G5: writes after the switch, then back: the old generation has them
        for _ in range(8):
            _write(everyone, r, table, next_id, drain=True)
        if db.answers()[0] != ref_new.answers()[0]:
            out["G5"].append({"kind": "after later writes the new generation differs from the reference"})
        back = db.run([("ALTER RETRIEVAL INDEX ri ROLLBACK", None)])[0]
        info["rollback_ms"] = back["ms"]
        got, named = db.answers()
        if got != ref_old.answers()[0]:
            out["G5"].append({"kind": "after going back the old generation lacks writes made since the switch"})
        if named - {1}:
            out["G2"].append({"kind": "rows of another generation after going back", "generations": sorted(named)})
        db.run([("ALTER RETRIEVAL INDEX ri SWITCH", None), ("ALTER RETRIEVAL INDEX ri DROP GENERATION 1", None)])
        refused = db.error("ALTER RETRIEVAL INDEX ri ROLLBACK")
        info["rollback_refused_with"] = refused
        if refused is None:
            out["G5"].append({"kind": "going back to a dropped generation was accepted"})
        elif db.answers()[0] != ref_new.answers()[0]:
            out["G5"].append({"kind": "a refused rollback changed the answers"})
        return {"problems": out, "info": info}
    finally:
        for d in everyone:
            d.close()


def _rollback_time(ctx, n: int) -> float:
    """Milliseconds of ROLLBACK over n rows: build, switch, go back."""
    r = rng(ctx.seed, f"at4-rollback-{n}")
    db = _Db(ctx, f"rollback_{n}")
    try:
        db.run([("CREATE TABLE notes (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, body TEXT)", None), ("CREATE RETRIEVAL INDEX ri ON notes (body) EMBED WITH 'ma' FILTER (cat)", None)])
        _load([db], r, n, {})
        db.run([("ALTER RETRIEVAL INDEX ri REBUILD EMBED WITH 'mb'", None)])
        db.remote.embed_pending()
        db.run([("ALTER RETRIEVAL INDEX ri SWITCH", None)])
        return db.run([("ALTER RETRIEVAL INDEX ri ROLLBACK", None)])[0]["ms"]
    finally:
        db.close()


def _eta(ctx, n: int) -> dict:
    """G7: with a model that takes a fixed time a call, the time left shown when half of the
    chunks are embedded, against the time it then took."""
    r = rng(ctx.seed, "at4-eta")
    db = _Db(ctx, "eta")
    try:
        db.remote.lab_model(name="slow", dim=DIM, delay_ms=10.0)
        db.run([("CREATE TABLE notes (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, body TEXT)", None), ("CREATE RETRIEVAL INDEX ri ON notes (body) EMBED WITH 'ma' FILTER (cat)", None)])
        _load([db], r, n, {})
        db.run([("ALTER RETRIEVAL INDEX ri REBUILD EMBED WITH 'slow'", None)])
        half = None
        while True:
            g = db.generation(2) or {}
            if g.get("role") != "building":
                break
            total = g["current"] + g["pending"] + g["failed"]
            if half is None and g["rows_done"] == g["rows_total"] and total and g["current"] * 2 >= total and g.get("eta_seconds") is not None:
                half = (time.perf_counter(), g["eta_seconds"], g["current"] / total)
            db.remote.embed_step()
        if half is None:
            return {"measured": False}
        actual = time.perf_counter() - half[0]
        return {"measured": True, "at_fraction": round(half[2], 3), "estimated_s": round(half[1], 3), "actual_s": round(actual, 3), "error": round(abs(half[1] - actual) / max(actual, 1e-9), 3)}
    finally:
        db.close()


def run(ctx) -> dict:
    probe = ctx.adapter("AT-4", "probe", dim=DIM, attr_schema={}, lab=True)
    try:
        supported = "generations" in probe.capabilities()
    finally:
        probe.close()
    if not supported:
        return capabilities.run_at4(ctx)
    n = {"S": 1_200, "M": 5_000}.get(ctx.suite.tier, 20_000)
    # (scenario, the index as created, what REBUILD says, the same index created anew, the new
    # generation's model, one chunk a row, the whole way back too)
    scenarios = [
        ("r1", "EMBED WITH 'ma'", "EMBED WITH 'mb'", "EMBED WITH 'mb'", ("mb", DIM), True, True),
        ("r2", "EMBED WITH 'ma'", "EMBED WITH 'mc'", "EMBED WITH 'mc'", ("mc", DIM_OTHER), True, False),
        ("r3", "CHUNK 80 OVERLAP 10 EMBED WITH 'ma'", "CHUNK 40 OVERLAP 8", "CHUNK 40 OVERLAP 8 EMBED WITH 'ma'", ("ma", DIM), False, False),
        ("r4", "EMBED WITH 'ma'", "ANALYZER 'cjk_bigram'", "EMBED WITH 'ma' ANALYZER 'cjk_bigram'", ("ma", DIM), True, False),
    ]
    problems = {g: [] for g in ("G1", "G2", "G3", "G4", "G5", "G6", "G7")}
    runs = []
    for key, old, rebuild, new, new_model, whole, full in scenarios:
        res = _flow(ctx, key, n if full else max(600, n // 2), old, rebuild, new, new_model, whole, full)
        runs.append(res["info"])
        for g, found in res["problems"].items():
            problems[g] += [{"scenario": key, **p} for p in found]
    small, large = _rollback_time(ctx, n), _rollback_time(ctx, 4 * n)
    ratio = large / max(small, 1e-6)
    # 建議起點 (spec AT-4 G5): the larger corpus at most 1.5 times the smaller, under a second;
    # two statements of a millisecond or so differ by more than that from noise alone, hence
    # the floor of 5 ms under which the ratio is not judged
    if large >= 1000 or (ratio > 1.5 and large > 5.0):
        problems["G5"].append({"kind": "the time to go back grows with the corpus", "small_ms": small, "large_ms": large})
    eta = _eta(ctx, max(2_000, n // 2))
    if not eta.get("measured") or eta["error"] > 0.25:
        problems["G7"].append({"kind": "the estimate at half way is off by more than 25%", **eta})
    extra = {
        "G1": {"scenarios": [r["scenario"] for r in runs], "query_lists_compared": sum(r["query_lists_compared_before_switch"] for r in runs), "documents_written_during_builds": sum(r["documents_written_during_build"] for r in runs)},
        "G5": {"rollback_ms": {str(n): round(small, 3), str(4 * n): round(large, 3)}, "ratio": round(ratio, 2), "refused_after_drop": runs[0].get("rollback_refused_with")},
        "G6": {"note": "查詢向量必須寫明模型且與世代的模型相同；各世代的向量不是 SQL 欄位，無從在 SQL 裡互相比較"},
        "G7": {"eta": eta},
    }
    checks = {g: check("pass" if not found else "fail", problems=found[:10], **extra.get(g, {})) for g, found in problems.items()}
    return block(checks, scenarios=runs)
