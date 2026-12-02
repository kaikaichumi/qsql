"""Recall, shortfall and latency helpers shared by the tests."""

from __future__ import annotations

from typing import Callable

import numpy as np

from .types import SearchResult

# float32 distance noise between systems is ~1e-6; anything within this of the k-th exact
# distance counts as a correct neighbour (handles ties at the boundary)
DIST_TOL = 1e-5


def pct(xs, p: float) -> float | None:
    return float(np.percentile(xs, p)) if len(xs) else None


def latency(ms: list[float]) -> dict:
    return {"p50": pct(ms, 50), "p99": pct(ms, 99), "n": len(ms)}


def summarize_recall(recalls: list[float]) -> dict:
    return {"mean": float(np.mean(recalls)) if recalls else None, "p5": pct(recalls, 5), "n": len(recalls)}


def dense_eval(
    result: SearchResult,
    oracle_dists: np.ndarray,
    n_eligible: int,
    k: int,
    distance: Callable[[str], float],
) -> dict:
    """Score one dense result against the exact answer.

    Returns expected count min(k, eligible), returned count, recall@k (tie-tolerant), whether
    the result is exactly the oracle answer in order (spec AT-8 F1), and whether it fell short.
    """
    expected = min(k, n_eligible)
    ids = [h.chunk_id for h in result.hits]
    if expected == 0:
        return {"expected": 0, "returned": len(ids), "recall": 1.0, "exact": not ids, "shortfall": False}
    kth = float(oracle_dists[expected - 1])
    good: set[str] = set()
    dists = []
    for cid in ids:
        d = float("inf") if cid in result.bad else distance(cid)
        dists.append(d)
        if d <= kth + DIST_TOL:
            good.add(cid)
    recall = min(len(good), expected) / expected
    ordered = all(dists[i] <= dists[i + 1] + DIST_TOL for i in range(len(dists) - 1))
    return {
        "expected": expected,
        "returned": len(ids),
        "recall": recall,
        "exact": recall == 1.0 and len(ids) == expected and ordered,
        "shortfall": len(ids) < expected,
    }
