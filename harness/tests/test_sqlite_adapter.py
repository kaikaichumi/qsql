import sqlite3

import numpy as np
import pytest

from qsql_at.adapters.sqlite_vec import SqliteVecAdapter
from qsql_at.corpus import normalize
from qsql_at.remote import RemoteAdapter
from qsql_at.types import Chunk, Document, Query, Unsupported


def _adapter(tmp_path):
    a = SqliteVecAdapter()
    a.setup({"path": str(tmp_path / "db.sqlite"), "dim": 4, "attr_schema": {"n": "int"}})
    return a


def test_acl_filters_and_scan(tmp_path):
    a = _adapter(tmp_path)
    vecs = normalize(np.eye(4) + 0.01)
    docs = [Document(f"d{i}", 1, "t0", [f"g{i % 2}"], {"n": i}, [Chunk(0, f"alpha w{i}", vecs[i])]) for i in range(4)]
    a.begin()
    a.put_documents(docs)
    a.set_membership("p", ["g0"])
    a.commit()
    res = a.search(Query("dense", 10, vector=vecs[1]))
    assert res.hits[0].doc_id == "d1" and len(res.hits) == 4
    assert {h.doc_id for h in a.search(Query("dense", 10, principal="p", vector=vecs[1])).hits} == {"d0", "d2"}
    assert {h.doc_id for h in a.search(Query("lexical", 10, text="alpha", filters=["ge", "n", 2])).hits} == {"d2", "d3"}
    assert {row[0] for row in a.scan("base")} == {d.chunk_id(0) for d in docs}
    assert {row[0] for row in a.scan("lexical")} == {row[0] for row in a.scan("dense")} == {d.chunk_id(0) for d in docs}
    a.teardown()


def test_reader_never_sees_uncommitted_or_rolled_back(tmp_path):
    a = _adapter(tmp_path)
    v = normalize(np.ones((1, 4)))[0]
    a.begin()
    a.put_document(Document("d", 1, "t0", ["g"], {"n": 1}, [Chunk(0, "qzkcanary", v)]))
    assert a.search(Query("lexical", 5, text="qzkcanary")).hits == []
    a.rollback()
    assert a.search(Query("lexical", 5, text="qzkcanary")).hits == []
    a.teardown()


def test_update_replaces_every_old_chunk(tmp_path):
    a = _adapter(tmp_path)
    vecs = normalize(np.random.default_rng(0).standard_normal((4, 4)))
    old = Document("d", 1, "t0", ["g"], {"n": 1}, [Chunk(i, f"qzkold{i}", vecs[i]) for i in range(3)])
    new = Document("d", 2, "t0", ["g"], {"n": 1}, [Chunk(0, "qzknew0", vecs[3])])
    for doc in (old, new):
        a.begin()
        a.put_document(doc)
        a.commit()
    assert {row[0] for row in a.scan("base")} == {"d#2#0"}
    assert a.search(Query("lexical", 5, text="qzkold2")).hits == []
    assert len(a.search(Query("dense", 5, vector=vecs[0])).hits) == 1
    a.teardown()


def test_unknown_analyzer_is_an_error(tmp_path):
    a = _adapter(tmp_path)
    with pytest.raises(sqlite3.OperationalError):
        a.probe_analyzer("nosuch")
    a.teardown()


def test_kill_restart_keeps_committed_and_drops_open_transaction(tmp_path):
    remote = RemoteAdapter("sqlite-vec", tmp_path / "driver.log")
    remote.setup({"path": str(tmp_path / "db.sqlite"), "dim": 4, "attr_schema": {}})
    v = normalize(np.ones((1, 4)))[0]
    remote.begin()
    remote.put_documents([Document("a", 1, "t", ["g"], {}, [Chunk(0, "qzkone", v)])])
    remote.commit()
    remote.begin()
    remote.put_documents([Document("b", 1, "t", ["g"], {}, [Chunk(0, "qzktwo", v)])])
    remote.kill()
    remote.restart()
    assert {row[0] for row in remote.scan("base")} == {"a#1#0"}
    with pytest.raises(Unsupported):
        remote.why_not(Query("dense", 1, vector=v), "a#1#0")
    remote.close()
