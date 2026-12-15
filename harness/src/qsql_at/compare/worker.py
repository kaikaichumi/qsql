"""One phase of one system, in a process of its own (so memory is the system's, and nothing
stays cached between loading and querying except what the operating system keeps):

    python -m qsql_at.compare.worker load|query|fresh SYSTEM VARIANT DATA_DIR WORK_DIR OUT_JSON

load:  create the store, write every passage in batches, build what the system builds after
       loading, close; time, peak memory, bytes on disk.
query: open, the first query of each channel (cold), then every question on every channel,
       then the filtered questions; quality against the relevance judgements, dense accuracy
       against the exact answers, latency, memory.
fresh: a small store (5,000 passages); write, change, delete and roll back single rows and
       look right after each step whether full-text and vector search see what was written.
"""

from __future__ import annotations

import json
import math
import sys
import threading
import time
import traceback
from pathlib import Path

import numpy as np
import psutil

from .data import DEPTH, FILTER_K, SELECTIVITY, Data
from .systems import BATCH, disk_bytes, make


def _private(m) -> int:
    """What a process allocated for itself, out of psutil's memory_info. Windows: its commit
    charge (the "private bytes"). Linux: the resident pages that belong to no file. Elsewhere
    one cheap call gives no such figure, and it is the resident set."""
    if hasattr(m, "private"):
        return m.private
    if hasattr(m, "shared"):
        return m.rss - m.shared
    return m.rss


PRIVATE_IS = "private bytes" if sys.platform == "win32" else "resident, not of a file" if sys.platform.startswith("linux") else "resident"


class Peak:
    """The memory of this process, sampled every 20 ms: what it allocated for itself (the
    figure the tables show) and its resident set beside that.

    A resident set also holds the pages of every file the process has mapped, and on Windows
    the system takes pages out of it when memory is short elsewhere, so that its peak can be
    less than what the process held. The comparison of 2026-12-02 reported the resident set,
    and the worker mapped the vector file then (see data.Vectors)."""

    def __init__(self):
        self.p = psutil.Process()
        self.base, self.base_private = self.now()
        self.peak, self.peak_private = self.base, self.base_private
        self._stop = threading.Event()
        self._t = threading.Thread(target=self._run, daemon=True)
        self._t.start()

    def now(self) -> tuple[int, int]:
        """(resident, private) bytes at this moment."""
        m = self.p.memory_info()
        return m.rss, _private(m)

    def _sample(self) -> None:
        rss, private = self.now()
        self.peak, self.peak_private = max(self.peak, rss), max(self.peak_private, private)

    def _run(self):
        while not self._stop.is_set():
            self._sample()
            time.sleep(0.02)

    def stop(self) -> dict:
        """Ends the sampling; the peaks and the levels they are counted from."""
        self._stop.set()
        self._t.join()
        self._sample()
        return {"peak_rss": self.peak, "base_rss": self.base, "peak_private": self.peak_private, "base_private": self.base_private, "private_is": PRIVATE_IS}


def _rows(data: Data, sys_, lo: int, hi: int, corpus, vectors, tokens):
    block = np.asarray(vectors.rows(lo, hi), dtype=np.float32)
    return [(i, corpus[i]["id"], corpus[i]["source"], corpus[i]["bucket"], corpus[i]["text"], tokens[i] if tokens else None, block[i - lo])
            for i in range(lo, hi)]


def phase_load(s, data: Data, work: Path, limit: int | None = None) -> dict:
    corpus = data.corpus()
    vectors = data.vectors()
    tokens = data.tokens() if s.needs_tokens else None
    n = len(corpus) if limit is None else min(limit, len(corpus))
    path = s.store(work)
    peak = Peak()
    t0 = time.perf_counter()
    s.create(path, data.dim)
    create_s = time.perf_counter() - t0
    load_s, batches = 0.0, []
    for lo in range(0, n, BATCH):
        rows = _rows(data, s, lo, min(n, lo + BATCH), corpus, vectors, tokens)
        t0 = time.perf_counter()
        s.load(rows)
        dt = time.perf_counter() - t0
        load_s += dt
        batches.append(round(dt, 3))
    t0 = time.perf_counter()
    s.finish()
    finish_s = time.perf_counter() - t0
    info = s.info()
    t0 = time.perf_counter()
    s.close()
    close_s = time.perf_counter() - t0
    return {"rows": n, "create_s": create_s, "load_s": load_s, "finish_s": finish_s, "close_s": close_s, "rows_per_s": n / load_s if load_s else None,
            "batches_s": batches, "bytes": disk_bytes(path), **peak.stop(), "info": info, "path": str(path)}


