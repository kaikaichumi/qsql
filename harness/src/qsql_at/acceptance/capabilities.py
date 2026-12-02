"""AT-3, AT-4, AT-5 and AT-7: what can be judged before their full scenarios exist.

AT-3 is probed at runtime. The rest are judged from the adapter interface and the system's
declared capabilities, and every such judgement says so in its reason, so the report never
presents a missing scenario as a measured result.
"""

from __future__ import annotations

import json

from ..checks import Session
from ..corpus import build_flat_corpus, normalize, rng
from ..oracle import Oracle
from ..types import Chunk, Document, Query, Unsupported
from .at7 import run_p5
from .common import block, check

BY_INTERFACE = "（依介面判定，非實測）"
ANN_MISS_MIN = 0.99     # spec AT-3 W1: ANN_MISS judged after recomputation, ≥ 99% (建議起點)
ANN_TARGET = 0.3        # a low target recall, so the approximate search misses neighbours
RRF_K = 60.0            # the RRF constant the details are rebuilt against
LINEAR_W = 0.6          # the lexical weight the linear details are rebuilt against
HYBRID_WINDOW = 30


def _minmax(scores: dict) -> dict:
    if not scores:
        return {}
    lo, hi = min(scores.values()), max(scores.values())
    if not hi > lo:
        return {k: 1.0 for k in scores}
    return {k: (v - lo) / (hi - lo) for k, v in scores.items()}


