"""AT-8 correct filtered top-k by default (spec §5 AT-8)."""

from __future__ import annotations

import time
from collections import Counter, defaultdict
from dataclasses import replace

import numpy as np

from ..checks import Session
from ..corpus import MODES, SELECTIVITIES, TS_STEP, category, rng
from ..metrics import dense_eval, latency, pct, summarize_recall
from ..oracle import Oracle
from ..types import Query
from .common import block, check

KS = (10, 100)
TARGET_RECALL = 0.95
RECALL_MEAN, RECALL_P5 = 0.95, 0.80   # 建議起點
CLIFF_RATIO = 10.0
RECALL_GAP = 0.05                     # 建議起點: |estimated - measured| per bucket


def filter_cases(n: int, seed: int):
    """(family, mode, selectivity, filter) for every predicate shape exercised."""
    r = rng(seed, "at8-time")
    for sel in SELECTIVITIES:
        t = round(n * sel)
        for mode in MODES:
            yield "range", mode, sel, ["lt", f"r_{mode}", t]
        if sel < 1.0:
            yield "eq", "random", sel, ["eq", "cat", category(sel)]
        a = round(n * sel ** 0.5)
        yield "and", "random", sel, ["and", ["lt", "r_random", a], ["lt", "r_b", a]]
        lo = int(r.integers(0, n - t + 1)) * TS_STEP
        yield "time", "random", sel, ["and", ["ge", "ts", lo], ["lt", "ts", lo + t * TS_STEP]]
        yield "not", "random", sel, ["not", ["ge", "r_random", t]]


def run(ctx) -> dict:
    s = ctx.suite
    corpus = ctx.flat_corpus(n_queries=max(200, 4 * s.queries))
    remote = ctx.adapter("AT-8", dim=s.dim, attr_schema=corpus.attr_schema)
    try:
        return _run(ctx, corpus, remote)
    finally:
        remote.close()


def _score(oracle, q, k, filt, r) -> dict:
    _, dists, eligible = oracle.dense_topk(q.vector, k, None, filt)
    e = dense_eval(r, dists, eligible, k, lambda cid: oracle.distance(cid, q.vector))
    e["eligible"] = eligible
    e["estimated_recall"] = r.estimated_recall
    e["geometric_recall"] = (r.plan or {}).get("geometric_recall")
    e["has_strategy"] = r.strategy is not None
    return e


def _summary(evals: list[dict], results) -> dict:
    return {
        "exact_rate": float(np.mean([e["exact"] for e in evals])),
        "shortfall": int(sum(e["shortfall"] for e in evals)),
        "recall": summarize_recall([e["recall"] for e in evals]),
        "latency_ms": latency([r.elapsed_ms for r in results]),
        "methods": dict(Counter(r.method or "unreported" for r in results)),
    }


def _geometric_gap(evals: list[dict]) -> dict | None:
    """|mean geometric estimate − mean measured recall| over the approximate answers that
    carried one, next to the same gap for the system's official estimate on those answers."""
    geo = [e for e in evals if e.get("geometric_recall") is not None]
    if not geo:
        return None
    measured = float(np.mean([e["recall"] for e in geo]))
    return {"n": len(geo), "geometric": round(abs(float(np.mean([e["geometric_recall"] for e in geo])) - measured), 4),
            "estimated": round(abs(float(np.mean([e["estimated_recall"] for e in geo])) - measured), 4)}


def _f3(ctx, by_sel, groups) -> dict:
    """The system's own recall estimate must track the measured recall in every bucket."""
    if "estimated_recall" not in (ctx.capabilities or []):
        return check("unsupported", reason="系統不回報採用的策略與預估召回率")
    gaps, ok = {}, all(g["strategy"] for g in groups)
    for sel, v in sorted(by_sel.items()):
        est = [e["estimated_recall"] for e in v["approx"]]
        if any(x is None for x in est):
            ok = False
            continue
        gap = abs(float(np.mean(est)) - float(np.mean([e["recall"] for e in v["approx"]])))
        gaps[f"{sel:g}"] = round(gap, 4)
        ok &= gap <= RECALL_GAP
    return check("pass" if ok else "fail", max_gap=RECALL_GAP, gaps=gaps, strategy_reported=all(g["strategy"] for g in groups))


