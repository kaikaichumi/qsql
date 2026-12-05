"""Real corpora for the acceptance tests: passages and questions from qsql-zhtw-eval with
embeddings produced by eval/tools/embed.py, in the shape of `corpus.FlatCorpus`.

A dataset manifest (JSON) names the pieces:

    {"root": "../qsql-zhtw-eval",
     "passages": ["corpus/passages.ref.jsonl", "corpus/wiki-zh.passages.jsonl"],
     "passage_vectors": "../vectors/qwen3-0.6b.passages.npy",
     "query_vectors": "../vectors/qwen3-0.6b.queries.npy",
     "model": "Qwen/Qwen3-Embedding-0.6B", "dim": 1024}

`root` and the two vector files may be absolute, or relative to the directory of the manifest
(as in eval/datasets), so that a manifest works wherever the repository is checked out and
from whatever directory the command is run. Each .npy has a sidecar .ids.txt with one id per row. The synthetic corpus's attributes and
filter modes are reproduced on the real vectors: "correlated" filters keep the documents
closest to the focus queries, "anti" the farthest, so AT-2 and AT-8 run unchanged. Every chunk
text ends with its canary so the lexical probes still find exactly one chunk.
"""

from __future__ import annotations

import json
import re
from collections import Counter
from pathlib import Path

import numpy as np

from .corpus import SELECTIVITIES, TS_STEP, FlatCorpus, _rank_of, canary, category, normalize, rng
from .types import Chunk, Document, chunk_id

CJK = re.compile(r"[\u4e00-\u9fff]")


class RealText:
    """Stands in for `corpus.TextGen`: frequent character bigrams of the corpus as the word
    list the lexical probes draw from, so probes hit real postings."""

    def __init__(self, texts: list[str], vocab_size: int = 2000):
        counts: Counter = Counter()
        for t in texts[:20000]:
            chars = [c for c in t if CJK.match(c)]
            counts.update(a + b for a, b in zip(chars, chars[1:]))
        self.words = [w for w, _ in counts.most_common(vocab_size)]
        if len(self.words) < 400:
            raise ValueError("the corpus has too few CJK bigrams for lexical probes")
        p = np.arange(1, len(self.words) + 1, dtype=float) ** -1.0
        self.cdf = np.cumsum(p / p.sum())

    def sample(self, r: np.random.Generator, n: int) -> list[str]:
        idx = np.minimum(np.searchsorted(self.cdf, r.random(n)), len(self.words) - 1)
        return [self.words[i] for i in idx]

    def chunk_text(self, r: np.random.Generator, cid: str, n_words: int) -> str:
        words = self.sample(r, n_words)
        words.insert(int(r.integers(0, n_words + 1)), canary(cid))
        return " ".join(words)


def _read_jsonl(path: Path):
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.strip():
                yield json.loads(line)


def _load_vectors(path: Path) -> tuple[np.ndarray, list[str]]:
    vectors = np.load(path, mmap_mode="r")
    stem = str(path)[: -len(".npy")]
    candidates = [stem + ".ids.txt"] + ([stem[: -len(".f32")] + ".ids.txt"] if stem.endswith(".f32") else [])
    ids_path = next((Path(c) for c in candidates if Path(c).exists()), None)
    if ids_path is None:
        raise FileNotFoundError(f"no ids file next to {path} (tried {candidates})")
    ids = ids_path.read_text(encoding="utf-8").splitlines()
    if len(ids) != vectors.shape[0]:
        raise ValueError(f"{path}: {vectors.shape[0]} rows but {len(ids)} ids")
    return vectors, ids


MANIFEST_PATHS = ("root", "passage_vectors", "query_vectors")


def load_manifest(path: str | Path) -> dict:
    """The manifest, with `root` and the vector files as absolute paths: one written relative
    is taken from the manifest's own directory (the manifests once held the absolute paths of
    the machine they were written on, and worked nowhere else)."""
    path = Path(path)
    if not path.is_file():
        raise FileNotFoundError(f"no dataset manifest at {path} (a JSON file; see eval/datasets and harness/README.md)")
    m = json.loads(path.read_text(encoding="utf-8"))
    m["_dir"] = path.parent
    for key in MANIFEST_PATHS:
        if key in m and not Path(m[key]).is_absolute():
            m[key] = str((path.parent / m[key]).resolve())
    return m


def missing_data(m: dict) -> list[str]:
    """The files and directories a loaded manifest names that are not there (the corpora and
    their vectors are not in the repository: they are built, see eval/README.md)."""
    root = Path(m["root"])
    wanted = [root] + [root / rel for rel in m.get("passages", ["corpus/passages.ref.jsonl"])] + [Path(m["passage_vectors"]), Path(m["query_vectors"])]
    return [str(p) for p in wanted if not p.exists()]