def run_at3(ctx) -> dict:
    dim, k = 16, 10
    corpus = build_flat_corpus(ctx.seed, 2000, dim, n_queries=100)
    for i, d in enumerate(corpus.docs):
        d.acl = ["g:p"] if corpus.ranks["random"][i] % 2 == 0 else ["g:other"]
    words = corpus.text.words[:400]
    oracle = Oracle(dim, corpus.attr_schema, track_words=set(words))
    remote = ctx.adapter("AT-3", dim=dim, attr_schema=corpus.attr_schema)
    try:
        sess = Session(remote, oracle, ctx.violations, "AT-3")
        sess.bulk_load(corpus.docs, {"p": ["g:p"]})
        probe = Query("dense", k, principal="p", vector=corpus.queries[0])
        hybrid = "hybrid" in (ctx.capabilities or [])
        w5 = None
        if not hybrid:
            res = sess.search(probe)
            if res.hits and all(h.details for h in res.hits):
                w5 = check("not_run", reason="結果附有 details，但內容判定尚未實作")
            else:
                w5 = check("unsupported", reason="結果沒有分數組成（各通道名次、分數、貢獻）")
        try:
            remote.why_not(probe, corpus.docs[0].chunk_id(0))
        except Unsupported as e:
            why = check("unsupported", reason=f"沒有 WHY NOT（{e}）")
            return block({"W1": why, "W2": dict(why), "W3": dict(why), "W4": dict(why), "W5": w5 or check("unsupported", reason="沒有混合檢索")})
        checks = _judge_why_not(ctx, sess, remote, oracle, corpus, words, k)
        if hybrid:
            hy = _judge_hybrid(ctx, sess, remote, oracle, corpus, words, k)
            w1 = checks["W1"]
            w1["by_case"].update(hy["by_case"])
            w1["cases"] += sum(v["total"] for v in hy["by_case"].values())
            w1["wrong_examples"] = (w1.get("wrong_examples") or []) + hy["wrong"][:5]
            if any(v["ok"] != v["total"] for v in hy["by_case"].values()):
                w1["status"] = "fail"
            checks["W2"]["checked"] += hy["fusion_checked"]
            if hy["fusion_bad"]:
                checks["W2"]["status"] = "fail"
                checks["W2"]["examples"] = (checks["W2"].get("examples") or []) + hy["fusion_bad"][:5]
            w5 = hy["W5"]
    finally:
        remote.close()
    notes = ["案例在建構時就知道答案：撤銷權限、不存在的 ID、排除它的過濾條件、沒有共同詞項的查詢、精確名次超出 k。"]
    if hybrid:
        notes.append(f"混合檢索：每個通道取前 {HYBRID_WINDOW} 名，分別以 RRF（k={RRF_K:.0f}）與線性融合（lexical 權重 {LINEAR_W}）執行；"
                     "案例為 RETURNED、CUTOFF（融合名次超出 k）、NO_CHANNEL（兩個通道都沒選進候選：lexical 為 ANALYZER 或 WINDOW，dense 為 WINDOW）。"
                     "W2 另外逐筆重建融合分數：RRF 的貢獻必須恰等於 1/(k+名次)；線性融合的正規化分數與貢獻（權重 × min-max 分數）"
                     "和測試工具重算的誤差在 1e-6 以內；融合分數必須等於貢獻之和。")
    if "approx" in (ctx.capabilities or []):
        ann = _judge_ann_miss(ctx, k)
        w1 = checks["W1"]
        w1["by_case"].update(ann["by_case"])
        w1["cases"] += sum(v["total"] for v in ann["by_case"].values())
        w1["wrong_examples"] = (w1.get("wrong_examples") or []) + ann["wrong"][:5]
        miss = ann["by_case"]["ann_miss"]
        miss_ok = miss["total"] > 0 and miss["ok"] / miss["total"] >= ANN_MISS_MIN
        other_ok = ann["by_case"]["ann_returned"]["ok"] == ann["by_case"]["ann_returned"]["total"]
        w1["ann_miss_accuracy"] = miss["ok"] / miss["total"] if miss["total"] else None
        if w1["status"] == "pass" and not (miss_ok and other_ok):
            w1["status"] = "fail"
        if ann["numeric_bad"]:
            checks["W2"]["status"] = "fail"
            checks["W2"]["examples"] = (checks["W2"].get("examples") or []) + ann["numeric_bad"][:5]
        checks["W2"]["checked"] += miss["total"]
        notes.append(f"ANN_MISS：以目標召回 {ANN_TARGET} 的近似查詢對照精確解，精確 top-k 中沒被近似查詢回傳的 chunk 應得到 ANN_MISS，"
                     f"有回傳的應得到 RETURNED；共 {miss['total']} 個 ANN_MISS 案例，門檻 {ANN_MISS_MIN:.0%}。")
        notes.append("目前的引擎沒有稽核角色、非同步 embedding 與重排模型，所以 POLICY、PENDING、FUSION（融合後進重排的範圍）、RERANK 不適用。"
                     if hybrid else
                     "目前的引擎沒有稽核角色、非同步 embedding 與混合檢索，所以 POLICY、PENDING、WINDOW、NO_CHANNEL、FUSION、RERANK 不適用。")
    else:
        notes.append("目前的引擎只有單一通道的精確搜尋、沒有稽核角色，所以 POLICY、PENDING、ANN_MISS、WINDOW、NO_CHANNEL、FUSION、RERANK 不適用。")
    checks["W5"] = w5
    return block(checks, notes=notes)


