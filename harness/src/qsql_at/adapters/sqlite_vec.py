"""SQLite + sqlite-vec + FTS5: the common embedded stack (spec §8).

The application keeps the base table, the FTS5 index and the vec0 index in sync inside one
SQLite transaction; this adapter plays that application. Filters and ACL go through
`rowid IN (subquery)`, which vec0 applies before choosing the k nearest (exact brute force).
"""

from __future__ import annotations

import re
import sqlite3
import time
from pathlib import Path

import numpy as np
import sqlite_vec

from .. import filters as flt
from ..adapter import Adapter
from ..types import Document, Hit, Query, SearchResult, Unsupported

_ANALYZER = re.compile(r"^[A-Za-z0-9_ ]+$")
_ACL = "c.doc_id IN (SELECT a.doc_id FROM doc_acl a JOIN membership m ON m.grp = a.grp WHERE m.principal = ?)"


def _blob(v) -> bytes:
    return np.asarray(v, dtype="<f4").tobytes()


def _fts_or(text: str) -> str:
    """Disjunctive query: each whitespace-separated piece becomes a quoted FTS5 phrase."""
    return " OR ".join('"' + p.replace('"', '""') + '"' for p in text.split())


class SqliteVecAdapter(Adapter):
    name = "sqlite-vec"

    def _merge(self, config: dict) -> dict:
        return {"lexical_analyzer": "unicode61", "journal_mode": "wal", **self.preset, **config}

    def setup(self, config: dict) -> None:
        self.cfg = self._merge(config)
        path = Path(self.cfg["path"])
        path.parent.mkdir(parents=True, exist_ok=True)
        for p in (path, Path(f"{path}-wal"), Path(f"{path}-shm")):
            p.unlink(missing_ok=True)
        self._connect()
        self._create_schema()

    def open(self, config: dict) -> None:
        self.cfg = self._merge(config)
        self._connect()

    def teardown(self) -> None:
        for c in (getattr(self, "w", None), getattr(self, "r", None)):
            if c is not None:
                c.close()

    def _conn(self) -> sqlite3.Connection:
        c = sqlite3.connect(self.cfg["path"], isolation_level=None, check_same_thread=False)
        c.enable_load_extension(True)
        sqlite_vec.load(c)
        c.enable_load_extension(False)
        c.execute("PRAGMA busy_timeout = 10000")
        return c

    def _connect(self) -> None:
        self.w = self._conn()
        self.w.execute(f"PRAGMA journal_mode = {self.cfg['journal_mode']}")
        self.r = self._conn()   # separate reader: must never see uncommitted writes
        self._attrs = list(self.cfg.get("attr_schema", {}).items())
        self._in_txn = False
        self._commits = 0

    def _create_schema(self) -> None:
        analyzer = self.cfg["lexical_analyzer"]
        if not _ANALYZER.match(analyzer):
            raise ValueError(f"bad analyzer name {analyzer!r}")
        cols = "".join(f', "{n}" {"INTEGER" if t == "int" else "TEXT"} NOT NULL' for n, t in self._attrs)
        self.w.executescript(f"""
            CREATE TABLE docs(doc_id TEXT PRIMARY KEY, version INTEGER NOT NULL, tenant TEXT NOT NULL);
            CREATE TABLE chunks(
                id INTEGER PRIMARY KEY AUTOINCREMENT, chunk_id TEXT NOT NULL UNIQUE, doc_id TEXT NOT NULL,
                version INTEGER NOT NULL, ordinal INTEGER NOT NULL, tenant TEXT NOT NULL{cols}, body TEXT NOT NULL);
            CREATE INDEX chunks_doc ON chunks(doc_id);
            CREATE INDEX chunks_tenant ON chunks(tenant);
            CREATE TABLE doc_acl(doc_id TEXT NOT NULL, grp TEXT NOT NULL, PRIMARY KEY(doc_id, grp)) WITHOUT ROWID;
            CREATE INDEX doc_acl_grp ON doc_acl(grp, doc_id);
            CREATE TABLE membership(principal TEXT NOT NULL, grp TEXT NOT NULL, PRIMARY KEY(principal, grp)) WITHOUT ROWID;
            CREATE VIRTUAL TABLE chunks_fts USING fts5(body, tokenize='{analyzer}');
            CREATE VIRTUAL TABLE chunks_vec USING vec0(embedding float[{int(self.cfg['dim'])}]);
        """)
        for n, _ in self._attrs:
            self.w.execute(f'CREATE INDEX "chunks_{n}" ON chunks("{n}")')

    def info(self) -> dict:
        return {
            "system": "SQLite + sqlite-vec + FTS5",
            "versions": {"sqlite": sqlite3.sqlite_version, "sqlite_vec": self.r.execute("SELECT vec_version()").fetchone()[0]},
            "config": {
                "lexical_analyzer": self.cfg["lexical_analyzer"],
                "journal_mode": self.w.execute("PRAGMA journal_mode").fetchone()[0],
                "synchronous": self.w.execute("PRAGMA synchronous").fetchone()[0],
                "dense": "vec0 brute force, L2",
                "filters_and_acl": "rowid IN (subquery) inside the vec0 KNN query; ACL via doc_acl x membership",
                "lexical": "FTS5 bm25, disjunctive (OR of quoted pieces)",
            },
        }

    def capabilities(self) -> list[str]:
        return ["txn", "lexical", "bm25", "dense", "filters", "acl", "scan", "reopen", "exact_dense", "embedded"]

    def analyzer_variants(self) -> list[str]:
        return ["unicode61", "trigram"]

    # ---- writes ----
    def begin(self) -> None:
        if self._in_txn:
            raise RuntimeError("nested transaction")
        self.w.execute("BEGIN IMMEDIATE")
        self._in_txn = True

    def commit(self) -> dict:
        self.w.execute("COMMIT")
        self._in_txn = False
        self._commits += 1
        return {"commit": self._commits}

    def rollback(self) -> None:
        self.w.execute("ROLLBACK")
        self._in_txn = False

    def _need_txn(self) -> None:
        if not self._in_txn:
            raise RuntimeError("write outside a transaction")

    def _drop_chunks(self, doc_id: str) -> None:
        ids = [(r[0],) for r in self.w.execute("SELECT id FROM chunks WHERE doc_id = ?", (doc_id,))]
        if ids:
            self.w.executemany("DELETE FROM chunks_fts WHERE rowid = ?", ids)
            self.w.executemany("DELETE FROM chunks_vec WHERE rowid = ?", ids)
            self.w.execute("DELETE FROM chunks WHERE doc_id = ?", (doc_id,))

    def put_document(self, doc: Document) -> None:
        self._need_txn()
        self._drop_chunks(doc.doc_id)
        self.w.execute(
            "INSERT INTO docs(doc_id, version, tenant) VALUES (?, ?, ?) "
            "ON CONFLICT(doc_id) DO UPDATE SET version = excluded.version, tenant = excluded.tenant",
            (doc.doc_id, doc.version, doc.tenant),
        )
        self.w.execute("DELETE FROM doc_acl WHERE doc_id = ?", (doc.doc_id,))
        self.w.executemany("INSERT INTO doc_acl(doc_id, grp) VALUES (?, ?)", [(doc.doc_id, g) for g in sorted(set(doc.acl))])
        names = [n for n, _ in self._attrs]
        cols = "".join(f', "{n}"' for n in names)
        marks = ", ".join(["?"] * (6 + len(names)))
        sql = f"INSERT INTO chunks(chunk_id, doc_id, version, ordinal, tenant{cols}, body) VALUES ({marks})"
        for c in doc.chunks:
            values = (doc.chunk_id(c.ordinal), doc.doc_id, doc.version, c.ordinal, doc.tenant, *[doc.attrs[n] for n in names], c.text)
            rid = self.w.execute(sql, values).lastrowid
            self.w.execute("INSERT INTO chunks_fts(rowid, body) VALUES (?, ?)", (rid, c.text))
            self.w.execute("INSERT INTO chunks_vec(rowid, embedding) VALUES (?, ?)", (rid, _blob(c.vector)))

    def delete_document(self, doc_id: str) -> None:
        self._need_txn()
        self._drop_chunks(doc_id)
        self.w.execute("DELETE FROM docs WHERE doc_id = ?", (doc_id,))
        self.w.execute("DELETE FROM doc_acl WHERE doc_id = ?", (doc_id,))

    def grant(self, doc_id: str, group: str) -> None:
        self._need_txn()
        self.w.execute("INSERT OR IGNORE INTO doc_acl(doc_id, grp) VALUES (?, ?)", (doc_id, group))

    def revoke(self, doc_id: str, group: str) -> None:
        self._need_txn()
        self.w.execute("DELETE FROM doc_acl WHERE doc_id = ? AND grp = ?", (doc_id, group))

    def set_membership(self, principal: str, groups: list[str]) -> None:
        self._need_txn()
        self.w.execute("DELETE FROM membership WHERE principal = ?", (principal,))
        self.w.executemany("INSERT INTO membership(principal, grp) VALUES (?, ?)", [(principal, g) for g in sorted(set(groups))])

    # ---- reads ----
    def _column(self, name: str) -> str:
        if name == "tenant" or any(name == n for n, _ in self._attrs):
            return f'c."{name}"'
        raise ValueError(f"unknown field {name!r}")

    def _candidates(self, q: Query) -> tuple[str, list]:
        conds, params = [], []
        if q.filters:
            s, p = flt.to_sql(q.filters, self._column, "?")
            conds.append(s)
            params += p
        if q.principal is not None:
            conds.append(_ACL)
            params.append(q.principal)
        if not conds:
            return "", []
        return "SELECT c.id FROM chunks c WHERE " + " AND ".join(conds), params

    def search(self, q: Query) -> SearchResult:
        sub, params = self._candidates(q)
        if q.channel == "dense":
            where = f" AND rowid IN ({sub})" if sub else ""
            sql = (
                f"WITH knn AS (SELECT rowid AS rid, distance FROM chunks_vec WHERE embedding MATCH ? AND k = ?{where}) "
                "SELECT c.chunk_id, c.doc_id, c.version, knn.distance FROM knn LEFT JOIN chunks c ON c.id = knn.rid "
                "ORDER BY knn.distance, c.chunk_id"
            )
            args = [_blob(q.vector), q.k, *params]
            strategy = "vec0 brute-force KNN" + (" over rowid IN (filter/ACL subquery)" if sub else "")
        elif q.channel == "lexical":
            expr = _fts_or(q.text or "")
            if not expr:
                return SearchResult([])
            where = f" AND chunks_fts.rowid IN ({sub})" if sub else ""
            sql = (
                "SELECT c.chunk_id, c.doc_id, c.version, -bm25(chunks_fts) FROM chunks_fts "
                f"LEFT JOIN chunks c ON c.id = chunks_fts.rowid WHERE chunks_fts MATCH ?{where} "
                "ORDER BY bm25(chunks_fts), c.chunk_id LIMIT ?"
            )
            args = [expr, *params, q.k]
            strategy = "FTS5 MATCH + bm25" + (" over rowid IN (filter/ACL subquery)" if sub else "")
        else:
            raise Unsupported(f"channel {q.channel}")
        t0 = time.perf_counter()
        rows = self.r.execute(sql, args).fetchall()
        elapsed = (time.perf_counter() - t0) * 1000
        hits = [Hit(cid, did, ver, float(score)) for cid, did, ver, score in rows]
        return SearchResult(hits, elapsed, strategy=strategy if q.explain else None)

    def scan(self, channel: str) -> list[tuple]:
        if channel == "acl":
            return [tuple(r) for r in self.r.execute("SELECT doc_id, grp FROM doc_acl")]
        if channel == "base":
            return [tuple(r) for r in self.r.execute("SELECT chunk_id, doc_id, version FROM chunks")]
        table = {"lexical": "chunks_fts", "dense": "chunks_vec"}[channel]
        rows = self.r.execute(f"SELECT x.rowid, c.chunk_id, c.doc_id, c.version FROM {table} x LEFT JOIN chunks c ON c.id = x.rowid")
        return [(cid if cid is not None else f"<orphan {channel} rowid={rid}>", did, ver) for rid, cid, did, ver in rows]

    def probe_analyzer(self, name: str) -> None:
        if not _ANALYZER.match(name):
            raise ValueError(f"bad analyzer name {name!r}")
        try:
            self.w.execute(f"CREATE VIRTUAL TABLE temp.qsql_probe USING fts5(body, tokenize='{name}')")
        finally:
            self.w.execute("DROP TABLE IF EXISTS temp.qsql_probe")
