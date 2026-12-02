"""The Qsql adapter, in process and through the driver; skipped unless the qsql wheel is installed."""

import json
import time

import numpy as np
import pytest

qsql = pytest.importorskip("qsql")

from qsql_at.adapters.qsql_engine import QsqlAdapter  # noqa: E402
from qsql_at.corpus import ClusterSpace, normalize  # noqa: E402
from qsql_at.remote import RemoteAdapter  # noqa: E402
from qsql_at.types import Chunk, Document, Query  # noqa: E402


def test_acl_filters_why_not_and_scan(tmp_path):
    a = QsqlAdapter()
    a.setup({"path": str(tmp_path / "db"), "dim": 4, "attr_schema": {"n": "int"}})
    vecs = normalize(np.eye(4) + 0.01)
    docs = [Document(f"d{i}", 1, "t0", [f"g{i % 2}"], {"n": i}, [Chunk(0, f"這套軟體 qzkd{i}", vecs[i])]) for i in range(4)]
    a.begin()
    a.put_documents(docs)
    a.set_membership("p", ["g0"])
    a.commit()
    assert {h.doc_id for h in a.search(Query("dense", 10, principal="p", vector=vecs[1])).hits} == {"d0", "d2"}
    assert {h.doc_id for h in a.search(Query("lexical", 10, text="软件", filters=["ge", "n", 2])).hits} == {"d2", "d3"}
    hidden = a.why_not(Query("dense", 10, principal="p", vector=vecs[1]), "d1#1#0")
    missing = a.why_not(Query("dense", 10, principal="p", vector=vecs[1]), "nope#1#0")
    assert hidden == missing and hidden["stage"] == "NOT_VISIBLE"
    assert {row[0] for row in a.scan("base")} == {row[0] for row in a.scan("lexical")} == {d.chunk_id(0) for d in docs}
    with pytest.raises(ValueError):
        a.probe_analyzer("qsql_no_such_analyzer")


def test_hybrid_returns_details_and_why_not_stages(tmp_path):
    a = QsqlAdapter()
    a.setup({"path": str(tmp_path / "db"), "dim": 4, "attr_schema": {}})
    vecs = normalize(np.eye(4) + 0.01)
    texts = ["颱風假 停班停課", "所得稅 申報", "股票 收盤", "顯示卡 測試"]
    a.begin()
    a.put_documents([Document(f"d{i}", 1, "t0", ["g"], {}, [Chunk(0, texts[i], vecs[i])]) for i in range(4)])
    a.set_membership("p", ["g"])
    a.commit()
    q = Query("hybrid", 2, principal="p", text="颱風", vector=vecs[1], window=3)
    res = a.search(q)
    assert res.method == "hybrid" and res.plan["window"] == 3 and res.plan["lexical"]["method"] == "bm25"
    assert len(res.hits) == 2 and all(h.details for h in res.hits)
    for h in res.hits:
        d = h.details
        total = sum(d[ch]["contribution"] for ch in ("lexical", "dense") if d.get(ch))
        assert h.score == total == d["fused"]
    assert {h.doc_id for h in res.hits} == {"d0", "d1"}
    assert a.why_not(q, res.hits[0].chunk_id)["stage"] == "RETURNED"
    # d2 holds no query term and is the farthest from the vector but one: outside a window of 3?
    far = a.why_not(Query("hybrid", 1, principal="p", text="颱風", vector=vecs[1], window=1), "d2#1#0")
    assert far["stage"] == "NO_CHANNEL" and far["detail"]["channels"]["lexical"]["stage"] == "ANALYZER"
    assert far["detail"]["channels"]["dense"]["stage"] == "WINDOW"
    cut = a.why_not(Query("hybrid", 1, principal="p", text="颱風", vector=vecs[1], window=3), res.hits[1].chunk_id)
    assert cut["stage"] == "CUTOFF" and cut["detail"]["rank"] == 2
    # linear is the default; calibrated needs a profile, which persists
    assert res.hits[0].details["fusion"] == "linear" and res.hits[0].details["lexical_weight"] == 0.5
    rr = a.search(Query("hybrid", 2, principal="p", text="颱風", vector=vecs[1], window=3, fusion="rrf"))
    assert rr.hits[0].details["fusion"] == "rrf" and "lexical_weight" not in rr.hits[0].details
    with pytest.raises(ValueError):
        a.search(Query("hybrid", 2, principal="p", text="颱風", vector=vecs[1], fusion="calibrated"))
    a.set_fusion_profile(json.dumps({"version": 1, "bias": -0.2, "slope": -5.0, "pivot": 0.7}))
    cal = a.search(Query("hybrid", 2, principal="p", text="颱風", vector=vecs[1], fusion="calibrated"))
    assert cal.hits[0].details["fusion"] == "calibrated" and 0 < cal.plan["lexical_weight"] < 1
    assert json.loads(a.fusion_profile())["version"] == 1
    a.set_fusion_profile(None)
    assert a.fusion_profile() is None
    lex = a.search(Query("lexical", 2, text="颱風 停課"))
    assert lex.plan["query_terms"] == 6 and lex.plan["matched_terms"] == 6 and lex.plan["score_bound"] > 0


