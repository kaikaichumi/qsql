"""The systems of the comparison, each set up the way its documentation shows ("default") and,
where a knowledgeable user would change something for Chinese text or for speed, a second
time with that change ("tuned"). Every system gets the same rows, the same unit vectors and
the same questions; what differs is only how the system is used.

A row is (i, id, source, bucket, text, tokens, vector); `tokens` is the jieba segmentation
(space separated) and only variants that index it look at it. Searches return [(id, score)]
best first. `t` is a filter: only rows with bucket < t qualify.

Hybrid retrieval is reciprocal rank fusion (k = 60) of the two top-100 lists everywhere: the
system's own when it has one (Qsql `fusion => rrf(60)`, LanceDB's default reranker), the
application's otherwise (what the sqlite-vec and DuckDB guides do).
"""

from __future__ import annotations

import json
import os
import re
import shutil
import time
from collections import defaultdict
from pathlib import Path

import numpy as np

RRF_K = 60
WINDOW = 100
BATCH = 5000


def rrf(lists: list[list[tuple[str, float]]], depth: int = WINDOW) -> list[tuple[str, float]]:
    score: dict[str, float] = defaultdict(float)
    for ranked in lists:
        for rank, (d, _) in enumerate(ranked, start=1):
            score[d] += 1.0 / (RRF_K + rank)
    return sorted(score.items(), key=lambda x: (-x[1], x[0]))[:depth]


def disk_bytes(path: Path) -> int:
    """A file plus its siblings with the same name and a suffix (-wal, -shm, -journal, .wal), or
    everything under a directory."""
    path = Path(path)
    if path.is_dir():
        return sum(f.stat().st_size for f in path.rglob("*") if f.is_file())
    total = 0
    for f in path.parent.glob(path.name + "*"):
        if f.is_file():
            total += f.stat().st_size
    return total


def remove(path: Path) -> None:
    path = Path(path)
    if path.is_dir():
        shutil.rmtree(path)
    for f in path.parent.glob(path.name + "*"):
        if f.is_file():
            f.unlink()
        elif f.is_dir():
            shutil.rmtree(f)


class System:
    name = "?"
    label = "?"
    variant = "default"
    needs_tokens = False
    transactions = False      # several writes commit or roll back together
    suffix = ""               # file name suffix of the store
    channels: tuple[str, ...] = ("lexical", "dense", "hybrid")
    has_vectors = True        # the store holds vectors (the after-write probes look at them)

    def __init__(self, variant: str = "default"):
        self.variant = variant

    def store(self, work: Path) -> Path:
        return work / f"{self.name}-{self.variant}{self.suffix}"

    def notes(self) -> list[str]:
        return []

    # hybrid by the application, for systems without their own
    def hybrid(self, q: dict, vec: np.ndarray, k: int, t: int | None) -> list[tuple[str, float]]:
        return rrf([self.lexical(q, WINDOW, t), self.dense(vec, WINDOW, t)])[:k]

    # the probes of what a query sees right after a write use these
    def begin(self) -> None:
        raise NotImplementedError

    def commit(self) -> None:
        raise NotImplementedError

    def rollback(self) -> None:
        raise NotImplementedError

    def other_sees(self, pid: str) -> bool | None:
        """Whether a second connection, in the middle of this one's transaction, sees the row."""
        return None


