"""Violation bookkeeping and the session wrapper that applies the global checks to every query.

Spec AT-1 P3 applies to the whole suite: any hit whose (doc_id, version) is not in the live set
at query time is a violation, whichever test issued the query. The same pass also flags hits
outside the principal's visible set (AT-2 L1) and hits that do not satisfy the filter.
"""

from __future__ import annotations

from collections import Counter, defaultdict

from .oracle import Oracle
from .types import Document, Query, SearchResult

GLOBAL_CODES = ("STALE_DELETED", "STALE_VERSION", "ORPHAN", "PHANTOM", "LEAK", "FILTER_MISMATCH", "DUPLICATE", "OVER_K")


class Violations:
    def __init__(self, keep: int = 10):
        self.keep = keep
        self.counts: dict[str, Counter] = defaultdict(Counter)    # scope -> code -> n
        self.examples: dict[str, list[dict]] = defaultdict(list)

    def add(self, scope: str, code: str, **detail) -> None:
        self.counts[scope][code] += 1
        if self.counts[scope][code] <= self.keep:
            self.examples[scope].append({"code": code, **detail})

    def get(self, scope: str) -> dict[str, int]:
        return dict(self.counts.get(scope, {}))

    def total(self, scope: str, codes=None) -> int:
        c = self.counts.get(scope, Counter())
        return sum(n for code, n in c.items() if codes is None or code in codes)


class Session:
    """Drives an adapter and the oracle in lockstep; every search passes the global checks."""

    def __init__(self, adapter, oracle: Oracle, violations: Violations, scope: str):
        self.adapter = adapter
        self.oracle = oracle
        self.violations = violations
        self.scope = scope
        self.queries = 0

    def bulk_load(self, docs: list[Document], memberships: dict[str, list[str]] | None = None, batch: int = 1000) -> None:
        self.adapter.load_begin()
        for i in range(0, len(docs), batch):
            self.begin()
            self.put_many(docs[i:i + batch])
            self.commit()
        if memberships:
            self.begin()
            for principal, groups in memberships.items():
                self.set_membership(principal, groups)
            self.commit()
        self.adapter.load_end()

    def begin(self) -> None:
        self.adapter.begin()
        self.oracle.begin()

    def commit(self) -> dict:
        ack = self.adapter.commit()
        self.oracle.commit()
        return ack

    def rollback(self) -> None:
        self.adapter.rollback()
        self.oracle.rollback()

    def put(self, doc: Document) -> None:
        self.put_many([doc])

    def put_many(self, docs: list[Document]) -> None:
        self.adapter.put_documents(docs)
        for d in docs:
            self.oracle.stage(("put", d))

    def delete(self, doc_id: str) -> None:
        self.adapter.delete_document(doc_id)
        self.oracle.stage(("delete", doc_id))

    def grant(self, doc_id: str, group: str) -> None:
        self.adapter.grant(doc_id, group)
        self.oracle.stage(("grant", doc_id, group))

    def revoke(self, doc_id: str, group: str) -> None:
        self.adapter.revoke(doc_id, group)
        self.oracle.stage(("revoke", doc_id, group))

    def set_membership(self, principal: str, groups: list[str]) -> None:
        self.adapter.set_membership(principal, groups)
        self.oracle.stage(("members", principal, list(groups)))

    def search(self, q: Query) -> SearchResult:
        return self.search_batch([q])[0]

    def search_batch(self, queries: list[Query]) -> list[SearchResult]:
        results = self.adapter.search_batch(queries) if queries else []
        for q, r in zip(queries, results):
            self.check(q, r)
        return results

    def check(self, q: Query, r: SearchResult) -> None:
        self.queries += 1
        if len(r.hits) > q.k:
            self.violations.add(self.scope, "OVER_K", k=q.k, returned=len(r.hits))
        seen: set[str | None] = set()
        for h in r.hits:
            code = self.oracle.classify(h, q.principal, q.filters)
            if code is None and h.chunk_id in seen:
                code = "DUPLICATE"
            if code is not None:
                r.bad.add(h.chunk_id)
                self.violations.add(
                    self.scope, code, chunk_id=h.chunk_id, doc_id=h.doc_id, version=h.version,
                    principal=q.principal, channel=q.channel,
                )
            seen.add(h.chunk_id)
