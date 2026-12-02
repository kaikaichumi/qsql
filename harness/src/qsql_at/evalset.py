"""Retrieval quality on the real eval set (groundwork for spec AT-5 / AT-6): BM25, exact dense
and the system's hybrid fusion (RRF), all through the system under test, scored against the
dataset's qrels. The harness rebuilds RRF itself and counts any disagreement.

    qsql-at eval --corpus eval/datasets/qwen3-0.6b.json [--split dev] [--max-docs N] [--max-queries N]

Relevance is binary (grade >= 2). Metrics follow specs/zh-tw-eval-set.md section 7: Hit@5 (for
the ihower leaderboard), MRR@10, nDCG@10, Recall@100, reported per channel, per query bucket,
per source and per literal-overlap stratum (low < 0.3, high >= 0.6).
"""

from __future__ import annotations

import json
import math
import time
from collections import defaultdict
from datetime import datetime
from pathlib import Path

import numpy as np

from .adapter import create
from .metrics import pct
from .realdata import _load_vectors, _read_jsonl, load_manifest, rng
from .types import Chunk, Document, Query

RRF_K = 60
DEPTH = 100
CHANNELS = ("bm25", "dense", "rrf", "linear", "calibrated")
LINEAR_W = 0.5


def _metrics(ranked: list[str], relevant: set[str]) -> dict:
    hits = [1 if d in relevant else 0 for d in ranked[:DEPTH]]
    first = next((i for i, h in enumerate(hits) if h), None)
    dcg = sum(h / math.log2(i + 2) for i, h in enumerate(hits[:10]))
    ideal = sum(1 / math.log2(i + 2) for i in range(min(10, len(relevant))))
    return {
        "hit@5": float(any(hits[:5])),
        "mrr@10": 0.0 if first is None or first >= 10 else 1.0 / (first + 1),
        "ndcg@10": dcg / ideal if ideal else 0.0,
        "recall@100": sum(hits) / len(relevant) if relevant else 0.0,
    }


def _rrf(lists: list[list[str]]) -> list[str]:
    score: dict[str, float] = defaultdict(float)
    for ranked in lists:
        for rank, d in enumerate(ranked, start=1):
            score[d] += 1.0 / (RRF_K + rank)
    return [d for d, _ in sorted(score.items(), key=lambda x: (-x[1], x[0]))][:DEPTH]


def _mean(rows: list[dict], key: str) -> float | None:
    return float(np.mean([r[key] for r in rows])) if rows else None