# --------------------------------------------------------------------------------------------
class QsqlSystem(System):
    name = "qsql"
    label = "Qsql"
    transactions = True
    suffix = ".qsql"
    channels = ("lexical", "dense", "hybrid", "hybrid_linear", "dense_approx")

    # "default" is what qsql.connect gives when no budget is named: since 0.14.0 a gibibyte,
    # or a quarter of the machine's memory if that is less. "unlimited" asks for no budget.
    # (The comparison of 2026-12-02 ran 0.13.0, whose default was no budget: its
    # qsql:default is today's qsql:unlimited, and its qsql:budget, a gibibyte named,
    # today's qsql:default.)
    BUDGETS = {"default": None, "unlimited": "unlimited"}

    def _connect(self, path):
        import qsql

        return qsql.connect(str(path), memory_budget=self.BUDGETS[self.variant])

    def create(self, path: Path, dim: int) -> None:
        remove(path)
        self.db = self._connect(path)
        self.db.execute(f"CREATE TABLE passages (id TEXT PRIMARY KEY, source TEXT NOT NULL, bucket INTEGER NOT NULL, body TEXT, emb VECTOR({dim}))")
        self.db.execute("CREATE RETRIEVAL INDEX p_ri ON passages (body) VECTOR emb FILTER (source, bucket)")

    def load(self, rows: list) -> None:
        self.db.executemany("INSERT INTO passages VALUES (?, ?, ?, ?, ?)", [(r[1], r[2], r[3], r[4], r[6]) for r in rows])

    def finish(self) -> None:
        pass

    def close(self) -> None:
        self.db.close()

    def open(self, path: Path, dim: int) -> None:
        self.db = self._connect(path)

    def info(self) -> dict:
        import qsql

        ix = next(r for r in self.db.retrieval_indexes() if r["name"] == "p_ri")
        return {"versions": {"qsql": qsql.__version__}, "config": {
            "schema": "CREATE TABLE passages (id TEXT PRIMARY KEY, source TEXT, bucket INTEGER, body TEXT, emb VECTOR(1024)); "
                      "CREATE RETRIEVAL INDEX p_ri ON passages (body) VECTOR emb FILTER (source, bucket)",
            "analyzer": ix.get("analyzer"), "load": f"executemany, {BATCH} rows per call (one transaction each)",
            "dense": "exact by default; dense_approx = FETCH APPROX FIRST k ROWS ONLY", "hybrid": "fusion => rrf(60), window => 100; hybrid_linear = the default fusion (linear, lexical weight 0.5)",
            "memory_budget": self._budget()}}

    def _budget(self) -> str:
        b = self.db.status()["storage"]["memory_budget"]
        return ("unlimited" if b is None else f"{b / 2**20:.0f} MiB") + (" (the default)" if self.variant == "default" else "")

    def _where(self, t):
        return "" if t is None else f" WHERE bucket < {int(t)}"

    def lexical(self, q, k, t):
        return [tuple(r) for r in self.db.execute(f"SELECT id, score FROM retrieve(p_ri, mode => 'lexical', text => ?){self._where(t)} LIMIT {int(k)}", (q["text"],))]

    def dense(self, vec, k, t):
        return [tuple(r) for r in self.db.execute(f"SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?){self._where(t)} LIMIT {int(k)}", (vec,))]

    def dense_approx(self, vec, k, t):
        return [tuple(r) for r in self.db.execute(f"SELECT id, score FROM retrieve(p_ri, mode => 'dense', vector => ?){self._where(t)} FETCH APPROX FIRST {int(k)} ROWS ONLY", (vec,))]

    def hybrid(self, q, vec, k, t):
        return [tuple(r) for r in self.db.execute(
            f"SELECT id, score FROM retrieve(p_ri, mode => 'hybrid', text => ?, vector => ?, fusion => rrf(60), window => {WINDOW}){self._where(t)} LIMIT {int(k)}", (q["text"], vec))]

    def hybrid_linear(self, q, vec, k, t):
        return [tuple(r) for r in self.db.execute(
            f"SELECT id, score FROM retrieve(p_ri, mode => 'hybrid', text => ?, vector => ?, window => {WINDOW}){self._where(t)} LIMIT {int(k)}", (q["text"], vec))]

    # probes
    def put(self, r):
        self.db.execute("INSERT INTO passages VALUES (?, ?, ?, ?, ?)", (r[1], r[2], r[3], r[4], r[6]))

    def replace(self, r):
        self.db.execute("UPDATE passages SET body = ?, emb = ? WHERE id = ?", (r[4], r[6], r[1]))

    def delete(self, pid):
        self.db.execute("DELETE FROM passages WHERE id = ?", (pid,))

    def begin(self):
        self._txn = self.db.transaction()
        self._txn.__enter__()

    def commit(self):
        self._txn.__exit__(None, None, None)

    def rollback(self):
        self._txn.__exit__(RuntimeError, RuntimeError("rollback"), None)

    def other_sees(self, pid):
        import threading

        box = {}

        def look():
            box["n"] = self.db.execute("SELECT count(*) FROM passages WHERE id = ?", (pid,)).scalar()

        th = threading.Thread(target=look)
        th.start()
        th.join(30)
        return bool(box.get("n"))


