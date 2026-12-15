"""The data every system gets, prepared once (`qsql-at bench prepare`):

- corpus.jsonl: one passage per line, {id, source, bucket, text}, in the order of the vectors;
  `bucket` is crc32(id) mod 1000, so `bucket < t` keeps about t per mille of the corpus and has
  nothing to do with the text (the filter selectivities of the comparison);
- passages.npy: the passage vectors, scaled to unit length (cosine = dot product = a monotone
  function of L2, so every system's metric gives the same order);
- queries.jsonl + queries.npy: a stratified sample of the dev split's questions with their
  relevant passages, and their unit vectors;
- truth.npz: the exact dense answers (top 100 without a filter, top 10 under every filter);
- tokens.txt / queries' "tokens": the jieba segmentation of every passage and question, for
  the systems whose common setup for Chinese is "segment with jieba first". Its cost is timed
  and reported with them.
"""

from __future__ import annotations

import json
import time
import zlib
from collections import defaultdict
from multiprocessing import Pool
from pathlib import Path

import numpy as np

from ..corpus import rng
from ..realdata import _load_vectors, _read_jsonl, load_manifest, missing_data
from . import NotReady

SELECTIVITY = (1, 10, 100, 500)     # bucket < t: 0.1 %, 1 %, 10 %, 50 %
DEPTH = 100
FILTER_K = 10


def bucket_of(pid: str) -> int:
    return zlib.crc32(pid.encode("utf-8")) % 1000


def _unit(a: np.ndarray) -> np.ndarray:
    a = np.asarray(a, dtype=np.float32)
    n = np.linalg.norm(a, axis=1, keepdims=True)
    return a / np.maximum(n, 1e-12)


_JIEBA = None


def _jieba_init() -> None:
    global _JIEBA
    import logging
    import warnings

    warnings.filterwarnings("ignore")
    import jieba

    jieba.setLogLevel(logging.WARNING)
    jieba.initialize()
    _JIEBA = jieba


def segment(text: str) -> list[str]:
    """jieba's search-engine mode, keeping only tokens with a letter or digit in them."""
    if _JIEBA is None:
        _jieba_init()
    return [t for t in _JIEBA.lcut_for_search(text) if any(ch.isalnum() for ch in t)]


def _segment_line(text: str) -> str:
    return " ".join(segment(text))


