"""Data exchanged between the harness, the oracle and adapters, plus its JSON wire format."""

from __future__ import annotations

import base64
from dataclasses import dataclass, field
from typing import Any

import numpy as np


class Unsupported(Exception):
    """The system under test lacks a capability.

    Spec §4.4: UNSUPPORTED is itself a result and must appear in the report, never be skipped.
    """


class AdapterError(Exception):
    """The adapter (or the system behind it) raised an error."""


def chunk_id(doc_id: str, version: int, ordinal: int) -> str:
    return f"{doc_id}#{version}#{ordinal}"


@dataclass
class Chunk:
    ordinal: int
    text: str
    vector: np.ndarray | None = None


@dataclass
class Document:
    doc_id: str
    version: int
    tenant: str
    acl: list[str]                  # groups allowed to read the document
    attrs: dict[str, Any]
    chunks: list[Chunk]

    def chunk_id(self, ordinal: int) -> str:
        return chunk_id(self.doc_id, self.version, ordinal)

    def chunk_ids(self) -> list[str]:
        return [self.chunk_id(c.ordinal) for c in self.chunks]


@dataclass
class Hit:
    chunk_id: str | None
    doc_id: str | None
    version: int | None
    score: float | None = None      # the system's raw score (distance for dense)
    flags: list[str] = field(default_factory=list)
    details: dict | None = None


@dataclass
class Query:
    channel: str                    # "lexical" | "dense" | "hybrid"
    k: int
    principal: str | None = None    # None = trusted context, no ACL applied
    text: str | None = None
    vector: np.ndarray | None = None
    filters: list | None = None     # see filters.py
    approx: float | None = None     # None = default contract; float = target recall
    explain: bool = False           # ask the adapter to report the strategy it used
    fusion: str | None = None       # hybrid: "rrf" | "rrf:<k>" (None = the system's default)
    window: int | None = None       # hybrid: candidates per channel before fusion


@dataclass
class SearchResult:
    hits: list[Hit]
    elapsed_ms: float = 0.0
    reported_shortfall: str | None = None
    strategy: str | None = None
    estimated_recall: float | None = None       # the system's own recall estimate (spec AT-8 F3)
    method: str | None = None                   # how the system answered, e.g. "exact" or "ann"
    plan: dict | None = None                    # the system's full plan, if it reports one
    bad: set[str] = field(default_factory=set)  # chunk ids flagged by the global checks (harness side only)


def vec_to_wire(v: np.ndarray | None) -> str | None:
    if v is None:
        return None
    return base64.b64encode(np.asarray(v, dtype="<f4").tobytes()).decode("ascii")


def vec_from_wire(s: str | None) -> np.ndarray | None:
    if s is None:
        return None
    return np.frombuffer(base64.b64decode(s), dtype="<f4").copy()


def doc_to_wire(d: Document) -> dict:
    return {
        "doc_id": d.doc_id,
        "version": d.version,
        "tenant": d.tenant,
        "acl": list(d.acl),
        "attrs": d.attrs,
        "chunks": [{"ordinal": c.ordinal, "text": c.text, "vector": vec_to_wire(c.vector)} for c in d.chunks],
    }


def doc_from_wire(w: dict) -> Document:
    return Document(
        doc_id=w["doc_id"],
        version=w["version"],
        tenant=w["tenant"],
        acl=list(w["acl"]),
        attrs=dict(w["attrs"]),
        chunks=[Chunk(c["ordinal"], c["text"], vec_from_wire(c["vector"])) for c in w["chunks"]],
    )


def query_to_wire(q: Query) -> dict:
    return {
        "channel": q.channel,
        "k": q.k,
        "principal": q.principal,
        "text": q.text,
        "vector": vec_to_wire(q.vector),
        "filters": q.filters,
        "approx": q.approx,
        "explain": q.explain,
        "fusion": q.fusion,
        "window": q.window,
    }


def query_from_wire(w: dict) -> Query:
    return Query(
        channel=w["channel"],
        k=w["k"],
        principal=w["principal"],
        text=w["text"],
        vector=vec_from_wire(w["vector"]),
        filters=w["filters"],
        approx=w["approx"],
        explain=w["explain"],
        fusion=w.get("fusion"),
        window=w.get("window"),
    )


def result_to_wire(r: SearchResult) -> dict:
    return {
        "hits": [[h.chunk_id, h.doc_id, h.version, h.score, h.flags, h.details] for h in r.hits],
        "elapsed_ms": r.elapsed_ms,
        "reported_shortfall": r.reported_shortfall,
        "strategy": r.strategy,
        "estimated_recall": r.estimated_recall,
        "method": r.method,
        "plan": r.plan,
    }


def result_from_wire(w: dict) -> SearchResult:
    return SearchResult(
        hits=[Hit(*h) for h in w["hits"]],
        elapsed_ms=w["elapsed_ms"],
        reported_shortfall=w["reported_shortfall"],
        strategy=w["strategy"],
        estimated_recall=w.get("estimated_recall"),
        method=w.get("method"),
        plan=w.get("plan"),
    )
