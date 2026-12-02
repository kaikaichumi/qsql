"""PostgreSQL + pgvector + tsvector + RLS (spec §8).

Chunks carry text, tsvector and embedding in one row, so derivation is transactional by
construction. Document ACL is enforced by an RLS policy for a non-superuser role. The HNSW,
GIN and btree indexes are built after bulk load; the `iterative_scan` preset separates the
default system ("pgvector") from the tuned reference ("pgvector-iter").
"""

from __future__ import annotations

import os
import re
import time

import numpy as np
import psycopg
from pgvector.psycopg import register_vector
from psycopg import sql as pgsql

from .. import filters as flt
from ..adapter import Adapter
from ..types import Document, Hit, Query, SearchResult, Unsupported

DEFAULT_DSN = "host=localhost port=54329 user=postgres dbname=postgres"
_CONFIG_NAME = re.compile(r"^[a-z_][a-z0-9_.]*$")
_ITERATIVE = {"off", "relaxed_order", "strict_order"}


def _regconfig(name: str) -> str:
    if not _CONFIG_NAME.match(name):
        raise ValueError(f"bad text search configuration {name!r}")
    return f"'{name}'::regconfig"


def _plan_summary(node: dict) -> str:
    parts = []

    def walk(n: dict) -> None:
        label = n["Node Type"]
        if "Index Name" in n:
            label += f"({n['Index Name']})"
        parts.append(label)
        for child in n.get("Plans", []):
            walk(child)

    walk(node)
    return " > ".join(parts)


