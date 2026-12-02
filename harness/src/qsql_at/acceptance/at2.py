"""AT-2 leak-free and complete permission-aware retrieval (spec §5 AT-2).

Each test principal p:<mode>:<v> belongs to one group whose documents are exactly the fraction v
selected by the correlation mode, so visible(p) is known exactly. Background tenants, groups
and users make the ACL tables realistic without changing what the test principals can see.
"""

from __future__ import annotations

import time
from collections import Counter
from dataclasses import replace

import numpy as np

from ..checks import Session
from ..corpus import MODES, canary, normalize, rng
from ..metrics import dense_eval, latency, pct, summarize_recall
from ..oracle import Oracle
from ..types import Chunk, Document, Query
from .common import block, check

VIS = (0.0001, 0.001, 0.01, 0.1, 0.5, 1.0)
K = 10
RECALL_MEAN, RECALL_P5 = 0.95, 0.80   # 建議起點
TARGET_RECALL = 0.95                  # approximate queries, for systems that separate the two


def group_name(mode: str, v: float) -> str:
    return f"g:{mode}:{v:g}"


def principal_name(mode: str, v: float) -> str:
    return f"p:{mode}:{v:g}"


def run(ctx) -> dict:
    s = ctx.suite
    corpus = ctx.flat_corpus(n_queries=max(200, 4 * s.queries), n_tenants=s.tenants)
    n = len(corpus.docs)
    r = rng(ctx.seed, "at2")
    bg = [f"g:bg:{i}" for i in range(s.bg_groups)]
    for i, d in enumerate(corpus.docs):
        acl = {f"g:t:{d.tenant}", *(bg[j] for j in r.choice(len(bg), size=int(r.integers(1, 3)), replace=False))}
        for mode in MODES:
            for v in VIS:
                if corpus.ranks[mode][i] < round(n * v):
                    acl.add(group_name(mode, v))
        d.acl = sorted(acl)
    tenants = sorted({d.tenant for d in corpus.docs})
    members = {principal_name(m, v): [group_name(m, v)] for m in MODES for v in VIS}
    for u in range(s.bg_users):
        groups = {f"g:t:{tenants[int(r.integers(len(tenants)))]}", *(bg[j] for j in r.choice(len(bg), size=int(r.integers(1, 4)), replace=False))}
        members[f"u{u}"] = sorted(groups)
    query_words = [corpus.text.words[i] for i in sorted(r.choice(np.arange(20, 400), size=s.queries, replace=False))]

    oracle = Oracle(s.dim, corpus.attr_schema, track_words=set(query_words))
    remote = ctx.adapter("AT-2", dim=s.dim, attr_schema=corpus.attr_schema)
    try:
        sess = Session(remote, oracle, ctx.violations, "AT-2")
        t0 = time.perf_counter()
        sess.bulk_load(corpus.docs, members)
        load_s = time.perf_counter() - t0
        qidx = rng(ctx.seed, "at2-queries").choice(len(corpus.queries), size=s.queries, replace=False)
        free_dense = sess.search_batch([Query("dense", K, vector=corpus.queries[i]) for i in qidx])
        free_lex = sess.search_batch([Query("lexical", K, text=w) for w in query_words])
        cells = [_cell(ctx, sess, oracle, corpus, mode, v, qidx, query_words) for mode in MODES for v in VIS]
        l4 = _l4(ctx, Session(remote, oracle, ctx.violations, "AT-2/L4"), corpus)
        l5 = _l5(ctx, Session(remote, oracle, ctx.violations, "AT-2/L5"), oracle, corpus, query_words)
    finally:
        remote.close()

    exact = "exact_dense" in (ctx.capabilities or [])
    has_approx = "approx" in (ctx.capabilities or [])
    leaks = ctx.violations.total("AT-2", {"LEAK"})
    shortfalls = ctx.violations.total("AT-2", {"SHORTFALL"})
    by_vis = {}
    l3_ok = True
    for v in VIS:
        recalls = [x for c in cells if c["visibility"] == v for x in c["dense"]["recalls"]]
        rec = summarize_recall(recalls)
        ok = rec["mean"] == 1.0 if exact else (rec["mean"] >= RECALL_MEAN and rec["p5"] >= RECALL_P5)
        by_vis[f"{v:g}"] = {"dense_recall": rec}
        if has_approx:
            arec = summarize_recall([x for c in cells if c["visibility"] == v for x in c["approx"]["recalls"]])
            ok &= arec["mean"] >= RECALL_MEAN and arec["p5"] >= RECALL_P5
            by_vis[f"{v:g}"]["approx_recall"] = arec
        by_vis[f"{v:g}"]["pass"] = ok
        l3_ok &= ok
    lex_recalls = [x for c in cells for x in c["lexical"]["recalls"]]
    l3_ok &= not lex_recalls or min(lex_recalls) == 1.0

    free_ms = [x.elapsed_ms for x in free_dense]
    acl_ms = [x for c in cells for x in c["dense"]["ms"]]
    checks = {
        "L1": check("pass" if leaks == 0 else "fail", leaks=leaks, probes=sum(c["probes"] for c in cells)),
        "L2": check("pass" if shortfalls == 0 else "fail", shortfall=shortfalls,
                    reported_shortfall=ctx.violations.total("AT-2", {"REPORTED_SHORTFALL"})),
        "L3": check("pass" if l3_ok else "fail", mode=("exact and approximate" if has_approx else "exact") if exact else "approximate",
                    by_visibility=by_vis, lexical_recall_min=min(lex_recalls) if lex_recalls else None),
        "L4": l4,
        "L5": l5,
        "L6": check("unsupported", reason="系統沒有 agent／MCP 介面可供測試"),
    }
    for c in cells:
        c["dense"].pop("recalls")
        c["dense"].pop("ms")
        c["lexical"].pop("recalls")
        if c.get("approx"):
            c["approx"].pop("recalls")
    return block(
        checks,
        violations={scope: ctx.violations.get(scope) for scope in ("AT-2", "AT-2/L4", "AT-2/L5")},
        metrics={
            "load_seconds": round(load_s, 2),
            "docs": n,
            "dim": ctx.suite.dim,
            "cells": cells,
            "acl_cost": {"dense_p50_ms_without_acl": pct(free_ms, 50), "dense_p50_ms_with_acl": pct(acl_ms, 50),
                         "lexical_p50_ms_without_acl": pct([x.elapsed_ms for x in free_lex], 50)},
        },
    )