def run_eval(manifest_path: str, system: str, split: str, max_docs: int | None, max_queries: int | None, out: str, seed: int,
             profile: str | None = None, fit: bool = False) -> Path:
    """Loads the corpus, runs every channel on the split's queries and scores them. With
    `profile` (a JSON file) calibrated fusion runs with it installed; with `fit` a profile is
    fitted on this split from the channel results (spec AT-5 E5) and written next to the
    report."""
    m = load_manifest(manifest_path)
    root = Path(m["root"])
    pvec, pids = _load_vectors(Path(m["passage_vectors"]))
    qvec, qids = _load_vectors(Path(m["query_vectors"]))
    dim = int(pvec.shape[1])

    texts: dict[str, str] = {}
    for rel in m.get("passages", ["corpus/passages.ref.jsonl"]):
        for row in _read_jsonl(root / rel):
            texts[row["passage_id"]] = row["text"]
    queries = {row["query_id"]: row for row in _read_jsonl(root / "queries" / "queries.jsonl")}
    qrels: dict[str, dict[str, tuple[int, float | None]]] = defaultdict(dict)
    spans = root / "qrels" / "spans.jsonl"
    if spans.exists():
        for row in _read_jsonl(spans):
            # the passage that covers the span: ids are "<doc_id>#<n>" in passages.ref.jsonl
            pid = row.get("passage_id")
            if pid is None:
                continue
            qrels[row["query_id"]][pid] = (int(row["grade"]), row.get("overlap"))
    else:
        for s in ("dev", "test", "train"):
            p = root / "qrels" / f"{s}.tsv"
            if p.exists():
                for line in p.read_text(encoding="utf-8").splitlines():
                    parts = line.split("\t")
                    if len(parts) >= 3:
                        qrels[parts[0]][parts[1]] = (int(parts[2]), None)

    # queries of the split with a relevant passage that has text and a vector
    pos = {pid: i for i, pid in enumerate(pids) if pid in texts}
    qpos = {q: i for i, q in enumerate(qids)}
    wanted = []
    for q, row in queries.items():
        if split != "all" and row.get("split") != split:
            continue
        rel = {p for p, (g, _) in qrels.get(q, {}).items() if g >= 2 and p in pos}
        if rel and q in qpos:
            wanted.append((q, rel))
    r = rng(seed, "eval-queries")
    r.shuffle(wanted)
    if max_queries:
        # stratified: round-robin over buckets
        by_bucket: dict[str, list] = defaultdict(list)
        for q, rel in wanted:
            by_bucket[queries[q].get("bucket", "?")].append((q, rel))
        picked, i = [], 0
        while len(picked) < max_queries and any(by_bucket.values()):
            for b in sorted(by_bucket):
                if by_bucket[b] and len(picked) < max_queries:
                    picked.append(by_bucket[b].pop())
            i += 1
        wanted = picked
    relevant_ids = {p for _, rel in wanted for p in rel}
    doc_ids = sorted(relevant_ids)
    if max_docs is None or max_docs > len(pos):
        max_docs = len(pos)
    if len(doc_ids) < max_docs:
        rest = [p for p in pos if p not in relevant_ids]
        r.shuffle(rest)
        doc_ids += rest[: max_docs - len(doc_ids)]

    run_dir = Path(out) / f"eval-{datetime.now():%Y%m%d-%H%M%S}-{system}-{Path(manifest_path).stem}"
    (run_dir / "work").mkdir(parents=True)
    adapter = create(system)
    adapter.setup({"path": str(run_dir / "work" / "eval.sqlite"), "dim": dim, "attr_schema": {"source": "text"}})
    profile_json = Path(profile).read_text(encoding="utf-8") if profile else None
    if profile_json:
        adapter.set_fusion_profile(profile_json)
    t0 = time.perf_counter()
    for i in range(0, len(doc_ids), 1000):
        adapter.begin()
        for pid in doc_ids[i : i + 1000]:
            vec = np.asarray(pvec[pos[pid]], dtype=np.float32)
            adapter.put_document(Document(pid, 1, "t", [], {"source": pid.split("-", 1)[0]}, [Chunk(0, texts[pid], vec)]))
        adapter.commit()
    load_s = time.perf_counter() - t0

    rows, raw, fit_rows = [], [], []
    rrf_disagreements = 0
    for q, rel in wanted:
        qrow = queries[q]
        vec = np.asarray(qvec[qpos[q]], dtype=np.float32)
        lex = adapter.search(Query("lexical", DEPTH, text=qrow["text"]))
        den = adapter.search(Query("dense", DEPTH, vector=vec))
        hyb = adapter.search(Query("hybrid", DEPTH, text=qrow["text"], vector=vec, fusion=f"rrf:{RRF_K}", window=DEPTH))
        lin = adapter.search(Query("hybrid", DEPTH, text=qrow["text"], vector=vec, fusion=f"linear:{LINEAR_W}", window=DEPTH))
        lists = {"bm25": [h.doc_id for h in lex.hits], "dense": [h.doc_id for h in den.hits], "rrf": [h.doc_id for h in hyb.hits],
                 "linear": [h.doc_id for h in lin.hits]}
        ms = {"bm25": lex.elapsed_ms, "dense": den.elapsed_ms, "rrf": hyb.elapsed_ms, "linear": lin.elapsed_ms}
        if profile_json:
            cal = adapter.search(Query("hybrid", DEPTH, text=qrow["text"], vector=vec, fusion="calibrated", window=DEPTH))
            lists["calibrated"] = [h.doc_id for h in cal.hits]
            ms["calibrated"] = cal.elapsed_ms
        else:
            lists["calibrated"] = lists["linear"]
            ms["calibrated"] = lin.elapsed_ms
        rrf_disagreements += lists["rrf"] != _rrf([lists["bm25"], lists["dense"]])
        # what a fit needs: the channel windows with scores and the dense top-1 cosine
        fit_row = {"bm25": [[h.doc_id, h.score] for h in lex.hits], "dense": [[h.doc_id, h.score] for h in den.hits],
                   "cosine": (lin.plan or {}).get("dense_top1_cosine")}
        overlaps = [o for p, (_, o) in qrels[q].items() if p in rel and o is not None]
        overlap = float(np.mean(overlaps)) if overlaps else None
        row = {
            "query_id": q,
            "bucket": qrow.get("bucket", "?"),
            "source": next(iter(rel)).split("-", 1)[0],
            "overlap": overlap,
            "stratum": None if overlap is None else ("low" if overlap < 0.3 else "high" if overlap >= 0.6 else "mid"),
            "ms": ms,
        }
        if fit:
            fit_rows.append({**fit_row, "relevant": rel})
        for ch, ranked in lists.items():
            row[ch] = _metrics(ranked, rel)
        rows.append(row)
        raw.append({**row, "top5": {ch: ranked[:5] for ch, ranked in lists.items()}, "relevant": sorted(rel)})
    adapter.teardown()

    def table(groups: dict[str, list[dict]]) -> dict:
        out = {}
        for g, rs in sorted(groups.items()):
            out[g] = {"n": len(rs), **{ch: {k: _mean([x[ch] for x in rs], k) for k in ("hit@5", "mrr@10", "ndcg@10", "recall@100")} for ch in CHANNELS}}
        return out

    by = lambda key: {str(r[key]): [x for x in rows if str(x[key]) == str(r[key])] for r in rows}  # noqa: E731
    report = {
        "manifest": {k: v for k, v in m.items() if not k.startswith("_")},
        "system": system,
        "split": split,
        "docs": len(doc_ids),
        "queries": len(rows),
        "load_seconds": round(load_s, 1),
        "latency_ms": {ch: {"p50": pct([r["ms"][ch] for r in rows], 50), "p99": pct([r["ms"][ch] for r in rows], 99)} for ch in CHANNELS},
        "rrf_disagreements": rrf_disagreements,
        "fusion_profile": json.loads(profile_json) if profile_json else None,
        "linear_lexical_weight": LINEAR_W,
        "overall": table({"all": rows}),
        "by_bucket": table(by("bucket")),
        "by_source": table(by("source")),
        "by_overlap": table({k: v for k, v in by("stratum").items() if k != "None"}),
    }
    (run_dir / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    with open(run_dir / "raw.jsonl", "w", encoding="utf-8") as f:
        for row in raw:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
    if fit:
        fitted = fit_profile(fit_rows, seed)
        fitted.update({"version": 1, "fitted_on": {"manifest": str(manifest_path), "split": split, "queries": len(fit_rows), "docs": len(doc_ids)},
                       "model": m.get("model"), "created": datetime.now().isoformat(timespec="seconds")})
        (run_dir / "fusion_profile.json").write_text(json.dumps(fitted, ensure_ascii=False, indent=1), encoding="utf-8")
        report["fitted_profile"] = fitted
        (run_dir / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    (run_dir / "summary.md").write_text(render(report), encoding="utf-8")
    return run_dir


def _minmax(scores: list[float]) -> np.ndarray:
    a = np.asarray(scores, dtype=float)
    if len(a) == 0:
        return a
    lo, hi = a.min(), a.max()
    return np.ones_like(a) if not hi > lo else (a - lo) / (hi - lo)


def fit_profile(fit_rows: list[dict], seed: int, n_boot: int = 200) -> dict:
    """Spec AT-5 E5: fit the calibrated fusion's lexical weight, σ(bias + slope × (cosine −
    pivot)), to the relevance judgements by nDCG@10 over a grid, pivot at the median cosine.
    The fused ranking for a query is the engine's rule exactly (min-max scores, missing
    channel = 0), so the fitted numbers transfer to the engine unchanged."""
    import itertools

    prepared = []
    for r in fit_rows:
        if not r["bm25"] and not r["dense"]:
            continue
        docs = {}
        for d, s in zip([d for d, _ in r["bm25"]], _minmax([s for _, s in r["bm25"]])):
            docs.setdefault(d, [0.0, 0.0])[0] = float(s)
        for d, s in zip([d for d, _ in r["dense"]], _minmax([-s * s for _, s in r["dense"]])):
            docs.setdefault(d, [0.0, 0.0])[1] = float(s)
        ids = sorted(docs)
        lex = np.array([docs[d][0] for d in ids])
        den = np.array([docs[d][1] for d in ids])
        relevant = np.array([d in r["relevant"] for d in ids])
        prepared.append((lex, den, relevant, r["cosine"], len(r["relevant"]), ids))
    cosines = np.array([p[3] for p in prepared if p[3] is not None])
    pivot = float(np.median(cosines)) if len(cosines) else 0.7

    def ndcg(lex, den, relevant, w, n_rel, ids):
        fused = w * lex + (1 - w) * den
        order = np.lexsort((ids, -fused))[:10]
        gains = relevant[order]
        dcg = float((gains / np.log2(np.arange(2, 2 + len(gains)))).sum())
        ideal = float((1 / np.log2(np.arange(2, 2 + min(10, n_rel)))).sum())
        return dcg / ideal if ideal else 0.0

    def score(bias, slope, rows):
        total = 0.0
        for lex, den, relevant, c, n_rel, ids in rows:
            w = 1.0 if c is None else 1.0 / (1.0 + np.exp(-(bias + slope * (c - pivot))))
            total += ndcg(lex, den, relevant, w, n_rel, np.array(ids))
        return total / max(1, len(rows))

    grid = list(itertools.product((-0.6, -0.4, -0.2, 0.0, 0.2, 0.4, 0.6), (0.0, -2.5, -5.0, -7.5, -10.0, -15.0)))
    results = sorted(((score(b, s, prepared), b, s) for b, s in grid), reverse=True)
    best_ndcg, bias, slope = results[0]
    fixed = max((score(b, 0.0, prepared), b) for b in (-0.4, -0.2, 0.0, 0.2, 0.4))
    return {"bias": bias, "slope": slope, "pivot": pivot, "fit": {"ndcg@10": best_ndcg, "fixed_weight_ndcg@10": fixed[0],
            "fixed_weight": 1.0 / (1.0 + np.exp(-fixed[1])), "grid": [{"bias": b, "slope": s, "ndcg@10": n} for n, b, s in results[:5]]}}


METRICS = ("hit@5", "mrr@10", "ndcg@10", "recall@100")


def compare_runs(run_a: str, run_b: str, channel_a: str, channel_b: str, n_boot: int = 2000, seed: int = 42) -> dict:
    """Spec AT-5 E4: two settings compared query by query, with a paired bootstrap 95%
    confidence interval of the mean difference and a sign-flip randomization p-value. A
    setting is a run directory (from `qsql-at eval`) plus a channel in it."""
    rows_a = {r["query_id"]: r for r in _read_jsonl(Path(run_a) / "raw.jsonl")}
    rows_b = {r["query_id"]: r for r in _read_jsonl(Path(run_b) / "raw.jsonl")}
    common = sorted(set(rows_a) & set(rows_b))
    if not common:
        raise ValueError("the two runs share no query")
    r = np.random.default_rng(seed)
    out = {"a": {"run": run_a, "channel": channel_a}, "b": {"run": run_b, "channel": channel_b}, "queries": len(common), "metrics": {}, "by_group": {}, "per_query": []}
    groups = defaultdict(list)
    for q in common:
        ra, rb = rows_a[q], rows_b[q]
        groups["all"].append(q)
        groups["bucket:" + str(ra.get("bucket"))].append(q)
        groups["source:" + str(ra.get("source"))].append(q)
        if ra.get("stratum"):
            groups["overlap:" + ra["stratum"]].append(q)
        out["per_query"].append({"query_id": q, **{m: rb[channel_b][m] - ra[channel_a][m] for m in METRICS}})
    for g, qs in sorted(groups.items()):
        res = {"n": len(qs)}
        for m in METRICS:
            d = np.array([rows_b[q][channel_b][m] - rows_a[q][channel_a][m] for q in qs])
            mean = float(d.mean())
            idx = r.integers(0, len(d), size=(n_boot, len(d)))
            boot = d[idx].mean(axis=1)
            lo, hi = float(np.percentile(boot, 2.5)), float(np.percentile(boot, 97.5))
            signs = r.choice([-1.0, 1.0], size=(n_boot, len(d)))
            null = (d * signs).mean(axis=1)
            p = float((np.abs(null) >= abs(mean)).mean())
            res[m] = {"a": float(np.mean([rows_a[q][channel_a][m] for q in qs])), "b": float(np.mean([rows_b[q][channel_b][m] for q in qs])),
                      "diff": mean, "ci95": [lo, hi], "p_signflip": p, "wins": int((d > 0).sum()), "losses": int((d < 0).sum()), "ties": int((d == 0).sum())}
        (out["metrics"] if g == "all" else out["by_group"])[g if g != "all" else "all"] = res
    out["metrics"] = out["metrics"]["all"]
    return out


def render_comparison(cmp: dict) -> str:
    a, b = cmp["a"], cmp["b"]
    lines = [f"# 設定比較：A = {Path(a['run']).name}／{a['channel']}，B = {Path(b['run']).name}／{b['channel']}", "",
             f"- 共同查詢 {cmp['queries']:,} 題；差異 = B − A；成對 bootstrap 95% 信賴區間與符號翻轉檢定 p 值", "",
             "| 分組 | 題數 | 指標 | A | B | 差異 | 95% CI | p | B 勝／負／平 |", "|---|---|---|---|---|---|---|---|---|"]
    def rows(g, res):
        for m in METRICS:
            v = res[m]
            lines.append(f"| {g} | {res['n']} | {m} | {v['a']:.4f} | {v['b']:.4f} | {v['diff']:+.4f} | [{v['ci95'][0]:+.4f}, {v['ci95'][1]:+.4f}] | {v['p_signflip']:.3f} | {v['wins']}／{v['losses']}／{v['ties']} |")
    rows("all", cmp["metrics"])
    for g, res in cmp["by_group"].items():
        rows(g, res)
    return "\n".join(lines) + "\n"


def render(rep: dict) -> str:
    lines = [
        f"# 真實評測集品質（{rep['system']}，{rep['manifest'].get('model', '?')}）",
        "",
        f"- 語料 {rep['docs']:,} 段，問題 {rep['queries']:,} 題（split：{rep['split']}），載入 {rep['load_seconds']} 秒",
        "- 延遲 p50／p99：" + "、".join(f"{ch} {v['p50']:.2f}／{v['p99']:.2f} ms" for ch, v in rep["latency_ms"].items()),
        f"- 系統的 RRF 與測試工具重建的 RRF 不一致的查詢：{rep.get('rrf_disagreements', 0)}",
        f"- linear：lexical 權重 {rep.get('linear_lexical_weight', 0.5)}；calibrated："
        + (f"設定檔 bias {rep['fusion_profile']['bias']}、slope {rep['fusion_profile']['slope']}、pivot {rep['fusion_profile']['pivot']:.3f}"
           if rep.get("fusion_profile") else "沒有設定檔，數字與 linear 相同"),
        "",
    ]
    if rep.get("fitted_profile"):
        f = rep["fitted_profile"]
        lines += [f"- 擬合（AT-5 E5）：bias {f['bias']}、slope {f['slope']}、pivot {f['pivot']:.3f}；擬合分割上 nDCG@10 {f['fit']['ndcg@10']:.4f}"
                  f"（固定權重最佳 {f['fit']['fixed_weight_ndcg@10']:.4f}）；設定檔寫在 fusion_profile.json", ""]

    def block(title: str, groups: dict) -> None:
        lines.append(f"## {title}")
        lines.append("")
        lines.append("| 分組 | 題數 | 通道 | Hit@5 | MRR@10 | nDCG@10 | Recall@100 |")
        lines.append("|---|---|---|---|---|---|---|")
        for g, v in groups.items():
            for ch in CHANNELS:
                s = v[ch]
                lines.append(f"| {g} | {v['n']} | {ch} | {s['hit@5']:.4f} | {s['mrr@10']:.4f} | {s['ndcg@10']:.4f} | {s['recall@100']:.4f} |")
        lines.append("")

    block("整體", rep["overall"])
    block("依查詢類別", rep["by_bucket"])
    block("依來源", rep["by_source"])
    if rep["by_overlap"]:
        block("依字面重疊（低 < 0.3、高 ≥ 0.6）", rep["by_overlap"])
    return "\n".join(lines)