def test_kill_restart_keeps_committed_and_drops_open_transaction(tmp_path):
    remote = RemoteAdapter("qsql", tmp_path / "driver.log")
    remote.setup({"path": str(tmp_path / "db"), "dim": 4, "attr_schema": {}})
    v = normalize(np.ones((1, 4)))[0]
    remote.begin()
    remote.put_documents([Document("a", 1, "t", ["g"], {}, [Chunk(0, "qzkone", v)])])
    remote.commit()
    remote.begin()
    remote.put_documents([Document("b", 1, "t", ["g"], {}, [Chunk(0, "qzktwo", v)])])
    remote.kill()
    remote.restart()
    assert {row[0] for row in remote.scan("base")} == {"a#1#0"}
    assert remote.search(Query("lexical", 5, text="qzkone")).hits[0].chunk_id == "a#1#0"
    remote.close()


def test_approximate_path_reports_method_and_estimate(tmp_path):
    a = QsqlAdapter()
    # clustered and large enough that the index beats an exact scan even at the default
    # stopping scale (on unstructured vectors the cost model rightly answers exactly)
    n, dim = 30_000, 64
    a.setup({"path": str(tmp_path / "db"), "dim": dim, "attr_schema": {}})
    r = np.random.default_rng(7)
    space = ClusterSpace(dim, 150, 7)
    vecs = space.sample(r.integers(0, 150, n), r, 0.8)
    a.begin()
    a.put_documents([Document(f"d{i}", 1, "t0", ["g"], {}, [Chunk(0, f"qzk{i}", vecs[i])]) for i in range(n)])
    a.set_membership("p", ["g"])
    a.commit()
    q = Query("dense", 10, principal="p", vector=vecs[3], approx=0.95, explain=True)
    # measure before approximating: the first searches are answered exactly while background
    # searches measure how far this kind must scan
    first = a.search(q)
    assert first.method == "exact" and "not been measured" in first.strategy
    for i in range(40):
        a.search(Query("dense", 10, principal="p", vector=vecs[100 + i], approx=0.95))
    deadline = time.time() + 20
    while json.loads(a.db.status_json())["ann"]["calibration_samples"] < 8 and time.time() < deadline:
        time.sleep(0.05)
    res = a.search(q)
    assert res.method == "ann" and 0 < res.estimated_recall <= 1 and "IVF-RaBitQ" in res.strategy
    assert res.hits[0].chunk_id == "d3#1#0"
    assert a.why_not(q, "d3#1#0")["stage"] == "RETURNED"
    exact = a.search(Query("dense", 10, principal="p", vector=vecs[3]))
    assert exact.method == "exact" and exact.estimated_recall == 1.0
    a.db.check()


def test_memory_budget_reopen_checkpoint_text_and_powercut(tmp_path):
    a = QsqlAdapter()
    a.setup({"path": str(tmp_path / "db"), "dim": 4, "attr_schema": {}, "memory_budget": 8 << 20, "checkpoint_bytes": 64 << 10})
    vecs = normalize(np.eye(4) + 0.01)
    docs = [Document(f"d{i}", 1, "t0", ["g"], {}, [Chunk(0, f"第 {i} 份 文件 qzk{i}", vecs[i % 4])]) for i in range(300)]
    a.begin()
    a.put_documents(docs)
    a.set_membership("p", ["g"])
    a.commit()
    a.checkpoint()
    status = json.loads(a.db.status_json())
    assert status["storage"]["memory_budget"] == 8 << 20 and status["storage"]["checkpoints"] >= 2
    assert a.db.chunk_text("d7#1#0") == "第 7 份 文件 qzk7"
    before = {h.chunk_id for h in a.search(Query("hybrid", 5, principal="p", text="文件 qzk7", vector=vecs[3])).hits}
    a.teardown()
    a.open({"path": str(tmp_path / "db"), "dim": 4, "attr_schema": {}, "memory_budget": 8 << 20})
    after = {h.chunk_id for h in a.search(Query("hybrid", 5, principal="p", text="文件 qzk7", vector=vecs[3])).hits}
    assert before == after
    assert [h.chunk_id for h in a.search(Query("lexical", 1, principal="p", text="qzk7")).hits] == ["d7#1#0"]
    assert {row[0] for row in a.scan("base")} == {d.chunk_id(0) for d in docs}
    assert "powercut_sim" in a.capabilities() and "memory_budget" in a.capabilities()
    r = a.powercut_simulation(seed=5, rounds=2, crashes=4)
    assert r["crash_points"] == 8 and r["violations"] == []