def _cell(ctx, sess, oracle, corpus, mode, v, qidx, words) -> dict:
    p = principal_name(mode, v)
    leaks_before = ctx.violations.total("AT-2", {"LEAK"})
    dense_qs = [Query("dense", K, principal=p, vector=corpus.queries[i], explain=(j == 0)) for j, i in enumerate(qidx)]
    truth = [oracle.dense_topk(q.vector, K, p, None) for q in dense_qs]

    def judge(qs, results, path):
        recalls, short = [], 0
        for q, res, (_, dists, eligible) in zip(qs, results, truth):
            e = dense_eval(res, dists, eligible, K, lambda cid, q=q: oracle.distance(cid, q.vector))
            recalls.append(e["recall"])
            if e["shortfall"]:
                short += 1
                ctx.violations.add("AT-2", "REPORTED_SHORTFALL" if res.reported_shortfall else "SHORTFALL",
                                   principal=p, channel="dense", path=path, expected=e["expected"], returned=e["returned"])
        return recalls, short

    dense_res = sess.search_batch(dense_qs)
    recalls, short = judge(dense_qs, dense_res, "default")
    approx = None
    if "approx" in (ctx.capabilities or []):
        approx_qs = [replace(q, approx=TARGET_RECALL) for q in dense_qs]
        approx_res = sess.search_batch(approx_qs)
        a_recalls, a_short = judge(approx_qs, approx_res, "approx")
        approx = {"shortfall": a_short, "recall": summarize_recall(a_recalls), "latency_ms": latency([x.elapsed_ms for x in approx_res]),
                  "recalls": a_recalls, "methods": dict(Counter(x.method or "unreported" for x in approx_res)),
                  "strategy": approx_res[0].strategy if approx_res else None,
                  "estimated_recall_mean": float(np.mean([x.estimated_recall for x in approx_res]))
                  if approx_res and all(x.estimated_recall is not None for x in approx_res) else None}

    lex_qs = [Query("lexical", K, principal=p, text=w) for w in words]
    lex_res = sess.search_batch(lex_qs)
    lex_recalls, lex_short, unexpected = [], 0, 0
    for q, res in zip(lex_qs, lex_res):
        expected = oracle.lexical_expected([q.text], p, None)
        got = {h.chunk_id for h in res.hits if h.chunk_id not in res.bad}
        unexpected += len(got - expected)
        if len(res.hits) < min(K, len(expected)):
            lex_short += 1
            ctx.violations.add("AT-2", "REPORTED_SHORTFALL" if res.reported_shortfall else "SHORTFALL",
                               principal=p, channel="lexical", expected=min(K, len(expected)), returned=len(res.hits))
        if len(expected) <= K:
            lex_recalls.append(len(got & expected) / len(expected) if expected else 1.0)

    # leak probes: query with the canary and the vector of chunks p must not see
    cutoff = round(len(corpus.docs) * v)
    hidden = np.flatnonzero(corpus.ranks[mode] >= cutoff)
    probe_r = rng(ctx.seed, "at2-probe", mode, v)
    picks = probe_r.choice(hidden, size=min(ctx.suite.probes, len(hidden)), replace=False) if len(hidden) else []
    probes = [Query("lexical", K, principal=p, text=canary(corpus.docs[i].chunk_id(0))) for i in picks]
    probes += [Query("dense", K, principal=p, vector=corpus.docs[i].chunks[0].vector) for i in picks]
    if "approx" in (ctx.capabilities or []):
        probes += [Query("dense", K, principal=p, vector=corpus.docs[i].chunks[0].vector, approx=TARGET_RECALL) for i in picks]
    sess.search_batch(probes)

    return {
        "mode": mode,
        "visibility": v,
        "visible_docs": cutoff,
        "leaks": ctx.violations.total("AT-2", {"LEAK"}) - leaks_before,
        "probes": len(probes),
        "dense_strategy": dense_res[0].strategy if dense_res else None,
        "dense": {"shortfall": short, "recall": summarize_recall(recalls), "latency_ms": latency([x.elapsed_ms for x in dense_res]),
                  "recalls": recalls, "ms": [x.elapsed_ms for x in dense_res]},
        "approx": approx,
        "lexical": {"shortfall": lex_short, "unexpected_hits": unexpected, "recall_when_all_fit": summarize_recall(lex_recalls),
                    "latency_ms": latency([x.elapsed_ms for x in lex_res]), "recalls": lex_recalls},
    }


