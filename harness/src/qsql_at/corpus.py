"""Deterministic synthetic corpora, used until qsql-zhtw-eval exists.

Every stream derives from (seed, label), so changing one generator never shifts another.
Vectors are a Gaussian mixture on the unit sphere; text is Zipf-distributed pseudo-words plus
one unique ASCII canary per chunk (spec AT-1: "qzk" + 12 base32 chars). Synthetic vectors keep
the consistency and filter tests independent of embedding quality; quality tests (AT-5, AT-6 Z1)
need the real eval set.
"""

from __future__ import annotations

import base64
import hashlib
import zlib
from dataclasses import dataclass

import numpy as np

from .types import Chunk, Document, chunk_id

MODES = ("random", "correlated", "anti")
SELECTIVITIES = (0.00001, 0.0001, 0.001, 0.01, 0.1, 0.5, 1.0)
DOC_SPREAD = 0.8
QUERY_SPREAD = 0.6
TS_STEP = 1000


def rng(seed: int, *labels: object) -> np.random.Generator:
    return np.random.default_rng([seed, *(zlib.crc32(str(x).encode()) for x in labels)])


# a chunk whose text holds this word cannot be embedded by the harness's asynchronous model
# (spec AT-1 P4: the failed state)
EMBED_FAIL_MARKER = "qzkembedfail"


def canary(cid: str) -> str:
    digest = hashlib.sha256(cid.encode()).digest()
    return "qzk" + base64.b32encode(digest).decode("ascii")[:12].lower()


def normalize(v: np.ndarray) -> np.ndarray:
    return (v / np.linalg.norm(v, axis=-1, keepdims=True)).astype(np.float32)


class ClusterSpace:
    def __init__(self, dim: int, n_clusters: int, seed: int):
        self.dim = dim
        self.n_clusters = n_clusters
        self.centers = normalize(rng(seed, "centers", dim, n_clusters).standard_normal((n_clusters, dim)))

    def sample(self, clusters: np.ndarray, r: np.random.Generator, spread: float) -> np.ndarray:
        noise = r.standard_normal((len(clusters), self.dim)) / np.sqrt(self.dim)
        return normalize(self.centers[clusters] + spread * noise)


class TextGen:
    """Zipf-distributed consonant-vowel pseudo-words of two syllables (no English stopwords)."""

    def __init__(self, seed: int, vocab_size: int = 2000, zipf_s: float = 1.0):
        syllables = [c + v for c in "bdfgklmnprtvz" for v in "aiou"]
        words = [a + b for a in syllables for b in syllables]
        rng(seed, "vocab").shuffle(words)
        self.words = words[:vocab_size]       # index 0 is the most frequent word
        p = np.arange(1, vocab_size + 1, dtype=float) ** -zipf_s
        self.cdf = np.cumsum(p / p.sum())

    def sample(self, r: np.random.Generator, n: int) -> list[str]:
        idx = np.minimum(np.searchsorted(self.cdf, r.random(n)), len(self.words) - 1)
        return [self.words[i] for i in idx]

    def chunk_text(self, r: np.random.Generator, cid: str, n_words: int) -> str:
        words = self.sample(r, n_words)
        words.insert(int(r.integers(0, n_words + 1)), canary(cid))
        return " ".join(words)


def category(sel: float) -> str:
    return f"s{sel:g}"


@dataclass
class FlatCorpus:
    """One chunk per document, so chunk selectivity equals document selectivity exactly."""

    docs: list[Document]
    queries: np.ndarray                 # query vectors near the focus clusters
    ranks: dict[str, np.ndarray]        # mode -> rank of each doc; "rank < t" selects exactly t docs
    attr_schema: dict[str, str]
    text: TextGen


def _rank_of(order: np.ndarray) -> np.ndarray:
    rank = np.empty(len(order), dtype=np.int64)
    rank[order] = np.arange(len(order))
    return rank


def build_flat_corpus(
    seed: int,
    n_docs: int,
    dim: int,
    *,
    n_queries: int = 200,
    n_focus: int = 4,
    n_tenants: int = 10,
    words: tuple[int, int] = (30, 80),
) -> FlatCorpus:
    n_clusters = max(16, n_docs // 200)
    space = ClusterSpace(dim, n_clusters, seed)
    text = TextGen(seed)
    r = rng(seed, "flat", n_docs, dim)
    vectors = space.sample(r.integers(0, n_clusters, n_docs), r, DOC_SPREAD)
    focus = rng(seed, "focus", n_clusters).choice(n_clusters, size=n_focus, replace=False)
    queries = space.sample(focus[rng(seed, "query-clusters").integers(0, n_focus, n_queries)], rng(seed, "query-noise"), QUERY_SPREAD)

    # correlated: docs closest to the query focus come first; anti: farthest first
    closeness = (vectors @ space.centers[focus].T).max(axis=1)
    ranks = {"random": _rank_of(rng(seed, "perm", "random").permutation(n_docs)), "correlated": _rank_of(np.argsort(-closeness, kind="stable"))}
    ranks["anti"] = n_docs - 1 - ranks["correlated"]
    rank_b = _rank_of(rng(seed, "perm", "b").permutation(n_docs))
    rank_ts = _rank_of(rng(seed, "perm", "ts").permutation(n_docs))
    rank_cat = _rank_of(rng(seed, "perm", "cat").permutation(n_docs))

    # categories with exact sizes, one per selectivity below 100%
    cat = np.full(n_docs, "rest", dtype=object)
    start = 0
    for sel in SELECTIVITIES[:-1]:
        size = round(n_docs * sel)
        cat[(rank_cat >= start) & (rank_cat < start + size)] = category(sel)
        start += size

    tenant_p = 1.0 / np.arange(1, n_tenants + 1)
    tenants = rng(seed, "tenants").choice(n_tenants, size=n_docs, p=tenant_p / tenant_p.sum())
    lengths = r.integers(words[0], words[1] + 1, n_docs)

    docs = []
    for i in range(n_docs):
        doc_id = f"d{i:07d}"
        attrs = {
            "r_random": int(ranks["random"][i]),
            "r_correlated": int(ranks["correlated"][i]),
            "r_anti": int(ranks["anti"][i]),
            "r_b": int(rank_b[i]),
            "ts": int(rank_ts[i]) * TS_STEP,
            "cat": str(cat[i]),
        }
        chunk = Chunk(0, text.chunk_text(r, chunk_id(doc_id, 1, 0), int(lengths[i])), vectors[i])
        docs.append(Document(doc_id, 1, f"t{int(tenants[i]):02d}", [], attrs, [chunk]))

    schema = {"r_random": "int", "r_correlated": "int", "r_anti": "int", "r_b": "int", "ts": "int", "cat": "text"}
    return FlatCorpus(docs, queries, ranks, schema, text)