def _metrics(ranked: list[str], relevant: set[str]) -> dict:
    hits = [1 if d in relevant else 0 for d in ranked[:DEPTH]]
    first = next((i for i, h in enumerate(hits) if h), None)
    dcg = sum(h / math.log2(i + 2) for i, h in enumerate(hits[:10]))
    ideal = sum(1 / math.log2(i + 2) for i in range(min(10, len(relevant))))
    return {"hit@5": float(any(hits[:5])), "mrr@10": 0.0 if first is None or first >= 10 else 1.0 / (first + 1),
            "ndcg@10": dcg / ideal if ideal else 0.0, "recall@100": sum(hits) / len(relevant) if relevant else 0.0}


def _pct(xs, p):
    return float(np.percentile(xs, p)) if len(xs) else None


def _dense_recall(got: list[str], truth_rows: np.ndarray, truth_scores: np.ndarray, k: int, pos: dict, vectors: np.ndarray, qv: np.ndarray) -> float:
    """Fraction of the exact top k found; a result within 1e-5 of the k-th exact score counts
    (ties at the boundary)."""
    if k == 0:
        return 1.0
    kth = float(truth_scores[k - 1])
    good = 0
    for d in got[:k]:
        i = pos.get(d)
        if i is not None and float(vectors[i] @ qv) >= kth - 1e-5:
            good += 1
    return good / k