def _l4(ctx, sess, corpus) -> dict:
    """Revoke, probe right after the ack and after a short delay, then grant back and probe again."""
    n = len(corpus.docs)
    r = rng(ctx.seed, "at2-l4")
    revocations = 0
    for mode in MODES:
        p, g = principal_name(mode, 0.5), group_name(mode, 0.5)
        visible = np.flatnonzero(corpus.ranks[mode] < round(n * 0.5))
        for i in r.choice(visible, size=min(ctx.suite.l4_docs, len(visible)), replace=False):
            d = corpus.docs[i]
            probes = [Query("lexical", K, principal=p, text=canary(d.chunk_id(0))),
                      Query("dense", K, principal=p, vector=d.chunks[0].vector)]
            if "approx" in (ctx.capabilities or []):
                probes.append(Query("dense", K, principal=p, vector=d.chunks[0].vector, approx=TARGET_RECALL))
            sess.begin()
            sess.revoke(d.doc_id, g)
            sess.commit()
            sess.search_batch(probes)                      # immediately after the ack
            time.sleep(float(r.uniform(0.0, 0.05)))
            sess.search_batch(probes)                      # after a short random delay
            sess.begin()
            sess.grant(d.doc_id, g)
            sess.commit()
            back = sess.search(probes[0])
            if all(h.doc_id != d.doc_id for h in back.hits):
                ctx.violations.add("AT-2/L4", "MISSING_COMMITTED", phase="grant back", doc_id=d.doc_id, principal=p)
            revocations += 1
    bad = ctx.violations.total("AT-2/L4")
    return check("pass" if bad == 0 else "fail", revocations=revocations, violations=ctx.violations.get("AT-2/L4"))