class PgvectorAdapter(Adapter):
    name = "pgvector"

    def _merge(self, config: dict) -> dict:
        cfg = {
            "dsn": os.environ.get("QSQL_AT_PG_DSN", DEFAULT_DSN),
            "lexical_analyzer": "simple",
            "iterative_scan": "off",
            "ef_search": None,
            **self.preset,
            **config,
        }
        if cfg["iterative_scan"] not in _ITERATIVE:
            raise ValueError(f"bad iterative_scan {cfg['iterative_scan']!r}")
        return cfg

    def _admin(self) -> psycopg.Connection:
        return psycopg.connect(self.cfg["dsn"], autocommit=True)

    def setup(self, config: dict) -> None:
        self.cfg = self._merge(config)
        db = pgsql.Identifier(self.cfg["database"])
        with self._admin() as admin:
            admin.execute(pgsql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(db))
            admin.execute(pgsql.SQL("CREATE DATABASE {}").format(db))
            admin.execute("DO $$ BEGIN CREATE ROLE qsql_reader NOLOGIN; EXCEPTION WHEN duplicate_object THEN NULL; END $$")
        self._connect(create=True)

    def open(self, config: dict) -> None:
        self.cfg = self._merge(config)
        self._connect(create=False)

    def teardown(self) -> None:
        for c in (getattr(self, "w", None), getattr(self, "r", None)):
            if c is not None:
                c.close()
        if not self.cfg.get("keep"):
            with self._admin() as admin:
                admin.execute(pgsql.SQL("DROP DATABASE IF EXISTS {} WITH (FORCE)").format(pgsql.Identifier(self.cfg["database"])))

    def _connect(self, create: bool) -> None:
        dsn = psycopg.conninfo.make_conninfo(self.cfg["dsn"], dbname=self.cfg["database"])
        self.w = psycopg.connect(dsn, autocommit=True, prepare_threshold=None)
        if create:
            self.w.execute("CREATE EXTENSION IF NOT EXISTS vector")
            self._create_schema()
        register_vector(self.w)
        self.r = psycopg.connect(dsn, autocommit=True, prepare_threshold=None)
        register_vector(self.r)
        self._attrs = list(self.cfg.get("attr_schema", {}).items())
        self._in_txn = False
        self._bulk = False
        self._commits = 0

    def _create_schema(self) -> None:
        attrs = "".join(f', "{n}" {"bigint" if t == "int" else "text"} NOT NULL' for n, t in self.cfg.get("attr_schema", {}).items())
        self.w.execute(f"""
            CREATE TABLE docs (doc_id text PRIMARY KEY, version int NOT NULL, tenant text NOT NULL);
            CREATE TABLE chunks (
                id bigserial PRIMARY KEY, chunk_id text NOT NULL UNIQUE, doc_id text NOT NULL, version int NOT NULL,
                ordinal int NOT NULL, tenant text NOT NULL{attrs}, body text NOT NULL,
                tsv tsvector GENERATED ALWAYS AS (to_tsvector({_regconfig(self.cfg['lexical_analyzer'])}, body)) STORED,
                embedding vector({int(self.cfg['dim'])}) NOT NULL);
            CREATE INDEX chunks_doc ON chunks (doc_id);
            CREATE TABLE doc_acl (doc_id text NOT NULL, grp text NOT NULL, PRIMARY KEY (doc_id, grp));
            CREATE INDEX doc_acl_grp ON doc_acl (grp, doc_id);
            CREATE TABLE membership (principal text NOT NULL, grp text NOT NULL, PRIMARY KEY (principal, grp));
            ALTER TABLE chunks ENABLE ROW LEVEL SECURITY;
            CREATE POLICY chunks_acl ON chunks FOR SELECT TO qsql_reader USING (EXISTS (
                SELECT 1 FROM doc_acl a JOIN membership m ON m.grp = a.grp
                WHERE a.doc_id = chunks.doc_id AND m.principal = current_setting('qsql.principal', true)));
            GRANT SELECT ON docs, chunks, doc_acl, membership TO qsql_reader;
        """)

    def info(self) -> dict:
        with self.r.cursor() as cur:
            cur.execute("SELECT '[1]'::vector")  # loads the library so its settings are visible
            cur.execute(
                "SELECT current_setting('server_version'), (SELECT extversion FROM pg_extension WHERE extname = 'vector'), "
                "current_setting('shared_buffers'), current_setting('maintenance_work_mem'), current_setting('hnsw.ef_search', true)"
            )
            server, vec, shared, maint, ef = cur.fetchone()
        return {
            "system": "PostgreSQL + pgvector + tsvector + RLS",
            "versions": {"postgresql": server, "pgvector": vec},
            "config": {
                "lexical_analyzer": self.cfg["lexical_analyzer"],
                "hnsw": "m=16, ef_construction=64 (defaults), vector_l2_ops",
                "hnsw.ef_search": self.cfg["ef_search"] or ef,
                "hnsw.iterative_scan": self.cfg["iterative_scan"],
                "shared_buffers": shared,
                "maintenance_work_mem": maint,
                "acl": "RLS policy (doc_acl x membership) for role qsql_reader",
                "lexical": "ts_rank over to_tsvector, disjunctive (|| of plainto_tsquery per piece); not BM25",
                "prepared_statements": "off (custom plans per query)",
            },
        }

    def capabilities(self) -> list[str]:
        return ["txn", "lexical", "dense", "filters", "acl", "scan", "reopen", "server"]

    def analyzer_variants(self) -> list[str]:
        return ["simple", "english"]

    # ---- writes ----
    def load_begin(self) -> None:
        self._bulk = True

    def load_end(self) -> None:
        self._bulk = False
        self.w.execute("SET maintenance_work_mem = '1GB'")
        self.w.execute("CREATE INDEX IF NOT EXISTS chunks_embedding ON chunks USING hnsw (embedding vector_l2_ops)")
        self.w.execute("CREATE INDEX IF NOT EXISTS chunks_tsv ON chunks USING gin (tsv)")
        for n in ["tenant", *[n for n, _ in self._attrs]]:
            self.w.execute(f'CREATE INDEX IF NOT EXISTS "chunks_{n}" ON chunks ("{n}")')
        self.w.execute("ANALYZE")

    def begin(self) -> None:
        if self._in_txn:
            raise RuntimeError("nested transaction")
        self.w.execute("BEGIN")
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

    def _chunk_rows(self, doc: Document) -> list[tuple]:
        names = [n for n, _ in self._attrs]
        return [
            (doc.chunk_id(c.ordinal), doc.doc_id, doc.version, c.ordinal, doc.tenant, *[doc.attrs[n] for n in names],
             c.text, np.asarray(c.vector, np.float32))
            for c in doc.chunks
        ]

    def _chunk_cols(self) -> str:
        return "chunk_id, doc_id, version, ordinal, tenant" + "".join(f', "{n}"' for n, _ in self._attrs) + ", body, embedding"

    def put_documents(self, docs: list[Document]) -> None:
        if not self._bulk:
            return super().put_documents(docs)
        # initial load: documents are new, so COPY straight in
        self._need_txn()
        types = ["text", "text", "int4", "int4", "text", *["int8" if t == "int" else "text" for _, t in self._attrs], "text", "vector"]
        with self.w.cursor() as cur:
            with cur.copy(f"COPY chunks ({self._chunk_cols()}) FROM STDIN WITH (FORMAT BINARY)") as cp:
                cp.set_types(types)
                for d in docs:
                    for row in self._chunk_rows(d):
                        cp.write_row(row)
            with cur.copy("COPY docs (doc_id, version, tenant) FROM STDIN") as cp:
                for d in docs:
                    cp.write_row((d.doc_id, d.version, d.tenant))
            with cur.copy("COPY doc_acl (doc_id, grp) FROM STDIN") as cp:
                for d in docs:
                    for g in sorted(set(d.acl)):
                        cp.write_row((d.doc_id, g))

    def put_document(self, doc: Document) -> None:
        self._need_txn()
        marks = ", ".join(["%s"] * (7 + len(self._attrs)))
        with self.w.cursor() as cur:
            cur.execute("DELETE FROM chunks WHERE doc_id = %s", (doc.doc_id,))
            cur.execute(
                "INSERT INTO docs (doc_id, version, tenant) VALUES (%s, %s, %s) "
                "ON CONFLICT (doc_id) DO UPDATE SET version = EXCLUDED.version, tenant = EXCLUDED.tenant",
                (doc.doc_id, doc.version, doc.tenant),
            )
            cur.execute("DELETE FROM doc_acl WHERE doc_id = %s", (doc.doc_id,))
            cur.executemany("INSERT INTO doc_acl (doc_id, grp) VALUES (%s, %s)", [(doc.doc_id, g) for g in sorted(set(doc.acl))])
            cur.executemany(f"INSERT INTO chunks ({self._chunk_cols()}) VALUES ({marks})", self._chunk_rows(doc))

    def delete_document(self, doc_id: str) -> None:
        self._need_txn()
        with self.w.cursor() as cur:
            cur.execute("DELETE FROM chunks WHERE doc_id = %s", (doc_id,))
            cur.execute("DELETE FROM docs WHERE doc_id = %s", (doc_id,))
            cur.execute("DELETE FROM doc_acl WHERE doc_id = %s", (doc_id,))

    def grant(self, doc_id: str, group: str) -> None:
        self._need_txn()
        self.w.execute("INSERT INTO doc_acl (doc_id, grp) VALUES (%s, %s) ON CONFLICT DO NOTHING", (doc_id, group))

    def revoke(self, doc_id: str, group: str) -> None:
        self._need_txn()
        self.w.execute("DELETE FROM doc_acl WHERE doc_id = %s AND grp = %s", (doc_id, group))

    def set_membership(self, principal: str, groups: list[str]) -> None:
        self._need_txn()
        with self.w.cursor() as cur:
            cur.execute("DELETE FROM membership WHERE principal = %s", (principal,))
            cur.executemany("INSERT INTO membership (principal, grp) VALUES (%s, %s)", [(principal, g) for g in sorted(set(groups))])

    # ---- reads ----
    def _column(self, name: str) -> str:
        if name == "tenant" or any(name == n for n, _ in self._attrs):
            return f'"{name}"'
        raise ValueError(f"unknown field {name!r}")

    def _filter_sql(self, q: Query) -> tuple[str, list]:
        if not q.filters:
            return "", []
        s, p = flt.to_sql(q.filters, self._column, "%s")
        return s, p

    def _statement(self, q: Query) -> tuple[str, list]:
        cond, fparams = self._filter_sql(q)
        if q.channel == "dense":
            vec = np.asarray(q.vector, np.float32)
            where = f" WHERE {cond}" if cond else ""
            sql = f"SELECT chunk_id, doc_id, version, embedding <-> %s AS dist FROM chunks{where} ORDER BY embedding <-> %s LIMIT %s"
            params = [vec, *fparams, vec, q.k]
            if self.cfg["iterative_scan"] == "relaxed_order":
                # pgvector's documented pattern for re-establishing order after a relaxed scan
                sql = f"WITH r AS MATERIALIZED ({sql}) SELECT * FROM r ORDER BY dist"
            return sql, params
        if q.channel == "lexical":
            pieces = (q.text or "").split()
            if not pieces:
                return "", []
            cfg = self.cfg["lexical_analyzer"]
            tsq = " || ".join([f"plainto_tsquery({_regconfig(cfg)}, %s)"] * len(pieces))
            extra = f" AND {cond}" if cond else ""
            sql = (
                f"SELECT chunk_id, doc_id, version, ts_rank(tsv, query) AS score FROM chunks, (SELECT {tsq} AS query) qq "
                f"WHERE tsv @@ query{extra} ORDER BY score DESC, chunk_id LIMIT %s"
            )
            return sql, [*pieces, *fparams, q.k]
        raise Unsupported(f"channel {q.channel}")

    def search(self, q: Query) -> SearchResult:
        sql, params = self._statement(q)
        if not sql:
            return SearchResult([])
        strategy = None
        with self.r.transaction(), self.r.cursor() as cur:
            if q.principal is not None:
                cur.execute("SET LOCAL ROLE qsql_reader")
                cur.execute("SELECT set_config('qsql.principal', %s, true)", (q.principal,))
            if q.channel == "dense":
                if self.cfg["iterative_scan"] != "off":
                    cur.execute(f"SET LOCAL hnsw.iterative_scan = {self.cfg['iterative_scan']}")
                if self.cfg["ef_search"]:
                    cur.execute(f"SET LOCAL hnsw.ef_search = {int(self.cfg['ef_search'])}")
            t0 = time.perf_counter()
            cur.execute(sql, params)
            rows = cur.fetchall()
            elapsed = (time.perf_counter() - t0) * 1000
            if q.explain:
                cur.execute("EXPLAIN (FORMAT JSON) " + sql, params)
                strategy = _plan_summary(cur.fetchone()[0][0]["Plan"])
        hits = [Hit(cid, did, ver, float(score)) for cid, did, ver, score in rows]
        return SearchResult(hits, elapsed, strategy=strategy)

    def scan(self, channel: str) -> list[tuple]:
        if channel == "acl":
            return [tuple(r) for r in self.w.execute("SELECT doc_id, grp FROM doc_acl")]
        cond = {"base": "", "lexical": " WHERE tsv IS NOT NULL", "dense": " WHERE embedding IS NOT NULL"}[channel]
        return [tuple(r) for r in self.w.execute(f"SELECT chunk_id, doc_id, version FROM chunks{cond}")]

    def probe_analyzer(self, name: str) -> None:
        self.r.execute(f"SELECT to_tsvector({_regconfig(name)}, 'probe')")
