"""AT-7 P5, the memory budget: load the tier's corpus into a store opened with a budget B,
reopen it, run cold and warm queries, and watch the driver process's resident memory the whole
time. The peak above the process's baseline (interpreter and libraries) must stay within
B × 1.1 plus a fixed allowance (spec AT-7 P5, 建議起點 32 MB); open time and cold versus warm
latencies are recorded.
"""

from __future__ import annotations

import json
import statistics
import time

import numpy as np

from ..corpus import ClusterSpace, TextGen, rng
from ..remote import RemoteAdapter
from ..types import Chunk, Document, Query, Unsupported
from .common import check

BY_INTERFACE = "（依介面判定，非實測）"
MIN_BUDGET = 64 << 20          # the smallest budget tried: columns and maps need some room
RAW_SHARE = 16                 # budget = raw vector bytes / 16 (spec example: 4 GB raw, 256 MB)
ALLOWANCE = 32 << 20           # fixed overhead the spec allows beyond B × 1.1 (建議起點)
BATCH = 100               # small batches: the driver's JSON buffers count in its RSS too
QUERIES = 20
WORDS = 20
SPREAD = 0.3


def _p50(xs: list[float]) -> float:
    return round(statistics.median(xs), 2) if xs else 0.0


def compare_modes(a: dict, b: dict) -> dict:
    """AT-7 P1: the same tests run in two modes (say embedded and server) must agree check by
    check: same statuses, same violation totals, same counts the headline is built from.
    Timings are not compared."""
    ra, rb = a.get("results", a), b.get("results", b)
    diffs = []
    compared = 0
    counted = ("violations", "leaks", "shortfall", "ok", "cases", "passed", "total", "exact", "queries", "missing", "stale_hits", "crash_points")
    for tid in sorted(set(ra) & set(rb)):
        ca, cb = ra[tid].get("checks", {}), rb[tid].get("checks", {})
        for k in sorted(set(ca) | set(cb)):
            xa, xb = ca.get(k, {}), cb.get(k, {})
            compared += 1
            if xa.get("status") != xb.get("status"):
                diffs.append(f"{tid} {k}: status {xa.get('status')} vs {xb.get('status')}")
                continue
            for f in counted:
                # AT-1's workload diverges after a kill during a commit (whether the commit
                # landed is a matter of timing), so its query counts are not compared
                if tid == "AT-1" and f == "queries":
                    continue
                if f in xa and f in xb and xa[f] != xb[f]:
                    diffs.append(f"{tid} {k}: {f} {xa[f]} vs {xb[f]}")
        va = sum(sum(s.values()) for s in ra[tid].get("violations", {}).values()) if isinstance(ra[tid].get("violations"), dict) else None
        vb = sum(sum(s.values()) for s in rb[tid].get("violations", {}).values()) if isinstance(rb[tid].get("violations"), dict) else None
        if va != vb:
            diffs.append(f"{tid}: violations {va} vs {vb}")
    return {
        "status": "pass" if not diffs and compared else "fail",
        "tests": sorted(set(ra) & set(rb)),
        "only_in_a": sorted(set(ra) - set(rb)),
        "only_in_b": sorted(set(rb) - set(ra)),
        "checks_compared": compared,
        "differences": diffs,
        "systems": [a.get("system", {}).get("name"), b.get("system", {}).get("name")],
    }