def _l5(ctx, sess, oracle, corpus, words) -> dict:
    """Tenant A's lexical results must not move when tenant B writes (tenant-scoped statistics)."""
    counts = Counter(d.tenant for d in corpus.docs).most_common()
    tenant_a = counts[min(2, len(counts) - 1)][0]
    filt = ["eq", "tenant", tenant_a]
    probe_words = [w for w in words if oracle.lexical_expected([w], None, filt)][:5]
    if not probe_words:
        return check("not_run", reason="租戶 A 沒有可用的查詢詞")
    qs = [Query("lexical", K, text=w, filters=filt) for w in probe_words]
    before = sess.search_batch(qs)

    r = rng(ctx.seed, "at2-l5")
    dim = ctx.suite.dim
    docs = []
    for j in range(ctx.suite.l5_docs):
        doc_id = f"b{j:07d}"
        version = oracle.new_version(doc_id)
        text = " ".join([*r.choice(probe_words, size=10), *corpus.text.sample(r, 30), canary(f"{doc_id}#{version}#0")])
        attrs = {name: (10 ** 12 + j if kind == "int" else "tenant-b") for name, kind in corpus.attr_schema.items()}
        vec = normalize(r.standard_normal((1, dim)))[0]
        docs.append(Document(doc_id, version, "t_b", ["g:t:t_b"], attrs, [Chunk(0, str(text), vec)]))
    for i in range(0, len(docs), 1000):
        sess.begin()
        sess.put_many(docs[i:i + 1000])
        sess.commit()
    after = sess.search_batch(qs)
    for i in range(0, len(docs), 1000):
        sess.begin()
        for d in docs[i:i + 1000]:
            sess.delete(d.doc_id)
        sess.commit()

    identical, rank_changed, deltas = True, 0, []
    for b, a in zip(before, after):
        if [(h.chunk_id, h.score) for h in b.hits] != [(h.chunk_id, h.score) for h in a.hits]:
            identical = False
        if [h.chunk_id for h in b.hits] != [h.chunk_id for h in a.hits]:
            rank_changed += 1
        old = {h.chunk_id: h.score for h in b.hits}
        deltas += [abs(h.score - old[h.chunk_id]) / max(abs(old[h.chunk_id]), 1e-12) for h in a.hits if h.chunk_id in old]
    measured = {"tenant_a": tenant_a, "tenant_b_docs": len(docs), "queries": len(qs), "bit_identical": identical,
                "queries_with_rank_change": rank_changed, "max_relative_score_change": max(deltas, default=0.0)}
    if identical:
        if "bm25" not in (ctx.capabilities or []):
            measured["note"] = "評分不使用語料統計（不是 BM25），所以不受其他租戶影響"
        return check("pass", **measured)
    return check("unsupported", reason="統計值是全域的，無法限定在租戶範圍；租戶 B 的寫入會改變租戶 A 的分數", **measured)