# --------------------------------------------------------------------------------------------
_PIECE = re.compile(r"[^\W_]+", re.UNICODE)   # runs of letters and digits (CJK included)


def _quote(s: str) -> str:
    return '"' + s.replace('"', '""') + '"'


class SqliteSystem(System):
    """SQLite + FTS5 + sqlite-vec, the application keeping the three in one transaction.

    default: FTS5 with its default tokenizer (unicode61), the question as the query (each
             whitespace-separated piece a phrase, OR'ed); vec0 brute force with the filter
             column as a vec0 metadata column (filtered inside the KNN scan).
    trigram: FTS5's trigram tokenizer, the query an OR of the question's trigrams (full text only).
    jieba:   passages and questions segmented by jieba first, the tokens indexed by unicode61
             in a contentless table, the query an OR of the question's tokens; WAL journal.
    """

    name = "sqlite"
    label = "SQLite + FTS5 + sqlite-vec"
    transactions = True
    suffix = ".sqlite"

    def __init__(self, variant="default"):
        super().__init__(variant)
        self.needs_tokens = variant == "jieba"
        if variant == "trigram":
            self.channels = ("lexical",)
            self.has_vectors = False
        elif variant == "jieba":
            # the vector table and its queries are the default variant's, so is every dense
            # answer and timing (an exact scan, ~1 s a query); measured once, under "default"
            self.channels = ("lexical", "hybrid")

    def _conn(self, path):
        import sqlite3

        import sqlite_vec

        c = sqlite3.connect(str(path), isolation_level=None, check_same_thread=False)
        c.enable_load_extension(True)
        sqlite_vec.load(c)
        c.enable_load_extension(False)
        c.execute("PRAGMA busy_timeout = 10000")
        if self.variant == "jieba":
            c.execute("PRAGMA journal_mode = wal")
        return c

    def create(self, path, dim):
        remove(path)
        self.path = path
        self.c = self._conn(path)
        if self.variant == "default":
            fts = "CREATE VIRTUAL TABLE passages_fts USING fts5(body, content='passages', content_rowid='id')"
        elif self.variant == "trigram":
            fts = "CREATE VIRTUAL TABLE passages_fts USING fts5(body, content='passages', content_rowid='id', tokenize='trigram')"
        else:
            fts = "CREATE VIRTUAL TABLE passages_fts USING fts5(body, content='', contentless_delete=1)"
        vec = "" if self.variant == "trigram" else f"CREATE VIRTUAL TABLE passages_vec USING vec0(embedding float[{dim}], bucket integer);"
        self.c.executescript(f"""
            CREATE TABLE passages(id INTEGER PRIMARY KEY, pid TEXT NOT NULL UNIQUE, source TEXT NOT NULL, bucket INTEGER NOT NULL, body TEXT NOT NULL);
            CREATE INDEX passages_bucket ON passages(bucket);
            {fts};
            {vec}
        """)

    def _insert(self, rows):
        self.c.executemany("INSERT INTO passages(id, pid, source, bucket, body) VALUES (?, ?, ?, ?, ?)", [(r[0] + 1, r[1], r[2], r[3], r[4]) for r in rows])
        self.c.executemany("INSERT INTO passages_fts(rowid, body) VALUES (?, ?)", [(r[0] + 1, r[5] if self.variant == "jieba" else r[4]) for r in rows])
        if self.variant != "trigram":
            self.c.executemany("INSERT INTO passages_vec(rowid, embedding, bucket) VALUES (?, ?, ?)",
                               [(r[0] + 1, np.asarray(r[6], dtype="<f4").tobytes(), r[3]) for r in rows])

    def load(self, rows):
        self.c.execute("BEGIN")
        self._insert(rows)
        self.c.execute("COMMIT")

    def finish(self):
        pass

    def close(self):
        self.c.close()

    def open(self, path, dim):
        self.path = path
        self.c = self._conn(path)

    def info(self):
        import sqlite3

        return {"versions": {"sqlite": sqlite3.sqlite_version, "sqlite_vec": self.c.execute("SELECT vec_version()").fetchone()[0]},
                "config": {"variant": self.variant, "fts5_tokenizer": {"default": "unicode61 (default)", "trigram": "trigram", "jieba": "unicode61 over jieba tokens"}[self.variant],
                           "fts5_content": "external content (the passages table)" if self.variant != "jieba" else "contentless (content='', contentless_delete=1)",
                           "dense": "vec0 brute force (sqlite-vec has no ANN index), filter as vec0 metadata column" if self.variant != "trigram" else None,
                           "journal_mode": self.c.execute("PRAGMA journal_mode").fetchone()[0], "load": f"{BATCH} rows per transaction"}}

    def _match(self, q):
        if self.variant == "jieba":
            toks = list(dict.fromkeys(q["tokens"].split()))
            return " OR ".join(_quote(x) for x in toks)
        if self.variant == "trigram":
            grams = []
            for piece in _PIECE.findall(q["text"]):
                grams += [piece[i:i + 3] for i in range(len(piece) - 2)]
            return " OR ".join(_quote(x) for x in dict.fromkeys(grams))
        return " OR ".join(_quote(p) for p in q["text"].split())

    def lexical(self, q, k, t):
        expr = self._match(q)
        if not expr:
            return []
        flt = "" if t is None else f" AND p.bucket < {int(t)}"
        rows = self.c.execute(
            f"SELECT p.pid, -bm25(passages_fts) FROM passages_fts JOIN passages p ON p.id = passages_fts.rowid "
            f"WHERE passages_fts MATCH ?{flt} ORDER BY bm25(passages_fts), p.pid LIMIT {int(k)}", (expr,)).fetchall()
        return [tuple(r) for r in rows]

    def dense(self, vec, k, t):
        flt = "" if t is None else f" AND bucket < {int(t)}"
        rows = self.c.execute(
            f"WITH knn AS (SELECT rowid AS rid, distance FROM passages_vec WHERE embedding MATCH ? AND k = {int(k)}{flt}) "
            "SELECT p.pid, knn.distance FROM knn JOIN passages p ON p.id = knn.rid ORDER BY knn.distance, p.pid",
            (np.asarray(vec, dtype="<f4").tobytes(),)).fetchall()
        return [tuple(r) for r in rows]

    # probes
    def put(self, r):
        own = not self.c.in_transaction
        if own:
            self.c.execute("BEGIN")
        self._insert([r])
        if own:
            self.c.execute("COMMIT")

    def replace(self, r):
        self.c.execute("BEGIN")
        rid, body = self.c.execute("SELECT id, body FROM passages WHERE pid = ?", (r[1],)).fetchone()
        if self.variant == "jieba":
            self.c.execute("DELETE FROM passages_fts WHERE rowid = ?", (rid,))
        else:
            self.c.execute("INSERT INTO passages_fts(passages_fts, rowid, body) VALUES ('delete', ?, ?)", (rid, body))
        self.c.execute("UPDATE passages SET body = ? WHERE id = ?", (r[4], rid))
        self.c.execute("INSERT INTO passages_fts(rowid, body) VALUES (?, ?)", (rid, r[5] if self.variant == "jieba" else r[4]))
        if self.variant != "trigram":
            self.c.execute("UPDATE passages_vec SET embedding = ? WHERE rowid = ?", (np.asarray(r[6], dtype="<f4").tobytes(), rid))
        self.c.execute("COMMIT")

    def delete(self, pid):
        self.c.execute("BEGIN")
        rid, body = self.c.execute("SELECT id, body FROM passages WHERE pid = ?", (pid,)).fetchone()
        if self.variant == "jieba":
            self.c.execute("DELETE FROM passages_fts WHERE rowid = ?", (rid,))
        else:
            self.c.execute("INSERT INTO passages_fts(passages_fts, rowid, body) VALUES ('delete', ?, ?)", (rid, body))
        if self.variant != "trigram":
            self.c.execute("DELETE FROM passages_vec WHERE rowid = ?", (rid,))
        self.c.execute("DELETE FROM passages WHERE id = ?", (rid,))
        self.c.execute("COMMIT")

    def begin(self):
        self.c.execute("BEGIN")

    def commit(self):
        self.c.execute("COMMIT")

    def rollback(self):
        self.c.execute("ROLLBACK")

    def other_sees(self, pid):
        other = self._conn(self.path)
        try:
            return other.execute("SELECT count(*) FROM passages WHERE pid = ?", (pid,)).fetchone()[0] > 0
        finally:
            other.close()


