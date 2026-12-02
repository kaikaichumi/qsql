import sqlite3

import numpy as np
import pytest

from qsql_at import filters as flt
from qsql_at.corpus import build_flat_corpus, canary, normalize
from qsql_at.metrics import dense_eval
from qsql_at.oracle import Oracle
from qsql_at.types import Chunk, Document, Hit, SearchResult


def test_filter_sql_and_numpy_agree():
    r = np.random.default_rng(0)
    n = 500
    cols = {
        "a": r.integers(0, 100, n),
        "b": r.integers(0, 10, n),
        "cat": np.array([f"c{i}" for i in r.integers(0, 5, n)], dtype=object),
    }
    con = sqlite3.connect(":memory:")
    con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, cat TEXT)")
    con.executemany("INSERT INTO t VALUES (?, ?, ?, ?)", [(i, int(cols["a"][i]), int(cols["b"][i]), cols["cat"][i]) for i in range(n)])
    cases = [
        ["lt", "a", 30],
        ["and", ["ge", "a", 10], ["lt", "b", 5]],
        ["or", ["eq", "cat", "c1"], ["in", "b", [1, 2]]],
        ["not", ["ne", "cat", "c2"]],
        ["in", "cat", []],
        ["le", "a", 0],
    ]
    for f in cases:
        sql, params = flt.to_sql(f, lambda c: c, "?")
        got = {row[0] for row in con.execute(f"SELECT id FROM t WHERE {sql}", params)}
        assert got == set(np.flatnonzero(flt.evaluate(f, cols)).tolist()), f


def test_filter_rejects_bad_field_names():
    with pytest.raises(ValueError):
        flt.to_sql(["eq", "a; DROP TABLE t", 1], lambda c: c, "?")


def _doc(oracle, doc_id, n_chunks=2, acl=("g",), seed=0):
    vecs = normalize(np.random.default_rng(seed).standard_normal((n_chunks, 4)))
    version = oracle.new_version(doc_id)
    return Document(doc_id, version, "t0", list(acl), {}, [Chunk(i, f"w{i} text", vecs[i]) for i in range(n_chunks)])


def test_oracle_classifies_every_fate():
    o = Oracle(4, {})
    a1 = _doc(o, "a")
    o.begin()
    o.stage(("put", a1))
    assert o.classify(Hit(a1.chunk_id(0), "a", 1)) == "PHANTOM"          # not committed yet
    o.commit()
    assert o.classify(Hit(a1.chunk_id(0), "a", 1)) is None
    a2 = _doc(o, "a", n_chunks=1, seed=1)
    o.begin()
    o.stage(("put", a2))
    o.commit()
    assert o.classify(Hit(a1.chunk_id(1), "a", 1)) == "STALE_VERSION"
    o.begin()
    o.stage(("delete", "a"))
    o.commit()
    assert o.classify(Hit(a2.chunk_id(0), "a", 2)) == "STALE_DELETED"
    b = _doc(o, "b")
    o.begin()
    o.stage(("put", b))
    o.rollback()
    assert o.classify(Hit(b.chunk_id(0), "b", 1)) == "PHANTOM"
    assert o.classify(Hit("nope", "x", 1)) == "ORPHAN"
    assert o.classify(Hit(a1.chunk_id(0), "a", 2)) == "ORPHAN"           # claims the wrong version


def test_oracle_acl_and_revocation():
    o = Oracle(4, {})
    d = _doc(o, "a", acl=("g1",))
    o.begin()
    o.stage(("put", d))
    o.stage(("members", "p", ["g1"]))
    o.stage(("members", "q", ["g2"]))
    o.commit()
    hit = Hit(d.chunk_id(0), "a", 1)
    assert o.classify(hit, principal="p") is None
    assert o.classify(hit, principal="q") == "LEAK"
    o.begin()
    o.stage(("revoke", "a", "g1"))
    o.commit()
    assert o.classify(hit, principal="p") == "LEAK"


def test_oracle_dense_topk_matches_brute_force():
    corpus = build_flat_corpus(1, 2000, 16, n_queries=5)
    o = Oracle(16, corpus.attr_schema)
    o.begin()
    for d in corpus.docs:
        o.stage(("put", d))
    o.commit()
    vecs = np.stack([d.chunks[0].vector for d in corpus.docs]).astype(np.float64)
    allowed = np.array([d.attrs["r_anti"] < 300 for d in corpus.docs])
    for q in corpus.queries:
        ids, _, n = o.dense_topk(q, 10, None, ["lt", "r_anti", 300])
        dist = np.linalg.norm(vecs - q, axis=1)
        dist[~allowed] = np.inf
        assert n == 300
        assert ids == [corpus.docs[i].chunk_id(0) for i in np.argsort(dist)[:10]]


def test_oracle_outcome_if_committed():
    o = Oracle(4, {})
    a, b = _doc(o, "a"), _doc(o, "b")
    o.begin()
    o.stage(("put", a))
    o.stage(("put", b))
    o.commit()
    a2 = _doc(o, "a", n_chunks=1, seed=3)
    o.begin()
    o.stage(("put", a2))
    o.stage(("delete", "b"))
    o.stage(("grant", "a", "g9"))
    chunks, acl = o.outcome_if_committed()
    assert chunks == set(a2.chunk_ids())
    assert acl == {("a", "g"), ("a", "g9")}
    o.commit()
    assert (o.live_chunk_ids(), o.acl_pairs()) == (chunks, acl)


def test_flat_corpus_has_exact_selectivities_and_unique_canaries():
    corpus = build_flat_corpus(7, 10_000, 8, n_queries=4)
    for mode in ("random", "correlated", "anti"):
        assert sum(d.attrs[f"r_{mode}"] < 100 for d in corpus.docs) == 100
    assert sum(d.attrs["cat"] == "s0.01" for d in corpus.docs) == 100
    canaries = {canary(d.chunk_id(0)) for d in corpus.docs}
    assert len(canaries) == len(corpus.docs)
    again = build_flat_corpus(7, 10_000, 8, n_queries=4)
    assert again.docs[123].chunks[0].text == corpus.docs[123].chunks[0].text


def test_dense_eval_tolerates_ties_and_counts_shortfall():
    dist = {"x": 0.5, "y": 0.7000001, "z": 0.7}.get
    e = dense_eval(SearchResult([Hit("x", "x", 1), Hit("y", "y", 1)]), np.array([0.5, 0.7]), 3, 2, dist)
    assert e["recall"] == 1.0 and e["exact"] and not e["shortfall"]
    e = dense_eval(SearchResult([Hit("x", "x", 1)]), np.array([0.5, 0.7]), 3, 2, dist)
    assert e["shortfall"] and e["recall"] == 0.5 and not e["exact"]