def _judge_ann_miss(ctx, k: int, n: int = 20_000, dim: int = 32, n_queries: int = 40) -> dict:
    """Chunks the exact answer returns but a low-recall approximate search does not must get
    ANN_MISS with their exact rank; the ones it does return, RETURNED."""
    r = rng(ctx.seed, "at3-ann")
    vectors = normalize(r.standard_normal((n, dim)))   # no cluster structure, so a low target misses
    docs = [Document(f"a{i:06d}", 1, "t0", ["g:p"], {}, [Chunk(0, f"qzkann{i}", vectors[i])]) for i in range(n)]
    oracle = Oracle(dim, {})
    remote = ctx.adapter("AT-3", suffix="ann", dim=dim, attr_schema={})
    tally = {"ann_miss": [0, 0], "ann_returned": [0, 0]}
    wrong, numeric_bad = [], []
    try:
        sess = Session(remote, oracle, ctx.violations, "AT-3")
        sess.bulk_load(docs, {"p": ["g:p"]})
        for qv in normalize(r.standard_normal((n_queries, dim))):
            q = Query("dense", k, principal="p", vector=qv, approx=ANN_TARGET)
            got = {h.chunk_id for h in sess.search(q).hits}
            ids, dists, _ = oracle.dense_topk(qv, k, "p", None)
            for rank, cid in enumerate(ids, 1):
                label, stage = ("ann_returned", "RETURNED") if cid in got else ("ann_miss", "ANN_MISS")
                w = remote.why_not(q, cid)
                ok = w["stage"] == stage
                if ok and stage == "ANN_MISS":
                    detail = w.get("detail") or {}
                    ok = detail.get("exact_rank") == rank or _tied(dists, rank)
                    true = oracle.distance(cid, qv)
                    if detail.get("score") is None or abs(detail["score"] - true) > 1e-6 * max(1.0, true):
                        numeric_bad.append({"chunk_id": cid, "reported": detail.get("score"), "recomputed": true})
                tally[label][0] += ok
                tally[label][1] += 1
                if not ok:
                    wrong.append({"case": label, "chunk_id": cid, "expected": stage, "got": w})
    finally:
        remote.close()
    return {"by_case": {key: {"ok": v[0], "total": v[1]} for key, v in tally.items()}, "wrong": wrong, "numeric_bad": numeric_bad}