# --------------------------------------------------------------------------------------------
class DuckdbSystem(System):
    """DuckDB with its fts and vss extensions.

    default: the fts extension with its default settings over the text, exact dense search
             (array_cosine_distance, no index).
    tuned:   fts over the jieba tokens (no stemmer, no stop words, punctuation ignored), and an
             HNSW index (vss defaults, metric cosine; persistence is an experimental setting).
    The fts index is a snapshot: rows written after PRAGMA create_fts_index are not in it.
    """

    name = "duckdb"
    label = "DuckDB (fts + vss)"
    transactions = True
    suffix = ".duckdb"

    def __init__(self, variant="default"):
        super().__init__(variant)
        self.needs_tokens = variant == "tuned"

    def _conn(self, path):
        import duckdb

        c = duckdb.connect(str(path))
        for ext in ("fts", "vss"):
            c.execute(f"INSTALL {ext}")
            c.execute(f"LOAD {ext}")
        if self.variant == "tuned":
            c.execute("SET hnsw_enable_experimental_persistence = true")
        return c

    def create(self, path, dim):
        remove(path)
        self.path, self.dim = path, dim
        self.c = self._conn(path)
        seg = ", body_seg VARCHAR" if self.variant == "tuned" else ""
        self.c.execute(f"CREATE TABLE passages (id INTEGER PRIMARY KEY, pid VARCHAR NOT NULL, source VARCHAR NOT NULL, bucket INTEGER NOT NULL, body VARCHAR NOT NULL{seg}, emb FLOAT[{dim}])")

    def _arrow(self, rows):
        import pyarrow as pa

        vec = np.ascontiguousarray(np.stack([np.asarray(r[6], dtype=np.float32) for r in rows]))
        cols = {"id": pa.array([r[0] + 1 for r in rows], pa.int32()), "pid": [r[1] for r in rows], "source": [r[2] for r in rows],
                "bucket": pa.array([r[3] for r in rows], pa.int32()), "body": [r[4] for r in rows]}
        if self.variant == "tuned":
            cols["body_seg"] = [r[5] for r in rows]
        cols["emb"] = pa.FixedSizeListArray.from_arrays(pa.array(vec.ravel()), self.dim)
        return pa.table(cols)

    def load(self, rows):
        batch = self._arrow(rows)  # noqa: F841 (read by DuckDB's replacement scan)
        self.c.execute("INSERT INTO passages SELECT * FROM batch")

    def _fts(self):
        if self.variant == "tuned":
            self.c.execute("PRAGMA create_fts_index('passages', 'id', 'body_seg', stemmer = 'none', stopwords = 'none', "
                           "ignore = '[\\s\\p{P}\\p{S}]+', strip_accents = 0, lower = 1, overwrite = 1)")
        else:
            self.c.execute("PRAGMA create_fts_index('passages', 'id', 'body', overwrite = 1)")

    def finish(self):
        self._fts()
        if self.variant == "tuned":
            self.c.execute("CREATE INDEX passages_hnsw ON passages USING HNSW (emb) WITH (metric = 'cosine')")
        self.c.execute("CHECKPOINT")

    def close(self):
        self.c.close()

    def open(self, path, dim):
        self.path, self.dim = path, dim
        self.c = self._conn(path)

    def info(self):
        import duckdb

        exts = {n: v for n, v in self.c.execute("SELECT extension_name, extension_version FROM duckdb_extensions() WHERE extension_name IN ('fts', 'vss')").fetchall()}
        return {"versions": {"duckdb": duckdb.__version__, **{f"{k}_extension": v for k, v in exts.items()}},
                "config": {"variant": self.variant,
                           "fts": "PRAGMA create_fts_index defaults (porter stemmer, english stop words, ignore '(\\.|[^a-z])+', lower)" if self.variant == "default"
                           else "over jieba tokens: stemmer none, stopwords none, ignore punctuation and symbols",
                           "dense": "exact: ORDER BY array_cosine_distance LIMIT k (no index)" if self.variant == "default"
                           else "HNSW (vss defaults M=16, ef_construction=128, ef_search=64; metric cosine; hnsw_enable_experimental_persistence)",
                           "load": f"INSERT ... SELECT from an Arrow table of {BATCH} rows"}}

    def lexical(self, q, k, t):
        text = q["tokens"] if self.variant == "tuned" else q["text"]
        flt = "" if t is None else f" AND bucket < {int(t)}"
        rows = self.c.execute(
            f"SELECT pid, score FROM (SELECT pid, bucket, fts_main_passages.match_bm25(id, ?) AS score FROM passages) sq "
            f"WHERE score IS NOT NULL{flt} ORDER BY score DESC, pid LIMIT {int(k)}", [text]).fetchall()
        return [tuple(r) for r in rows]

    def dense(self, vec, k, t):
        flt = "" if t is None else f" WHERE bucket < {int(t)}"
        rows = self.c.execute(
            f"SELECT pid, array_cosine_distance(emb, ?::FLOAT[{self.dim}]) AS d FROM passages{flt} ORDER BY d LIMIT {int(k)}",
            [np.asarray(vec, dtype=np.float32).tolist()]).fetchall()
        return [tuple(r) for r in rows]

    # probes
    def put(self, r):
        self.load([r])

    def replace(self, r):
        self.c.execute(f"UPDATE passages SET body = ?, emb = ?::FLOAT[{self.dim}] WHERE pid = ?", [r[4], np.asarray(r[6], dtype=np.float32).tolist(), r[1]])

    def delete(self, pid):
        self.c.execute("DELETE FROM passages WHERE pid = ?", [pid])

    def begin(self):
        self.c.execute("BEGIN TRANSACTION")

    def commit(self):
        self.c.execute("COMMIT")

    def rollback(self):
        self.c.execute("ROLLBACK")

    def other_sees(self, pid):
        other = self.c.cursor()   # another connection to the same database
        try:
            return other.execute("SELECT count(*) FROM passages WHERE pid = ?", [pid]).fetchone()[0] > 0
        finally:
            other.close()