def phase_query(s, data: Data, work: Path) -> dict:
    path = s.store(work)
    ids = data.ids()
    pos = {p: i for i, p in enumerate(ids)}
    buckets = data.buckets()
    vectors = data.vectors()
    truth = data.truth()
    queries, qvec = data.queries, data.qvec
    peak = Peak()          # from here on, what grows is the system's
    t0 = time.perf_counter()
    s.open(path, data.dim)
    open_s = time.perf_counter() - t0
    rss_open, private_open = peak.now()
    out = {"open_s": open_s, "info": s.info(), "channels": {}, "filters": {}}

    def call(ch, q, v, k, t=None):
        fn = getattr(s, ch.replace("hybrid_linear", "hybrid_linear"))
        if ch == "lexical":
            return fn(q, k, t)
        if ch in ("dense", "dense_approx"):
            return fn(v, k, t)
        return fn(q, v, k, t)

    raw = []
    for ch in s.channels:
        t0 = time.perf_counter()
        call(ch, queries[0], qvec[0], DEPTH)
        first_ms = (time.perf_counter() - t0) * 1000
        ms, rows, empty, errors = [], [], 0, 0
        recall10, recall100 = [], []
        for qi, (q, v) in enumerate(zip(queries, qvec)):
            t0 = time.perf_counter()
            try:
                hits = call(ch, q, v, DEPTH)
            except Exception as e:  # a system that rejects a question: counted, the question scores 0
                errors += 1
                hits = []
                if errors <= 3:
                    out.setdefault("errors", []).append(f"{ch} {q['query_id']}: {type(e).__name__}: {e}"[:300])
            ms.append((time.perf_counter() - t0) * 1000)
            ranked = [h[0] for h in hits]
            empty += not ranked
            rows.append(_metrics(ranked, set(q["relevant"])))
            if ch in ("dense", "dense_approx"):
                recall10.append(_dense_recall(ranked, truth["dense_top"][qi], truth["dense_score"][qi], 10, pos, vectors, v))
                recall100.append(_dense_recall(ranked, truth["dense_top"][qi], truth["dense_score"][qi], 100, pos, vectors, v))
            raw.append({"ch": ch, "q": q["query_id"], "top10": ranked[:10]})
        res = {"first_ms": first_ms, "p50_ms": _pct(ms, 50), "p95_ms": _pct(ms, 95), "p99_ms": _pct(ms, 99), "mean_ms": float(np.mean(ms)),
               "empty": empty, "errors": errors, "n": len(rows),
               **{m: float(np.mean([r[m] for r in rows])) for m in ("hit@5", "mrr@10", "ndcg@10", "recall@100")}}
        for b in sorted({q["bucket"] for q in queries}):
            sel = [r for r, q in zip(rows, queries) if q["bucket"] == b]
            res[f"bucket_{b}"] = {"n": len(sel), **{m: float(np.mean([r[m] for r in sel])) for m in ("hit@5", "ndcg@10")}}
        if recall10:
            res["exact_recall@10"] = float(np.mean(recall10))
            res["exact_recall@100"] = float(np.mean(recall100))
            res["exact_recall@10_p5"] = _pct(recall10, 5)
        out["channels"][ch] = res
        print(f"  {ch}: p50 {res['p50_ms']:.1f} ms, hit@5 {res['hit@5']:.3f}, empty {empty}", flush=True)

    # filtered: the same k for everyone; dense against the exact answer, full text against the
    # system's own ranking restricted to the qualifying rows
    nf = data.meta["filter_queries"]
    deep = {}
    if "lexical" in s.channels:
        for qi in range(nf):
            deep[qi] = s.lexical(queries[qi], 1000, None)
    for t in SELECTIVITY:
        fres = {"rows": int(truth[f"filter_{t}_rows"][0])}
        for ch in [c for c in ("dense", "dense_approx", "lexical") if c in s.channels]:
            ms, recall, short, violations, exact, conclusive, errors = [], [], 0, 0, 0, 0, 0
            for qi in range(nf):
                q, v = queries[qi], qvec[qi]
                t0 = time.perf_counter()
                try:
                    hits = call(ch, q, v, FILTER_K, t)
                except Exception as e:
                    errors += 1
                    hits = []
                    if errors <= 3:
                        out.setdefault("errors", []).append(f"filter {t} {ch} {q['query_id']}: {type(e).__name__}: {e}"[:300])
                ms.append((time.perf_counter() - t0) * 1000)
                got = [h[0] for h in hits]
                violations += sum(1 for d in got if d in pos and buckets[pos[d]] >= t)
                if ch != "lexical":
                    want = min(FILTER_K, fres["rows"])
                    short += len(got) < want
                    r = _dense_recall(got, truth[f"filter_{t}_top"][qi], truth[f"filter_{t}_score"][qi], want, pos, vectors, v)
                    recall.append(r)
                    exact += r == 1.0
                    conclusive += 1
                else:
                    full = deep[qi]
                    eligible = [(d, sc) for d, sc in full if pos.get(d) is not None and buckets[pos[d]] < t]
                    complete = len(full) < 1000          # the deep list holds every match
                    if complete or len(eligible) >= FILTER_K:
                        conclusive += 1
                        want = eligible[:FILTER_K]
                        short += len(got) < len(want)
                        if want:
                            kth = want[-1][1]
                            ok = {d for d, sc in eligible if sc >= kth - 1e-6 * max(1.0, abs(kth))}
                            r = sum(1 for d in got[:len(want)] if d in ok) / len(want)
                        else:
                            r = 1.0 if not got else 0.0
                        recall.append(r)
                        exact += r == 1.0
            fres[ch] = {"p50_ms": _pct(ms, 50), "p99_ms": _pct(ms, 99), "shortfall": short, "violations": violations, "errors": errors,
                        "conclusive": conclusive, "exact": exact, "recall_mean": float(np.mean(recall)) if recall else None,
                        "recall_p5": _pct(recall, 5), "n": nf}
        out["filters"][str(t)] = fres
        print(f"  filter {t}: " + ", ".join(f"{c} exact {fres[c]['exact']}/{fres[c]['conclusive']} short {fres[c]['shortfall']}" for c in fres if c != "rows"), flush=True)

    out["rss_open"], out["private_open"] = rss_open, private_open
    out["rss_after"], out["private_after"] = peak.now()
    out.update(peak.stop())
    s.close()
    with open(work / f"raw-{s.name}-{s.variant}.jsonl", "w", encoding="utf-8") as f:
        for r in raw:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
    return out


FRESH_N = 5000