def _judge_hybrid(ctx, sess, remote, oracle, corpus, words, k, n_cases: int = 50) -> dict:
    """Hybrid searches: every hit's details rebuild its fused score exactly (W5, W2), and
    WHY NOT names RETURNED, CUTOFF and NO_CHANNEL with each channel's verdict (W1)."""
    r = rng(ctx.seed, "at3-hybrid")
    visible = [d for d in corpus.docs if "g:p" in d.acl]
    W = HYBRID_WINDOW
    tally: dict[str, list[int]] = {}
    wrong, fusion_bad = [], []
    hits_seen = missing_details = fusion_checked = 0

    def expect(label, q, cid, stage, verify=None):
        got = remote.why_not(q, cid)
        ok = got["stage"] == stage and (verify is None or verify(got))
        t = tally.setdefault(label, [0, 0])
        t[0] += ok
        t[1] += 1
        if not ok:
            wrong.append({"case": label, "chunk_id": cid, "expected": stage, "got": got})
        return got

    for i in range(n_cases):
        d = visible[int(r.integers(len(visible)))]
        word = d.chunks[0].text.split()[int(r.integers(len(d.chunks[0].text.split())))]
        qv = corpus.queries[i % len(corpus.queries)]
        q = Query("hybrid", k, principal="p", text=word, vector=qv, window=W, fusion=f"rrf:{RRF_K:.0f}")
        res = sess.search(q)
        lex = sess.search(Query("lexical", W, principal="p", text=word))
        den = sess.search(Query("dense", W, principal="p", vector=qv))
        lex_pos = {h.chunk_id: j + 1 for j, h in enumerate(lex.hits)}
        den_pos = {h.chunk_id: j + 1 for j, h in enumerate(den.hits)}
        lex_norm = _minmax({h.chunk_id: h.score for h in lex.hits})
        den_norm = _minmax({h.chunk_id: -h.score * h.score for h in den.hits})
        # the same query fused linearly (the default): contributions are weight × min-max score
        lin = sess.search(Query("hybrid", k, principal="p", text=word, vector=qv, window=W, fusion=f"linear:{LINEAR_W}"))
        for fusion, result in (("rrf", res), ("linear", lin)):
            last = None
            for h in result.hits:
                hits_seen += 1
                det = h.details
                if not det or not isinstance(det, dict) or (det.get("lexical") is None and det.get("dense") is None):
                    missing_details += 1
                    continue
                fusion_checked += 1
                total = 0.0
                bad = None
                for ch, pos, norm, w in (("lexical", lex_pos, lex_norm, LINEAR_W), ("dense", den_pos, den_norm, 1 - LINEAR_W)):
                    c = det.get(ch)
                    if c is None:
                        continue
                    if pos.get(h.chunk_id) != c["rank"]:
                        bad = f"{ch} rank {c['rank']} but the channel search ranks it {pos.get(h.chunk_id)}"
                    elif fusion == "rrf" and c["contribution"] != 1.0 / (RRF_K + c["rank"]):
                        bad = f"{ch} contribution {c['contribution']!r} != 1/({RRF_K:.0f}+{c['rank']})"
                    elif fusion == "linear" and (abs(c["normalized"] - norm[h.chunk_id]) > 1e-6 or abs(c["contribution"] - w * c["normalized"]) > 1e-6):
                        bad = f"{ch} normalized {c['normalized']!r} (recomputed {norm[h.chunk_id]!r}) or contribution {c['contribution']!r} != {w} × normalized"
                    total += c["contribution"]
                tol = 0.0 if fusion == "rrf" else 1e-6
                if bad is None and (abs(h.score - total) > tol or abs(det.get("fused", -1) - total) > tol):
                    bad = f"fused {h.score!r} != sum of contributions {total!r} ({fusion})"
                if bad is None and last is not None and h.score > last:
                    bad = "fused scores are not non-increasing"
                if bad is not None:
                    fusion_bad.append({"chunk_id": h.chunk_id, "fusion": fusion, "problem": bad, "details": det})
                last = h.score
        if res.hits:
            expect("hybrid_returned", q, res.hits[0].chunk_id, "RETURNED", lambda got: got["detail"]["rank"] == 1 and "details" in got["detail"])
        if lin.hits:
            ql = Query("hybrid", k, principal="p", text=word, vector=qv, window=W, fusion=f"linear:{LINEAR_W}")
            expect("hybrid_returned_linear", ql, lin.hits[0].chunk_id, "RETURNED", lambda got: got["detail"]["rank"] == 1)
        full = sess.search(Query("hybrid", W, principal="p", text=word, vector=qv, window=W, fusion=f"rrf:{RRF_K:.0f}"))
        if len(full.hits) > k:
            pos = k + int(r.integers(len(full.hits) - k))
            cid = full.hits[pos].chunk_id
            expect("hybrid_cutoff", q, cid, "CUTOFF", lambda got, pos=pos: got["detail"]["rank"] == pos + 1 and "details" in got["detail"])
        # a visible chunk holding no query term and outside the dense window: no channel has it
        in_den = set(den_pos)
        candidates = [e for e in visible if word not in e.chunks[0].text.split() and e.chunk_id(0) not in in_den]
        if candidates:
            e = candidates[int(r.integers(len(candidates)))]

            # a word of letters only analyzes to itself, so a chunk without it shares no term;
            # a word with digits also yields its parts, which another word of the chunk may share
            lexical_stages = ("ANALYZER",) if word.isalpha() else ("ANALYZER", "WINDOW")

            def no_channel_ok(got, lexical_stages=lexical_stages):
                ch = got.get("detail", {}).get("channels", {})
                return ch.get("lexical", {}).get("stage") in lexical_stages and ch.get("dense", {}).get("stage") == "WINDOW"

            expect("no_channel", q, e.chunk_id(0), "NO_CHANNEL", no_channel_ok)
    # a chunk that holds the word but ranks beyond the lexical window, and is outside the dense window
    for i in range(n_cases):
        word = words[int(r.integers(200))]
        full_lex = sess.search(Query("lexical", 5000, principal="p", text=word))
        if len(full_lex.hits) <= W + 1:
            continue
        qv = corpus.queries[i % len(corpus.queries)]
        den = sess.search(Query("dense", W, principal="p", vector=qv))
        in_den = {h.chunk_id for h in den.hits}
        outside = [(j + 1, h.chunk_id) for j, h in enumerate(full_lex.hits) if j >= W and h.chunk_id not in in_den]
        if not outside:
            continue
        rank, cid = outside[int(r.integers(len(outside)))]
        q = Query("hybrid", k, principal="p", text=word, vector=qv, window=W, fusion=f"rrf:{RRF_K:.0f}")

        def window_ok(got, rank=rank):
            ch = got.get("detail", {}).get("channels", {})
            lx, dn = ch.get("lexical", {}), ch.get("dense", {})
            return lx.get("stage") == "WINDOW" and (lx.get("rank") == rank or _tied([h.score for h in full_lex.hits], rank)) and dn.get("stage") == "WINDOW"

        expect("lexical_window", q, cid, "NO_CHANNEL", window_ok)
    w5 = check("pass" if hits_seen and not missing_details and not fusion_bad else "fail", hits=hits_seen, missing_details=missing_details,
               fusion_mismatches=len(fusion_bad), examples=fusion_bad[:5])
    return {"by_case": {key: {"ok": v[0], "total": v[1]} for key, v in tally.items()}, "wrong": wrong, "fusion_checked": fusion_checked,
            "fusion_bad": fusion_bad, "W5": w5}