# --------------------------------------------------------------------------------------------
class LancedbSystem(System):
    """LanceDB (embedded, a directory of Lance files).

    default: what the quickstart does: a table, a full-text index with the default tokenizer
             (simple), vector search without an index (exact flat scan), hybrid with the default
             reranker (RRF).
    tuned:   the full-text index with the ICU tokenizer (dictionary word breaking for Chinese),
             an IVF_PQ vector index (defaults, metric cosine) queried with refine_factor 10.
    """

    name = "lancedb"
    label = "LanceDB"
    transactions = False

    def __init__(self, variant="default"):
        super().__init__(variant)
        if variant == "tuned":
            # its other fusion, the counterpart of Qsql's default (linear, equal weights)
            self.channels = ("lexical", "dense", "hybrid", "hybrid_linear")

    def create(self, path, dim):
        import lancedb

        remove(path)
        self.path, self.dim = path, dim
        self.db = lancedb.connect(str(path))
        self.tbl = None

    def _arrow(self, rows):
        import pyarrow as pa

        vec = np.ascontiguousarray(np.stack([np.asarray(r[6], dtype=np.float32) for r in rows]))
        return pa.table({"id": [r[1] for r in rows], "source": [r[2] for r in rows], "bucket": pa.array([r[3] for r in rows], pa.int32()),
                         "text": [r[4] for r in rows], "vector": pa.FixedSizeListArray.from_arrays(pa.array(vec.ravel()), self.dim)})

    def load(self, rows):
        if self.tbl is None:
            self.tbl = self.db.create_table("passages", data=self._arrow(rows))
        else:
            self.tbl.add(self._arrow(rows))

    def finish(self):
        if self.variant == "tuned":
            self.tbl.create_fts_index("text", base_tokenizer="icu", replace=True)
            self.tbl.create_index(metric="cosine", vector_column_name="vector", index_type="IVF_PQ")
        else:
            self.tbl.create_fts_index("text", replace=True)

    def close(self):
        self.tbl = None
        self.db = None

    def open(self, path, dim):
        import lancedb

        self.path, self.dim = path, dim
        self.db = lancedb.connect(str(path))
        self.tbl = self.db.open_table("passages")

    def info(self):
        import lancedb
        import pyarrow

        try:
            import lance
            lv = lance.__version__
        except ImportError:
            lv = None
        return {"versions": {"lancedb": lancedb.__version__, "pylance": lv, "pyarrow": pyarrow.__version__},
                "config": {"variant": self.variant,
                           "fts": "create_fts_index defaults (base_tokenizer simple, English)" if self.variant == "default" else "create_fts_index base_tokenizer='icu'",
                           "dense": "no vector index: exact flat scan, distance cosine" if self.variant == "default"
                           else "IVF_PQ (defaults), metric cosine, refine_factor 10",
                           "hybrid": "query_type='hybrid', default reranker (RRFReranker, k=60)"
                           + ("; hybrid_linear = LinearCombinationReranker(weight=0.5)" if self.variant == "tuned" else ""),
                           "index_calls": "create_fts_index / create_index(metric=...): deprecated aliases in 0.42 that build the same FTS / IvfPq configs",
                           "load": f"table.add of {BATCH} rows"}}

    def _hits(self, tbl, score_col, flip=False):
        ids = tbl.column("id").to_pylist()
        s = tbl.column(score_col).to_pylist()
        return [(i, (-x if flip else x)) for i, x in zip(ids, s)]

    def lexical(self, q, k, t):
        b = self.tbl.search(q["text"], query_type="fts").select(["id"]).limit(k)
        if t is not None:
            b = b.where(f"bucket < {int(t)}", prefilter=True)
        return self._hits(b.to_arrow(), "_score")

    def _vector(self, b):
        b = b.distance_type("cosine")
        if self.variant == "tuned":
            b = b.refine_factor(10)
        return b

    def dense(self, vec, k, t):
        b = self._vector(self.tbl.search(np.asarray(vec, dtype=np.float32), query_type="vector")).select(["id"]).limit(k)
        if t is not None:
            b = b.where(f"bucket < {int(t)}", prefilter=True)
        return self._hits(b.to_arrow(), "_distance")

    def hybrid(self, q, vec, k, t):
        b = self.tbl.search(query_type="hybrid").vector(np.asarray(vec, dtype=np.float32)).text(q["text"]).select(["id"]).limit(k)
        b = b.distance_type("cosine")
        if self.variant == "tuned":
            b = b.refine_factor(10)
        if t is not None:
            b = b.where(f"bucket < {int(t)}", prefilter=True)
        return self._hits(b.to_arrow(), "_relevance_score")

    def hybrid_linear(self, q, vec, k, t):
        from lancedb.rerankers import LinearCombinationReranker

        b = self.tbl.search(query_type="hybrid").vector(np.asarray(vec, dtype=np.float32)).text(q["text"]).select(["id"]).limit(k)
        b = b.distance_type("cosine").refine_factor(10).rerank(LinearCombinationReranker(weight=0.5))
        if t is not None:
            b = b.where(f"bucket < {int(t)}", prefilter=True)
        return self._hits(b.to_arrow(), "_relevance_score")

    # probes
    def put(self, r):
        self.tbl.add(self._arrow([r]))

    def replace(self, r):
        self.tbl.update(where=f"id = '{r[1]}'", values={"text": r[4], "vector": np.asarray(r[6], dtype=np.float32).tolist()})

    def delete(self, pid):
        self.tbl.delete(f"id = '{pid}'")