def _run(ctx, corpus, remote) -> dict:
    s = ctx.suite
    oracle = Oracle(s.dim, corpus.attr_schema)
    sess = Session(remote, oracle, ctx.violations, "AT-8")
    t0 = time.perf_counter()
    sess.bulk_load(corpus.docs)
    load_s = time.perf_counter() - t0
    has_approx = "approx" in (ctx.capabilities or [])
    raw = ctx.raw("AT-8")
    pick = rng(ctx.seed, "at8-queries")
    groups, by_sel = [], defaultdict(lambda: {"default": [], "approx": [], "ms": [], "approx_ms": [], "methods": Counter()})

    for family, mode, sel, filt in filter_cases(len(corpus.docs), ctx.seed):
        for k in KS:
            qidx = pick.choice(len(corpus.queries), size=s.queries, replace=False)
            qs = [Query("dense", k, vector=corpus.queries[i], filters=filt, explain=(j == 0)) for j, i in enumerate(qidx)]
            default = sess.search_batch(qs)
            approx = sess.search_batch([replace(q, approx=TARGET_RECALL, explain=False) for q in qs]) if has_approx else default
            d_evals = [_score(oracle, q, k, filt, r) for q, r in zip(qs, default)]
            a_evals = [_score(oracle, q, k, filt, r) for q, r in zip(qs, approx)] if has_approx else d_evals
            for path, evals, results in (("default", d_evals, default), ("approx", a_evals, approx)):
                if path == "approx" and not has_approx:
                    break
                for j, (e, r) in enumerate(zip(evals, results)):
                    if e["shortfall"]:
                        code = "REPORTED_SHORTFALL" if r.reported_shortfall else "SHORTFALL"
                        ctx.violations.add("AT-8", code, family=family, mode=mode, selectivity=sel, k=k, path=path,
                                           expected=e["expected"], returned=e["returned"])
                    raw.write({"family": family, "mode": mode, "selectivity": sel, "k": k, "path": path, "query": int(qidx[j]),
                               **{key: e[key] for key in ("eligible", "expected", "returned", "recall", "exact", "shortfall")},
                               "estimated_recall": e["estimated_recall"], "geometric_recall": e["geometric_recall"],
                               "method": r.method, "ms": r.elapsed_ms,
                               **{key: (r.plan or {}).get(key) for key in ("stop_scale", "eligible_scanned", "probed", "ann_estimate_us", "exact_estimate_us")}})
            by_sel[sel]["default"] += d_evals
            by_sel[sel]["approx"] += a_evals
            by_sel[sel]["ms"] += [r.elapsed_ms for r in default]
            if has_approx:
                by_sel[sel]["approx_ms"] += [r.elapsed_ms for r in approx]
                by_sel[sel]["methods"].update(r.method or "unreported" for r in approx)
            groups.append({
                "family": family, "mode": mode, "selectivity": sel, "k": k, "eligible": d_evals[0]["eligible"],
                "strategy": default[0].strategy, "default": _summary(d_evals, default),
                "approx": _summary(a_evals, approx) if has_approx else "same as default",
            })

    # F1: default queries must equal the exact answer
    all_default = [e for v in by_sel.values() for e in v["default"]]
    n_exact = sum(e["exact"] for e in all_default)
    f1 = check("pass" if n_exact == len(all_default) else "fail", exact=n_exact, queries=len(all_default))

    # F2: approximate queries, judged per selectivity bucket
    buckets = {}
    f2_ok = True
    for sel, v in sorted(by_sel.items()):
        rec = summarize_recall([e["recall"] for e in v["approx"]])
        short = int(sum(e["shortfall"] for e in v["approx"]))
        ok = short == 0 and rec["mean"] >= RECALL_MEAN and rec["p5"] >= RECALL_P5
        f2_ok &= ok
        buckets[f"{sel:g}"] = {"recall": rec, "shortfall": short, "pass": ok,
                               "default_exact_rate": float(np.mean([e["exact"] for e in v["default"]])),
                               "p50_ms": pct(v["ms"], 50), "p99_ms": pct(v["ms"], 99),
                               "approx_p50_ms": pct(v["approx_ms"], 50), "approx_p99_ms": pct(v["approx_ms"], 99),
                               "approx_methods": dict(v["methods"]),
                               "estimated_recall_mean": (float(np.mean([e["estimated_recall"] for e in v["approx"]]))
                                                         if all(e["estimated_recall"] is not None for e in v["approx"]) else None),
                               # the alternative estimator, judged on the queries the index answered
                               "geometric_gap": _geometric_gap(v["approx"])}
    f2 = check("pass" if f2_ok else "fail", thresholds={"recall_mean": RECALL_MEAN, "recall_p5": RECALL_P5},
               served_by_default_path=not has_approx)

    f3 = _f3(ctx, by_sel, groups)

    def cliffs_of(p99s: dict) -> tuple[float, list[str]]:
        median = float(np.median(list(p99s.values())))
        return median, [k for k, v in p99s.items() if v > CLIFF_RATIO * median]

    p99s = {k: b["p99_ms"] for k, b in buckets.items()}
    median, cliffs = cliffs_of(p99s)
    approx_p99s = {k: b["approx_p99_ms"] for k, b in buckets.items() if b["approx_p99_ms"] is not None}
    approx_median, approx_cliffs = cliffs_of(approx_p99s) if approx_p99s else (None, [])
    f4 = check("info", p99_ms=p99s, median_p99_ms=median, cliffs=cliffs,
               approx_p99_ms=approx_p99s, approx_median_p99_ms=approx_median, approx_cliffs=approx_cliffs)

    notes = []
    if not has_approx:
        notes.append("系統沒有「精確／近似」的查詢區分，F2 以預設查詢的結果判定。")
    return block(
        {"F1": f1, "F2": f2, "F3": f3, "F4": f4},
        violations=ctx.violations.get("AT-8"),
        metrics={"load_seconds": round(load_s, 2), "docs": len(corpus.docs), "dim": s.dim, "by_selectivity": buckets, "groups": groups},
        notes=notes,
    )