def phase_fresh(s, data: Data, work: Path) -> dict:
    """What a query sees right after a write returns."""
    from .data import segment

    fresh_dir = work / "fresh"
    fresh_dir.mkdir(parents=True, exist_ok=True)
    corpus = data.corpus()
    vectors = data.vectors()
    tokens = data.tokens() if s.needs_tokens else None
    path = s.store(fresh_dir)
    s.create(path, data.dim)
    n = min(FRESH_N, len(corpus))
    for lo in range(0, n, BATCH):
        s.load(_rows(data, s, lo, min(n, lo + BATCH), corpus, vectors, tokens))
    s.finish()
    r = np.random.default_rng(7)

    def unit():
        v = r.standard_normal(data.dim).astype(np.float32)
        return v / np.linalg.norm(v)

    def row(i, pid, word):
        text = f"新寫入的段落 {word} 颱風停班停課"
        return (i, pid, "fresh", 0, text, " ".join(segment(text)), unit())

    def sees_text(word, pid):
        if "lexical" not in s.channels:
            return None
        hits = s.lexical({"text": word, "tokens": word}, 10, None)
        return any(h[0] == pid for h in hits)

    def sees_vector(v, pid):
        if not s.has_vectors:
            return None
        hits = s.dense(v, 1, None)
        return bool(hits) and hits[0][0] == pid

    steps = []

    def check(name, got, want):
        steps.append({"step": name, "got": got, "want": want, "ok": None if got is None else got == want})

    def guarded(name, fn):
        try:
            fn()
            return True
        except Exception as e:
            steps.append({"step": name, "error": f"{type(e).__name__}: {e}"[:300]})
            return False

    x = row(n, "fresh-x", "xqvalpharomeo")
    if guarded("insert", lambda: s.put(x)):
        check("insert: full text finds the new row", sees_text("xqvalpharomeo", "fresh-x"), True)
        check("insert: vector search finds the new row", sees_vector(x[6], "fresh-x"), True)
    x2 = row(n, "fresh-x", "kjzbravotango")
    if guarded("update", lambda: s.replace(x2)):
        check("update: full text no longer finds the old text", sees_text("xqvalpharomeo", "fresh-x"), False)
        check("update: full text finds the new text", sees_text("kjzbravotango", "fresh-x"), True)
        check("update: vector search finds the new vector", sees_vector(x2[6], "fresh-x"), True)
        check("update: vector search no longer finds the old vector", sees_vector(x[6], "fresh-x"), False)
    if guarded("delete", lambda: s.delete("fresh-x")):
        check("delete: full text no longer finds the row", sees_text("kjzbravotango", "fresh-x"), False)
        check("delete: vector search no longer finds the row", sees_vector(x2[6], "fresh-x"), False)
    if s.transactions:
        y = row(n + 1, "fresh-y", "wpgcharlieyankee")

        def txn_rolled_back():
            s.begin()
            s.put(y)
            check("transaction: another connection does not see the uncommitted row", s.other_sees("fresh-y"), False)
            s.rollback()

        if guarded("rollback", txn_rolled_back):
            check("rollback: full text does not find the row", sees_text("wpgcharlieyankee", "fresh-y"), False)
            check("rollback: vector search does not find the row", sees_vector(y[6], "fresh-y"), False)
        z = row(n + 2, "fresh-z", "bmudeltazulu")

        def txn_committed():
            s.begin()
            s.put(z)
            s.commit()

        if guarded("commit", txn_committed):
            check("commit: full text finds the row", sees_text("bmudeltazulu", "fresh-z"), True)
            check("commit: vector search finds the row", sees_vector(z[6], "fresh-z"), True)
    s.close()
    return {"transactions": s.transactions, "steps": steps}


def main(argv: list[str]) -> int:
    phase, system, variant, data_dir, work_dir, out_json = argv[:6]
    limit = int(argv[6]) if len(argv) > 6 else None
    data = Data(data_dir)
    work = Path(work_dir)
    work.mkdir(parents=True, exist_ok=True)
    s = make(system, variant)
    t0 = time.perf_counter()
    try:
        if phase == "load":
            res = phase_load(s, data, work, limit)
        elif phase == "query":
            res = phase_query(s, data, work)
        elif phase == "fresh":
            res = phase_fresh(s, data, work)
        else:
            raise SystemExit(f"unknown phase {phase}")
        res["ok"] = True
    except Exception as e:
        res = {"ok": False, "error": f"{type(e).__name__}: {e}", "traceback": traceback.format_exc()}
        print(res["traceback"], file=sys.stderr, flush=True)
    res.update({"phase": phase, "system": system, "variant": variant, "label": s.label, "wall_s": time.perf_counter() - t0})
    Path(out_json).parent.mkdir(parents=True, exist_ok=True)
    Path(out_json).write_text(json.dumps(res, ensure_ascii=False, indent=1, default=float), encoding="utf-8")
    return 0 if res["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