# --------------------------------------------------------------------------------------------
class ChromaSystem(System):
    """Chroma (embedded PersistentClient). Dense only: the local build has no full-text ranking
    (its BM25 sparse index is a Chroma Cloud feature: "Sparse vector indexing is not enabled in
    local"); `where_document` is a substring filter, not a ranking. HNSW with the defaults."""

    name = "chroma"
    label = "Chroma"
    transactions = False
    channels = ("dense",)

    def create(self, path, dim):
        import chromadb

        remove(path)
        self.path = path
        self.client = chromadb.PersistentClient(path=str(path))
        self.col = self.client.create_collection("passages", embedding_function=None)
        self.max_batch = self.client.get_max_batch_size()

    def load(self, rows):
        for i in range(0, len(rows), self.max_batch):
            part = rows[i:i + self.max_batch]
            self.col.add(ids=[r[1] for r in part], embeddings=np.stack([np.asarray(r[6], dtype=np.float32) for r in part]),
                         metadatas=[{"source": r[2], "bucket": int(r[3])} for r in part], documents=[r[4] for r in part])

    def finish(self):
        pass

    def close(self):
        self.col = None
        self.client = None

    def open(self, path, dim):
        import chromadb

        self.path = path
        self.client = chromadb.PersistentClient(path=str(path))
        self.col = self.client.get_collection("passages", embedding_function=None)
        self.max_batch = self.client.get_max_batch_size()

    def info(self):
        import chromadb

        return {"versions": {"chromadb": chromadb.__version__},
                "config": {"dense": "HNSW, collection defaults (space l2, M=16, ef_construction=100, ef_search=100)", "lexical": "none in the local build",
                           "load": f"collection.add, batches of min({BATCH}, max_batch_size={self.max_batch if hasattr(self, 'max_batch') else '?'})"}}

    def dense(self, vec, k, t):
        kw = {} if t is None else {"where": {"bucket": {"$lt": int(t)}}}
        r = self.col.query(query_embeddings=np.asarray(vec, dtype=np.float32)[None, :], n_results=k, include=["distances"], **kw)
        return list(zip(r["ids"][0], r["distances"][0]))

    # probes
    def put(self, r):
        self.load([r])

    def replace(self, r):
        self.col.update(ids=[r[1]], embeddings=np.asarray(r[6], dtype=np.float32)[None, :], documents=[r[4]])

    def delete(self, pid):
        self.col.delete(ids=[pid])


SYSTEMS = {
    "qsql": (QsqlSystem, ("default", "unlimited")),
    "sqlite": (SqliteSystem, ("default", "trigram", "jieba")),
    "duckdb": (DuckdbSystem, ("default", "tuned")),
    "lancedb": (LancedbSystem, ("default", "tuned")),
    "chroma": (ChromaSystem, ("default",)),
}


def make(name: str, variant: str) -> System:
    cls, variants = SYSTEMS[name]
    if variant not in variants:
        raise ValueError(f"{name} has the variants {variants}")
    return cls(variant)