def _tied(dists, rank: int, tol: float = 1e-6) -> bool:
    i = rank - 1
    return any(0 <= j < len(dists) and abs(dists[j] - dists[i]) < tol for j in (i - 1, i + 1))


def _judge_why_not(ctx, sess, remote, oracle, corpus, words, k, n_cases: int = 50) -> dict:
    r = rng(ctx.seed, "at3-cases")
    visible = [d for d in corpus.docs if "g:p" in d.acl]
    hidden = [d for d in corpus.docs if "g:p" not in d.acl]
    pick = lambda docs: docs[int(r.integers(len(docs)))]
    tally: dict[str, list[int]] = {}
    wrong, numeric_bad, asked = [], [], []
    leaks = 0

    def expect(label, q, cid, stage, verify=None):
        got = remote.why_not(q, cid)
        asked.append((q, cid))
        ok = got["stage"] == stage and (verify is None or verify(got))
        t = tally.setdefault(label, [0, 0])
        t[0] += ok
        t[1] += 1
        if not ok:
            wrong.append({"case": label, "chunk_id": cid, "expected": stage, "got": got})
        return got

    for i in range(n_cases):
        d = pick(hidden)
        q = Query("dense", k, principal="p", vector=d.chunks[0].vector)
        a = expect("acl", q, d.chunk_id(0), "NOT_VISIBLE")
        b = expect("missing", q, f"zz{i:05d}#1#0", "NOT_VISIBLE")
        leaks += json.dumps(a, sort_keys=True) != json.dumps(b, sort_keys=True)
    for _ in range(n_cases):
        d = pick(visible)
        q = Query("dense", k, principal="p", vector=d.chunks[0].vector, filters=["lt", "r_b", d.attrs["r_b"]])
        expect("filter", q, d.chunk_id(0), "FILTER", lambda got: "r_b" in json.dumps(got.get("detail"), ensure_ascii=False))
    for _ in range(n_cases):
        d = pick(visible)
        mine = set(d.chunks[0].text.split())
        word = next(w for w in words[int(r.integers(len(words))):] + words if w not in mine)
        expect("analyzer", Query("lexical", k, principal="p", text=word), d.chunk_id(0), "ANALYZER")
    for j in range(n_cases):
        qv = corpus.queries[j % len(corpus.queries)]
        ids, dists, _ = oracle.dense_topk(qv, k + 20, "p", None)
        rank = k + 1 + int(r.integers(20))
        cid = ids[rank - 1]
        q = Query("dense", k, principal="p", vector=qv)

        def cutoff_ok(got, rank=rank, cid=cid, qv=qv, dists=dists):
            true = oracle.distance(cid, qv)
            if abs(got["detail"]["score"] - true) > 1e-6 * max(1.0, true):
                numeric_bad.append({"chunk_id": cid, "reported": got["detail"]["score"], "recomputed": true})
            return got["detail"]["rank"] == rank or _tied(dists, rank)

        expect("dense_cutoff", q, cid, "CUTOFF", cutoff_ok)
        expect("returned", q, ids[0], "RETURNED", lambda got: got["detail"]["rank"] == 1)
    for _ in range(n_cases):
        w = words[20 + int(r.integers(200))]
        q = Query("lexical", k, principal="p", text=w)
        top = {h.chunk_id for h in sess.search(q).hits}
        outside = sorted(oracle.lexical_expected([w], "p") - top)
        if outside:
            expect("lexical_cutoff", q, outside[int(r.integers(len(outside)))], "CUTOFF", lambda got: got["detail"]["rank"] > k)
    repeats = [asked[int(r.integers(len(asked)))] for _ in range(30)]
    unstable = sum(json.dumps(remote.why_not(q, c)) != json.dumps(remote.why_not(q, c)) for q, c in repeats)

    total = sum(t[1] for t in tally.values())
    return {
        "W1": check("pass" if not wrong else "fail", cases=total, by_case={k_: {"ok": v[0], "total": v[1]} for k_, v in tally.items()},
                    wrong_examples=wrong[:5]),
        "W2": check("pass" if not numeric_bad else "fail", checked=tally.get("dense_cutoff", [0, 0])[1], examples=numeric_bad[:5]),
        "W3": check("pass" if unstable == 0 else "fail", repeats=len(repeats), differing=unstable),
        "W4": check("pass" if leaks == 0 else "fail", pairs=n_cases, differing=leaks),
    }


