"""Adapter interface (spec §4.4) and the registry of systems under test.

An adapter turns the harness's portable operations into one system's API. Capabilities the
system lacks raise Unsupported, which the report lists instead of skipping.
"""

from __future__ import annotations

import importlib
import time

from .types import Document, Query, SearchResult, Unsupported

# system name -> (module, class, preset config)
SYSTEMS = {
    "qsql": ("qsql_at.adapters.qsql_engine", "QsqlAdapter", {}),
    "qsql-http": ("qsql_at.adapters.qsql_http", "QsqlHttpAdapter", {}),
    "qsql-table": ("qsql_at.adapters.qsql_table", "QsqlTableAdapter", {}),
    "sqlite-vec": ("qsql_at.adapters.sqlite_vec", "SqliteVecAdapter", {}),
    "pgvector": ("qsql_at.adapters.pgvector", "PgvectorAdapter", {"iterative_scan": "off"}),
    "pgvector-iter": ("qsql_at.adapters.pgvector", "PgvectorAdapter", {"iterative_scan": "relaxed_order"}),
}


def create(system: str) -> "Adapter":
    module, cls, preset = SYSTEMS[system]
    return getattr(importlib.import_module(module), cls)(**preset)


class Adapter:
    name = "base"
    adapter_version = "0.1.0"

    def __init__(self, **preset):
        self.preset = preset
        self.cfg: dict = {}

    # ---- lifecycle ----
    def setup(self, config: dict) -> None:
        """Create a fresh, empty store."""
        raise NotImplementedError

    def open(self, config: dict) -> None:
        """Reopen an existing store, e.g. after kill -9."""
        raise Unsupported("reopen")

    def teardown(self) -> None:
        pass

    def info(self) -> dict:
        return {"system": self.name}

    def capabilities(self) -> list[str]:
        return []

    def analyzer_variants(self) -> list[str]:
        """Lexical analyzers to compare in AT-6; the first one is the default."""
        return []

    # ---- writes ----
    def load_begin(self) -> None:
        pass

    def load_end(self) -> None:
        pass

    def begin(self) -> None:
        raise NotImplementedError

    def commit(self) -> dict:
        raise NotImplementedError

    def rollback(self) -> None:
        raise NotImplementedError

    def put_document(self, doc: Document) -> None:
        raise NotImplementedError

    def put_documents(self, docs: list[Document]) -> None:
        for d in docs:
            self.put_document(d)

    def delete_document(self, doc_id: str) -> None:
        raise NotImplementedError

    def grant(self, doc_id: str, group: str) -> None:
        raise Unsupported("document ACL")

    def revoke(self, doc_id: str, group: str) -> None:
        raise Unsupported("document ACL")

    def set_membership(self, principal: str, groups: list[str]) -> None:
        raise Unsupported("principals")

    # ---- reads ----
    def search(self, q: Query) -> SearchResult:
        raise NotImplementedError

    def search_batch(self, queries: list[Query]) -> list[SearchResult]:
        out = []
        for q in queries:
            t0 = time.perf_counter()
            r = self.search(q)
            if not r.elapsed_ms:
                r.elapsed_ms = (time.perf_counter() - t0) * 1000
            out.append(r)
        return out

    def scan(self, channel: str) -> list[tuple]:
        """Everything stored in one channel: (chunk_id, doc_id, version) rows, or (doc_id, group) for "acl"."""
        raise Unsupported("scan")

    def why_not(self, q: Query, chunk_id: str) -> dict:
        raise Unsupported("WHY NOT")

    def explain(self, q: Query) -> dict:
        raise Unsupported("EXPLAIN RETRIEVE")

    def retrieval_status(self) -> dict:
        """{"model", "states": {chunk_id: "pending" | "failed" | "current"}, "counts"} (spec AT-1 P4)."""
        raise Unsupported("retrieval status (embedding state per chunk)")

    def embed_pending(self) -> dict:
        """Let an asynchronous derivation catch up now (spec AT-1 async mode)."""
        raise Unsupported("asynchronous derivation")

    # ---- scenarios that bring their own tables and talk SQL (spec AT-4) ----
    def lab_sql(self, statements: list) -> list:
        """Run [sql, params] pairs in order; per statement {"rows", "csn", "ms"} or, for the
        first that fails (the rest is not run), {"error"}."""
        raise Unsupported("SQL scenarios")

    def lab_model(self, name: str, dim: int, delay_ms: float = 0.0) -> None:
        """Register the embedding model `name`: acceptance.at4.model_vector, after a pause."""
        raise Unsupported("registered embedding models")

    def embed_step(self) -> dict:
        """One step of the background work (filling a generation, embedding)."""
        raise Unsupported("stepping the background work")

    def generations(self, index: str) -> list:
        """The generations of a retrieval index, the one that answers first."""
        raise Unsupported("generations of a retrieval index")

    def analyzer_warnings(self) -> dict:
        raise Unsupported("analyzer warnings")

    def set_fusion_profile(self, profile_json: str | None) -> None:
        """Install (or with None remove) the fusion profile calibrated fusion uses (spec AT-5 E5)."""
        raise Unsupported("fusion profile")

    def fusion_profile(self) -> str | None:
        raise Unsupported("fusion profile")

    def powercut_simulation(self, seed: int, rounds: int, crashes: int) -> dict:
        """Run the system's own deterministic power-loss simulation (AT-1 C2 without LazyFS)
        and return its report: crash points, outcomes and violations."""
        raise Unsupported("powercut simulation")

    def checkpoint(self) -> None:
        """Persist derived state now, if the system has such a step."""
        pass

    def probe_analyzer(self, name: str) -> None:
        """Try to build a lexical index with analyzer `name`; must raise if it does not exist."""
        raise Unsupported("analyzer selection")