def prepare(manifest_path: str, out: str, n_queries: int = 2000, n_filter_queries: int = 200, seed: int = 42, workers: int = 6) -> Path:
    t_all = time.perf_counter()
    if not Path(manifest_path).is_file():
        raise NotReady(f"找不到資料集描述檔 {manifest_path}（JSON；儲存庫裡的在 eval/datasets）")
    m = load_manifest(manifest_path)
    missing = missing_data(m)
    if missing:
        raise NotReady(f"{manifest_path} 指到的資料不在：{'、'.join(missing)}。語料與向量不在儲存庫裡，要先建出來（見 eval/README.md）；描述檔裡的相對路徑以描述檔所在的目錄為準")
    if n_queries < 1 or n_filter_queries < 1:
        raise NotReady("--queries 與 --filter-queries 至少是 1")
    out_dir = Path(out)
    out_dir.mkdir(parents=True, exist_ok=True)
    root = Path(m["root"])
    pvec, pids = _load_vectors(Path(m["passage_vectors"]))
    qvec, qids = _load_vectors(Path(m["query_vectors"]))

    texts: dict[str, str] = {}
    for rel in m.get("passages", ["corpus/passages.ref.jsonl"]):
        for row in _read_jsonl(root / rel):
            texts[row["passage_id"]] = row["text"]
    keep = [i for i, p in enumerate(pids) if p in texts]
    ids = [pids[i] for i in keep]
    print(f"passages with text and vector: {len(ids):,}")

    vectors = _unit(np.asarray(pvec[keep] if len(keep) != len(pids) else pvec))
    np.save(out_dir / "passages.npy", vectors)
    buckets = np.array([bucket_of(p) for p in ids], dtype=np.int32)
    with open(out_dir / "corpus.jsonl", "w", encoding="utf-8") as f:
        for p, b in zip(ids, buckets):
            f.write(json.dumps({"id": p, "source": p.split("-", 1)[0], "bucket": int(b), "text": texts[p]}, ensure_ascii=False) + "\n")

    # questions of the dev split whose relevant passage is in the corpus; stratified by bucket
    queries = {row["query_id"]: row for row in _read_jsonl(root / "queries" / "queries.jsonl")}
    pos = {p: i for i, p in enumerate(ids)}
    relevant: dict[str, set] = defaultdict(set)
    for row in _read_jsonl(root / "qrels" / "spans.jsonl"):
        if row.get("passage_id") in pos and int(row["grade"]) >= 2:
            relevant[row["query_id"]].add(row["passage_id"])
    qpos = {q: i for i, q in enumerate(qids)}
    wanted = [q for q, row in queries.items() if row.get("split") == "dev" and relevant.get(q) and q in qpos]
    r = rng(seed, "bench-queries")
    r.shuffle(wanted)
    by_bucket: dict[str, list] = defaultdict(list)
    for q in wanted:
        by_bucket[queries[q].get("bucket", "?")].append(q)
    picked: list[str] = []
    while len(picked) < n_queries and any(by_bucket.values()):
        for b in sorted(by_bucket):
            if by_bucket[b] and len(picked) < n_queries:
                picked.append(by_bucket[b].pop())
    print(f"dev questions available: {len(wanted):,}; picked {len(picked):,}")
    qv = _unit(np.asarray(qvec[[qpos[q] for q in picked]]))
    np.save(out_dir / "queries.npy", qv)

    # the exact dense answers
    t0 = time.perf_counter()
    top = np.zeros((len(picked), DEPTH), dtype=np.int32)
    top_s = np.zeros((len(picked), DEPTH), dtype=np.float32)
    for i in range(0, len(picked), 200):
        s = qv[i:i + 200] @ vectors.T
        idx = np.argpartition(-s, DEPTH, axis=1)[:, :DEPTH]
        part = np.take_along_axis(s, idx, axis=1)
        order = np.argsort(-part, axis=1, kind="stable")
        top[i:i + 200] = np.take_along_axis(idx, order, axis=1)
        top_s[i:i + 200] = np.take_along_axis(part, order, axis=1)
    truth = {"dense_top": top, "dense_score": top_s}
    nf = min(n_filter_queries, len(picked))
    for t in SELECTIVITY:
        rows = np.flatnonzero(buckets < t)
        s = qv[:nf] @ vectors[rows].T
        k = min(FILTER_K, len(rows))
        idx = np.argpartition(-s, k - 1, axis=1)[:, :k]
        part = np.take_along_axis(s, idx, axis=1)
        order = np.argsort(-part, axis=1, kind="stable")
        truth[f"filter_{t}_top"] = rows[np.take_along_axis(idx, order, axis=1)].astype(np.int32)
        truth[f"filter_{t}_score"] = np.take_along_axis(part, order, axis=1)
        truth[f"filter_{t}_rows"] = np.array([len(rows)])
    np.savez(out_dir / "truth.npz", **truth)
    truth_s = time.perf_counter() - t0

    # jieba, in parallel; the time is what one process would pay, measured as wall time here
    t0 = time.perf_counter()
    with Pool(workers, initializer=_jieba_init) as pool:
        seg = pool.map(_segment_line, [texts[p] for p in ids], chunksize=2000)
        qseg = pool.map(_segment_line, [queries[q]["text"] for q in picked], chunksize=200)
    jieba_wall = time.perf_counter() - t0
    with open(out_dir / "tokens.txt", "w", encoding="utf-8") as f:
        for line in seg:
            f.write(line + "\n")
    # one process's cost: time a slice single-threaded and scale by characters
    _jieba_init()
    sample = [texts[p] for p in ids[:: max(1, len(ids) // 3000)]]
    t0 = time.perf_counter()
    for tx in sample:
        segment(tx)
    per_char = (time.perf_counter() - t0) / max(1, sum(len(tx) for tx in sample))
    total_chars = sum(len(texts[p]) for p in ids)

    with open(out_dir / "queries.jsonl", "w", encoding="utf-8") as f:
        for q, toks in zip(picked, qseg):
            row = queries[q]
            f.write(json.dumps({"query_id": q, "text": row["text"], "bucket": row.get("bucket", "?"), "source": next(iter(relevant[q])).split("-", 1)[0],
                                "relevant": sorted(relevant[q]), "tokens": toks}, ensure_ascii=False) + "\n")
    meta = {
        "manifest": {k: v for k, v in m.items() if not k.startswith("_")},
        "passages": len(ids), "dim": int(vectors.shape[1]), "queries": len(picked), "filter_queries": nf,
        "dev_questions_available": len(wanted), "seed": seed, "selectivity": {str(t): int(truth[f"filter_{t}_rows"][0]) for t in SELECTIVITY},
        "sources": {s: int(c) for s, c in zip(*np.unique([p.split("-", 1)[0] for p in ids], return_counts=True))},
        "corpus_chars": int(total_chars),
        "jieba": {"version": _JIEBA.__version__, "mode": "lcut_for_search", "wall_seconds_parallel": round(jieba_wall, 1), "workers": workers,
                  "single_process_seconds_estimate": round(per_char * total_chars, 1)},
        "truth_seconds": round(truth_s, 1), "prepare_seconds": round(time.perf_counter() - t_all, 1),
    }
    (out_dir / "meta.json").write_text(json.dumps(meta, ensure_ascii=False, indent=1), encoding="utf-8")
    print(json.dumps(meta, ensure_ascii=False, indent=1))
    return out_dir


class Vectors:
    """The passage vectors, read from their file a stretch of rows at a time.

    Not mapped into the process: every page of a mapped file that a worker touches counts as
    resident memory of that process, which is where the systems are measured. The comparison
    of 2026-12-02 did map it, so with 367,285 vectors of 1024 every load had the whole 1.5 GB
    of the file in its figure, and every query run with a vector channel the pages of the
    vectors its answers were checked against (105,000 of them, some 0.6 GB: what SQLite's
    run showed, which holds next to nothing itself)."""

    def __init__(self, path: Path):
        m = np.load(path, mmap_mode="r")        # for the header alone: shape, type, where the rows begin
        self.shape, self.dtype, self._at = m.shape, m.dtype, m.offset
        del m
        self._width = self.shape[1] * self.dtype.itemsize
        self._f = open(path, "rb")

    def __len__(self) -> int:
        return self.shape[0]

    def rows(self, lo: int, hi: int) -> np.ndarray:
        """Rows lo to hi (not included), read now; nothing of them is kept here."""
        if not 0 <= lo <= hi <= self.shape[0]:
            raise IndexError(f"rows {lo} to {hi} of {self.shape[0]}")
        self._f.seek(self._at + lo * self._width)
        return np.frombuffer(self._f.read((hi - lo) * self._width), dtype=self.dtype).reshape(hi - lo, self.shape[1])

    def __getitem__(self, i: int) -> np.ndarray:
        return self.rows(i, i + 1)[0]


class Data:
    """What a worker reads back."""

    def __init__(self, path: str):
        self.dir = Path(path)
        self.meta = json.loads((self.dir / "meta.json").read_text(encoding="utf-8"))
        self.dim = self.meta["dim"]
        self.queries = list(_read_jsonl(self.dir / "queries.jsonl"))
        self.qvec = np.load(self.dir / "queries.npy")
        self._corpus = None

    def corpus(self) -> list[dict]:
        if self._corpus is None:
            self._corpus = list(_read_jsonl(self.dir / "corpus.jsonl"))
        return self._corpus

    def vectors(self) -> Vectors:
        return Vectors(self.dir / "passages.npy")

    def tokens(self) -> list[str]:
        with open(self.dir / "tokens.txt", encoding="utf-8") as f:
            return [line.rstrip("\n") for line in f]

    def truth(self) -> dict:
        return dict(np.load(self.dir / "truth.npz"))

    def _index(self) -> None:
        """ids and buckets without the texts (the query phase must not hold the corpus)."""
        ids_path, b_path = self.dir / "ids.txt", self.dir / "buckets.npy"
        if not ids_path.exists() or not b_path.exists():
            corpus = self.corpus()
            ids_path.write_text("".join(row["id"] + "\n" for row in corpus), encoding="utf-8")
            np.save(b_path, np.array([row["bucket"] for row in corpus], dtype=np.int32))

    def ids(self) -> list[str]:
        self._index()
        return (self.dir / "ids.txt").read_text(encoding="utf-8").split()

    def buckets(self) -> np.ndarray:
        self._index()
        return np.load(self.dir / "buckets.npy")
