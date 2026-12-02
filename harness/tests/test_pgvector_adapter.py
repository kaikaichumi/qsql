"""Integration tests for the pgvector adapter; skipped unless the private cluster is running."""

import os
import uuid

import numpy as np
import psycopg
import pytest

from qsql_at.adapters.pgvector import DEFAULT_DSN, PgvectorAdapter
from qsql_at.corpus import normalize
from qsql_at.remote import RemoteAdapter
from qsql_at.types import Chunk, Document, Query

DSN = os.environ.get("QSQL_AT_PG_DSN", DEFAULT_DSN)


def _pg_up() -> bool:
    try:
        psycopg.connect(DSN, connect_timeout=2).close()
        return True
    except psycopg.OperationalError:
        return False


pytestmark = pytest.mark.skipif(not _pg_up(), reason="private PostgreSQL cluster is not running")


def _config(**extra):
    return {"dsn": DSN, "database": f"qsqlat_test_{uuid.uuid4().hex[:8]}", "dim": 4, "attr_schema": {"n": "int"}, **extra}


def _docs():
    vecs = normalize(np.eye(4) + 0.01)
    return vecs, [Document(f"d{i}", 1, "t0", [f"g{i % 2}"], {"n": i}, [Chunk(0, f"alpha qzkd{i}", vecs[i])]) for i in range(4)]


@pytest.mark.parametrize("bulk", [True, False])
def test_writes_acl_filters_and_scan(bulk):
    a = PgvectorAdapter()
    a.setup(_config())
    try:
        vecs, docs = _docs()
        if bulk:
            a.load_begin()
        a.begin()
        a.put_documents(docs)
        a.set_membership("p", ["g0"])
        a.commit()
        a.load_end()
        assert a.search(Query("dense", 10, vector=vecs[1])).hits[0].doc_id == "d1"
        assert {h.doc_id for h in a.search(Query("dense", 10, principal="p", vector=vecs[1])).hits} == {"d0", "d2"}
        assert {h.doc_id for h in a.search(Query("lexical", 10, text="alpha", filters=["ge", "n", 2])).hits} == {"d2", "d3"}
        assert a.search(Query("lexical", 10, principal="p", text="qzkd1")).hits == []
        a.begin()
        a.put_document(Document("d1", 2, "t0", ["g0"], {"n": 1}, [Chunk(0, "beta qzkd1v2", vecs[1]), Chunk(1, "gamma", vecs[2])]))
        a.delete_document("d3")
        a.revoke("d0", "g0")
        a.commit()
        assert {row[0] for row in a.scan("base")} == {"d0#1#0", "d1#2#0", "d1#2#1", "d2#1#0"}
        assert ("d0", "g0") not in set(a.scan("acl"))
        assert {h.doc_id for h in a.search(Query("lexical", 10, principal="p", text="alpha qzkd1v2")).hits} == {"d1", "d2"}
        a.probe_analyzer("simple")
        with pytest.raises(psycopg.Error):
            a.probe_analyzer("qsql_no_such_analyzer")
        assert a.search(Query("dense", 1, vector=vecs[0], explain=True)).strategy
    finally:
        a.teardown()


def test_kill_restart_keeps_committed_and_drops_open_transaction(tmp_path):
    remote = RemoteAdapter("pgvector", tmp_path / "driver.log")
    remote.setup(_config(attr_schema={}))
    v = normalize(np.ones((1, 4)))[0]
    remote.load_begin()
    remote.load_end()
    remote.begin()
    remote.put_documents([Document("a", 1, "t", ["g"], {}, [Chunk(0, "qzkone", v)])])
    remote.commit()
    remote.begin()
    remote.put_documents([Document("b", 1, "t", ["g"], {}, [Chunk(0, "qzktwo", v)])])
    remote.kill()
    remote.restart()
    assert {row[0] for row in remote.scan("base")} == {"a#1#0"}
    remote.close()
