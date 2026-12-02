"""The Qsql engine (milestone E13) through its Python bindings (`import qsql`, built from engine/crates/qsql-py).

Qsql owns derivation, the approximate index, ACL and statistics, so this adapter only
translates calls: there is no application-side sync code to get wrong, unlike the SQLite and
PostgreSQL adapters.
"""

from __future__ import annotations

import json
import time
from pathlib import Path

import numpy as np
import qsql

from ..adapter import Adapter
from ..types import Document, Hit, Query, SearchResult


class QsqlAdapter(Adapter):
    name = "qsql"

    def _merge(self, config: dict) -> dict:
        cfg = {"lexical_analyzer": "zh_tw", "stats_scope": "tenant", **self.preset, **config}
        cfg["file"] = str(Path(cfg["path"]).with_suffix(".qsql"))
        return cfg

    def _storage(self) -> dict:
        """`memory_budget` (bytes) and `checkpoint_bytes` from the config, if given."""
        out = {}
        if self.cfg.get("memory_budget") is not None:
            out["memory_budget"] = int(self.cfg["memory_budget"])
        if self.cfg.get("checkpoint_bytes") is not None:
            out["checkpoint_bytes"] = int(self.cfg["checkpoint_bytes"])
        return out

    def setup(self, config: dict) -> None:
        self.cfg = self._merge(config)
        Path(self.cfg["file"]).parent.mkdir(parents=True, exist_ok=True)
        Path(self.cfg["file"]).unlink(missing_ok=True)
        attrs = [(name, kind) for name, kind in self.cfg.get("attr_schema", {}).items()]
        self.db = qsql.Database.create(self.cfg["file"], int(self.cfg["dim"]), attrs, self.cfg["lexical_analyzer"], self.cfg["stats_scope"], **self._storage())

    def open(self, config: dict) -> None:
        self.cfg = self._merge(config)
        self.db = qsql.Database.open(self.cfg["file"], **self._storage())

    def checkpoint(self) -> None:
        self.db.checkpoint()

    def powercut_simulation(self, seed: int, rounds: int, crashes: int) -> dict:
        return json.loads(qsql.powercut_simulation(seed=seed, rounds=rounds, crashes=crashes))

    def teardown(self) -> None:
        self.db = None

    def info(self) -> dict:
        status = json.loads(self.db.status_json())
        return {
            "system": "Qsql (milestone E13)",
            "versions": {"qsql": qsql.__version__, "format": qsql.FORMAT},
            "config": {
                "lexical_analyzer": status["analyzer"],
                "stats_scope": status["stats_scope"],
                "dense": "exact by default (ACL and filter before top-k); approximate only on request",
                "approximate": "transactional IVF with 1-bit RaBitQ codes; exact when the eligible set is small or the "
                               "neighbours are not localized; recall estimated per search and corrected by shadow exact searches",
                "lexical": "BM25 (k1=1.2, b=0.75) over eligible chunks, MaxScore early termination, filter-first on selective filters",
                "hybrid": "lexical and dense windows fused linearly (min-max scores, lexical weight 0.5) by default, or by RRF, "
                          "or by a calibrated weight from a fitted profile; every hit carries its score composition",
                "storage": "single file: logical log (one sync per commit) plus checkpoints of every derived structure; "
                           "vectors, codes, posting runs and partition rows read through a page pool under a memory budget, "
                           "kept in memory without one; open replays only the log after the last checkpoint",
                "memory_budget": status["storage"].get("memory_budget"),
                "storage_status": status["storage"],
            },
        }

    def capabilities(self) -> list[str]:
        return ["txn", "lexical", "bm25", "tenant_stats", "dense", "filters", "acl", "scan", "reopen",
                "exact_dense", "approx", "embedded", "why_not", "estimated_recall", "analyzer_warnings", "hybrid", "details", "fusion_profile",
                "memory_budget", "powercut_sim", "checkpoint", "chunk_text"]

    def analyzer_variants(self) -> list[str]:
        return list(qsql.analyzers())

    # ---- writes ----
    def begin(self) -> None:
        self.db.begin()

    def commit(self) -> dict:
        return {"commit": self.db.commit()}

    def rollback(self) -> None:
        self.db.rollback()

    def put_document(self, doc: Document) -> None:
        chunks = [(c.ordinal, c.text, np.asarray(c.vector, dtype="<f4").tobytes()) for c in doc.chunks]
        self.db.put_document(doc.doc_id, doc.version, doc.tenant, list(doc.acl), json.dumps(doc.attrs), chunks)

    def delete_document(self, doc_id: str) -> None:
        self.db.delete_document(doc_id)

    def grant(self, doc_id: str, group: str) -> None:
        self.db.grant(doc_id, group)

    def revoke(self, doc_id: str, group: str) -> None:
        self.db.revoke(doc_id, group)

    def set_membership(self, principal: str, groups: list[str]) -> None:
        self.db.set_membership(principal, list(groups))

    # ---- reads ----
    def _args(self, q: Query) -> dict:
        return {
            "principal": q.principal,
            "text": q.text,
            "vector": None if q.vector is None else np.asarray(q.vector, dtype="<f4").tobytes(),
            "filters_json": None if q.filters is None else json.dumps(q.filters),
            "approx": q.approx,
            "fusion": q.fusion,
            "window": q.window,
        }

    def search(self, q: Query) -> SearchResult:
        t0 = time.perf_counter()
        hits, strategy, _eligible, est, plan = self.db.search(q.channel, q.k, **self._args(q))
        elapsed = (time.perf_counter() - t0) * 1000
        plan = json.loads(plan)
        hits = [Hit(cid, did, ver, score, details=None if details is None else json.loads(details)) for cid, did, ver, score, details in hits]
        return SearchResult(hits, elapsed, strategy=strategy if q.explain else None, estimated_recall=est, method=plan["method"], plan=plan)

    def why_not(self, q: Query, chunk_id: str) -> dict:
        return json.loads(self.db.why_not(q.channel, q.k, chunk_id, **self._args(q)))

    def scan(self, channel: str) -> list[tuple]:
        if channel == "acl":
            return [tuple(p) for p in self.db.acl_pairs()]
        return [tuple(r) for r in self.db.scan(channel)]

    def analyzer_warnings(self) -> dict:
        return {"empty_token_fields": json.loads(self.db.status_json())["empty_token_chunks"]}

    def probe_analyzer(self, name: str) -> None:
        qsql.analyze(name, "probe")

    def set_fusion_profile(self, profile_json: str | None) -> None:
        self.db.set_fusion_profile(profile_json)

    def fusion_profile(self) -> str | None:
        return self.db.fusion_profile()