def build_real_corpus(manifest_path: str | Path, seed: int, n_docs: int, *, n_queries: int = 200, n_focus: int = 4, n_tenants: int = 10, **_ignored) -> FlatCorpus:
    m = load_manifest(manifest_path)
    root = Path(m["root"])
    pvec, pids = _load_vectors(Path(m["passage_vectors"]))
    qvec, qids = _load_vectors(Path(m["query_vectors"]))
    dim = int(pvec.shape[1])
    if qvec.shape[1] != dim:
        raise ValueError(f"passage vectors are {dim}-d but query vectors are {qvec.shape[1]}-d")

    texts: dict[str, str] = {}
    for rel in m.get("passages", ["corpus/passages.ref.jsonl"]):
        for row in _read_jsonl(root / rel):
            texts[row["passage_id"]] = row["text"]
    # queries that are themselves passages (held-out vectors of a pre-embedded corpus) stay out
    # of the corpus, so no query finds itself at distance zero
    held_out = set(qids) & set(pids)
    have = [i for i, pid in enumerate(pids) if pid in texts and pid not in held_out]
    if len(have) < n_docs:
        raise ValueError(f"only {len(have)} passages have both text and a vector; {n_docs} requested")
    pick = np.sort(rng(seed, "real-pick", n_docs).permutation(len(have))[:n_docs])
    rows = np.asarray(have)[pick]
    vectors = normalize(np.asarray(pvec[rows], dtype=np.float32))
    chosen_ids = [pids[i] for i in rows]
    chosen = set(chosen_ids)

    # questions whose relevant passage is in the corpus come first, then any others
    relevant: dict[str, set[str]] = {}
    for split in ("dev", "test", "train"):
        p = root / "qrels" / f"{split}.tsv"
        if p.exists():
            for line in p.read_text(encoding="utf-8").splitlines():
                parts = line.split("\t")
                if len(parts) >= 2 and parts[1] in chosen:
                    relevant.setdefault(parts[0], set()).add(parts[1])
    q_order = [i for i, q in enumerate(qids) if q in relevant] + [i for i, q in enumerate(qids) if q not in relevant]
    r = rng(seed, "real-queries")
    head = q_order[: max(n_queries, len(relevant))]
    qrows = np.asarray(sorted(r.choice(head, size=min(n_queries, len(head)), replace=False)))
    queries = normalize(np.asarray(qvec[qrows], dtype=np.float32))

    focus = rng(seed, "focus", len(queries)).choice(len(queries), size=n_focus, replace=False)
    closeness = (vectors @ queries[focus].T).max(axis=1)
    ranks = {"random": _rank_of(rng(seed, "perm", "random").permutation(n_docs)), "correlated": _rank_of(np.argsort(-closeness, kind="stable"))}
    ranks["anti"] = n_docs - 1 - ranks["correlated"]
    rank_b = _rank_of(rng(seed, "perm", "b").permutation(n_docs))
    rank_ts = _rank_of(rng(seed, "perm", "ts").permutation(n_docs))
    rank_cat = _rank_of(rng(seed, "perm", "cat").permutation(n_docs))
    cat = np.full(n_docs, "rest", dtype=object)
    start = 0
    for sel in SELECTIVITIES[:-1]:
        size = round(n_docs * sel)
        cat[(rank_cat >= start) & (rank_cat < start + size)] = category(sel)
        start += size
    tenant_p = 1.0 / np.arange(1, n_tenants + 1)
    tenants = rng(seed, "tenants").choice(n_tenants, size=n_docs, p=tenant_p / tenant_p.sum())

    docs = []
    for i, pid in enumerate(chosen_ids):
        doc_id = pid.replace("#", "_")
        attrs = {
            "r_random": int(ranks["random"][i]),
            "r_correlated": int(ranks["correlated"][i]),
            "r_anti": int(ranks["anti"][i]),
            "r_b": int(rank_b[i]),
            "ts": int(rank_ts[i]) * TS_STEP,
            "cat": str(cat[i]),
            "source": pid.split("-", 1)[0],
        }
        text = texts[pid] + " " + canary(chunk_id(doc_id, 1, 0))
        docs.append(Document(doc_id, 1, f"t{int(tenants[i]):02d}", [], attrs, [Chunk(0, text, vectors[i])]))

    schema = {"r_random": "int", "r_correlated": "int", "r_anti": "int", "r_b": "int", "ts": "int", "cat": "text", "source": "text"}
    corpus = FlatCorpus(docs, queries, ranks, schema, RealText([texts[p] for p in chosen_ids]))
    corpus.manifest = {k: v for k, v in m.items() if not k.startswith("_")}  # type: ignore[attr-defined]
    corpus.query_ids = [qids[i] for i in qrows]  # type: ignore[attr-defined]
    corpus.relevant = {qids[i]: sorted(relevant.get(qids[i], ())) for i in qrows}  # type: ignore[attr-defined]
    return corpus