def run_at4(ctx) -> dict:
    checks = {g: check("not_run", reason="換代情境（應用層雙寫與切換）尚未實作") for g in ("G1", "G2", "G3", "G4", "G5")}
    checks["G6"] = check("unsupported", reason="向量沒有記錄產生它的模型，同維度換模型時無從拒絕" + BY_INTERFACE)
    checks["G7"] = check("unsupported", reason="沒有重新 embedding 的進度狀態" + BY_INTERFACE)
    return block(checks)


def run_at5(ctx) -> dict:
    ctx.ensure_info()
    checks = {
        "E1": check("unsupported", reason="沒有 qrels／評測資料表與載入指令" + BY_INTERFACE),
        "E2": check("not_run", reason="需要 qsql-zhtw-eval 評測集"),
        "E3": check("unsupported", reason="沒有 AS OF 快照查詢" + BY_INTERFACE),
        "E4": check("not_run", reason="以 `qsql-at eval-compare` 在評測集上執行（逐查詢差異、成對 bootstrap 信賴區間、符號翻轉檢定）；不在驗收套件內"),
        "E5": check("not_run", reason="以 `qsql-at eval --fit` 在 dev 分割擬合融合設定檔、`--profile` 於 test 分割報告，`set_fusion_profile` 一次套用或回退；不在驗收套件內"
                    if "fusion_profile" in (ctx.capabilities or []) else "沒有從 qrels 擬合融合權重的功能" + BY_INTERFACE),
        "E6": check("unsupported", reason="沒有 ANN 召回自我稽核" + BY_INTERFACE),
        "E7": check("unsupported", reason="沒有檢索查詢日誌的治理功能" + BY_INTERFACE),
    }
    return block(checks)


def run_at7(ctx) -> dict:
    ctx.ensure_info()
    caps = set(ctx.capabilities or [])
    if {"embedded", "server"} <= caps:
        p1 = check("not_run", reason="同檔多模式的摘要比對尚未實作")
    else:
        only = "嵌入式" if "embedded" in caps else "伺服器"
        p1 = check("unsupported", reason=f"只有{only}模式，同一個檔案無法在另一種模式開啟" + BY_INTERFACE)
    checks = {
        "P1": p1,
        "P2": check("not_run", reason="功能對等清單尚未建立"),
        "P3": check("not_run", reason="格式升級測試尚未實作"),
        "P4": check("not_run", reason="線上重建測試尚未實作"),
        "P5": run_p5(ctx),
        "P6": check("unsupported", reason="不內建 embedding 執行環境，模型由應用程式負責" + BY_INTERFACE),
    }
    return block(checks)