def run_p5(ctx) -> dict:
    ctx.ensure_info()
    caps = set(ctx.capabilities or [])
    if "memory_budget" not in caps:
        return check("unsupported", reason="系統沒有記憶體預算設定" + BY_INTERFACE)
    s = ctx.suite
    n, dim = s.n_flat, s.dim
    raw = n * dim * 4
    budget = max(MIN_BUDGET, raw // RAW_SHARE)
    limit = int(budget * 1.1 + ALLOWANCE)
    config = {"dim": dim, "attr_schema": {"n": "int"}, "memory_budget": budget}
    remote = ctx.adapter("AT-7", "p5", **config)
    space = ClusterSpace(dim, max(16, n // 500), ctx.seed)
    text = TextGen(ctx.seed)
    r = rng(ctx.seed, "p5")
    peak = {"load": 0, "cold": 0, "warm": 0}
    try:
        baseline = remote.rss_bytes()
        t0 = time.perf_counter()
        for start in range(0, n, BATCH):
            ids = np.arange(start, min(start + BATCH, n))
            vectors = space.sample(ids % space.n_clusters, r, SPREAD)
            docs = []
            for i, v in zip(ids.tolist(), vectors):
                cid = f"p{i}#1#0"
                docs.append(Document(f"p{i}", 1, "t0", ["g0"], {"n": i}, [Chunk(0, text.chunk_text(r, cid, WORDS), v)]))
            remote.begin()
            remote.put_documents(docs)
            remote.commit()
            peak["load"] = max(peak["load"], remote.rss_bytes())
        load_s = time.perf_counter() - t0
        remote.checkpoint()
        peak["load"] = max(peak["load"], remote.rss_bytes())
        remote.close(teardown=False)

        # reopen under the same budget: the open must not rebuild, and the first queries read
        # from a cold pool
        remote = RemoteAdapter(ctx.system, ctx.run_dir / "logs" / "at7_p5_reopen.log")
        t0 = time.perf_counter()
        remote.open({"path": str(ctx.run_dir / "work" / "at7_p5.sqlite"), "database": f"qsqlat_{ctx.tag}_at7_p5", **config})
        open_s = time.perf_counter() - t0
        reopened = remote.rss_bytes()
        qv = space.sample(rng(ctx.seed, "p5-q").integers(0, space.n_clusters, QUERIES), rng(ctx.seed, "p5-qn"), SPREAD)
        qt = [" ".join(text.sample(rng(ctx.seed, "p5-qt", i), 3)) for i in range(QUERIES)]
        kinds = {
            "dense_exact": lambda i: Query("dense", 10, vector=qv[i]),
            "dense_approx": lambda i: Query("dense", 10, vector=qv[i], approx=0.95),
            "dense_filtered": lambda i: Query("dense", 10, vector=qv[i], filters=["lt", "n", n // 10]),
            "lexical": lambda i: Query("lexical", 10, text=qt[i]),
            "hybrid": lambda i: Query("hybrid", 10, text=qt[i], vector=qv[i]),
        }
        latency = {}
        methods = {}
        for phase in ("cold", "warm"):
            for name, mk in kinds.items():
                ms = []
                for i in range(QUERIES):
                    res = remote.search(mk(i))
                    ms.append(res.elapsed_ms)
                    if phase == "warm":
                        methods.setdefault(name, {})
                        methods[name][res.method] = methods[name].get(res.method, 0) + 1
                latency[f"{phase}_{name}"] = _p50(ms)
                peak[phase] = max(peak[phase], remote.rss_bytes())
        status = remote.info().get("config", {}).get("storage_status")
    except Unsupported as e:
        return check("unsupported", reason=str(e))
    finally:
        remote.close()
    delta = {k: v - baseline for k, v in peak.items()}
    worst = max(delta.values())
    mb = lambda b: round(b / 2**20, 1)  # noqa: E731
    return check(
        "pass" if worst <= limit else "fail",
        budget_mb=mb(budget),
        limit_mb=mb(limit),
        docs=n,
        dim=dim,
        rss_baseline_mb=mb(baseline),
        rss_after_reopen_mb=mb(reopened),
        rss_peak_mb={k: mb(v) for k, v in peak.items()},
        rss_peak_delta_mb=mb(worst),
        rss_peak_delta_by_phase_mb={k: mb(v) for k, v in delta.items()},
        load_seconds=round(load_s, 2),
        open_seconds=round(open_s, 3),
        cold_p50_ms=latency.get("cold_dense_exact"),
        warm_p50_ms=latency.get("warm_dense_exact"),
        latency_p50_ms=latency,
        warm_methods=methods,
        engine_storage_status=status,
        note="RSS 是驅動子行程（Python 直譯器加引擎）的常駐記憶體，基準值在建立空資料庫後量測",
    )
