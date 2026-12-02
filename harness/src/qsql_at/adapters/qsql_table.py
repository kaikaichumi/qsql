"""Qsql (milestone E8) with the documents held in an ordinary table and searched through a
retrieval index over it: `CREATE TABLE chunks (...)` plus `CREATE RETRIEVAL INDEX chunks_ri
ON chunks (body) ...`. Every harness document is its chunks' rows (primary key: document and
ordinal); the engine derives postings, attributes, tenant and ACL from the rows in the
transaction that writes them.

Two ways to get vectors, chosen by the config's `embedding`:
- absent (the default): the rows bring the harness's vectors in a VECTOR column;
- "async": the index is declared `EMBED WITH 'harness' ... ASYNC` and a model registered by
  this adapter embeds the chunks after their commit, when the harness calls `embed_pending`
  (spec AT-1 P4/P5). The model makes its vectors from the text alone and refuses a text that
  holds FAIL_MARKER, so the harness can produce pending, current and failed chunks at will.

Who may read a document is a column of its rows. The harness also grants groups on a document
that has no chunks at that moment (deleted earlier in the same transaction); the document API
keeps such a grant, a row model has no row to keep it in, so this adapter remembers it in a
small table of its own (doc_acl) until the document is written or deleted again.
"""

from __future__ import annotations

import json
import time
import zlib
from pathlib import Path

import numpy as np
import qsql

from ..corpus import EMBED_FAIL_MARKER as FAIL_MARKER
from ..types import Document, Hit, Query, SearchResult, Unsupported, chunk_id
from .qsql_engine import QsqlAdapter

INDEX = "chunks_ri"
MODEL = "harness"


def _sql_str(s: str) -> str:
    return "'" + s.replace("'", "''") + "'"


def model_vector(text: str, dim: int) -> np.ndarray:
    """The registered model's vector of a text: a unit vector that depends on the text alone."""
    v = np.random.default_rng(zlib.crc32(text.encode("utf-8"))).standard_normal(dim).astype("<f4")
    return v / max(float(np.linalg.norm(v)), 1e-6)


def _row_of(name: str) -> tuple[str, int]:
    """(document, ordinal) from the engine's name of a row with the key (doc TEXT, ord INTEGER):
    "0x" and the hexadecimal of the encoded key."""
    b = bytes.fromhex(name[2:])
    out, i = bytearray(), 1
    while True:
        if b[i] == 0 and b[i + 1] == 0:
            i += 2
            break
        out.append(b[i])
        i += 2 if b[i] == 0 else 1
    return out.decode("utf-8"), int.from_bytes(b[i + 1:i + 9], "big") ^ (1 << 63)


class QsqlTableAdapter(QsqlAdapter):
    name = "qsql-table"

    def _sql(self, sql: str, params: list | None = None) -> dict:
        return json.loads(self.db.sql(sql, params))[-1]

    def _prepare(self) -> None:
        self.asynchronous = self.cfg.get("embedding") == "async"
        self.attr_names = list(self.cfg.get("attr_schema", {}))
        self.dim = int(self.cfg["dim"])
        if self.cfg["stats_scope"] != "tenant":
            raise Unsupported("global BM25 statistics together with a tenant column")

    def _model(self, texts: list[str], query: bool) -> list[list[float]]:
        if any(FAIL_MARKER in t for t in texts):
            raise ValueError(f"the harness model refuses a text holding {FAIL_MARKER}")
        return [model_vector(t, self.dim).tolist() for t in texts]

    def setup(self, config: dict) -> None:
        self.cfg = self._merge(config)
        self.lab = bool(self.cfg.get("lab"))
        if self.lab:
            # a scenario that brings its own tables (spec AT-4): the database and nothing in it
            Path(self.cfg["file"]).parent.mkdir(parents=True, exist_ok=True)
            Path(self.cfg["file"]).unlink(missing_ok=True)
            self.asynchronous = True
            self.db = qsql.Database.create(self.cfg["file"], 0, [], self.cfg["lexical_analyzer"], "tenant", manual_embedding=True, **self._storage())
            return
        self._prepare()
        Path(self.cfg["file"]).parent.mkdir(parents=True, exist_ok=True)
        Path(self.cfg["file"]).unlink(missing_ok=True)
        # the documents' own space stays empty (dimension 0): everything is in the table
        self.db = qsql.Database.create(self.cfg["file"], 0, [], self.cfg["lexical_analyzer"], "tenant", manual_embedding=self.asynchronous, **self._storage())
        attrs = "".join(f", {n} {'INTEGER' if k == 'int' else 'TEXT'} NOT NULL" for n, k in self.cfg.get("attr_schema", {}).items())
        self._sql(f"CREATE TABLE chunks (doc TEXT, ord INTEGER, ver INTEGER NOT NULL, tenant TEXT NOT NULL, groups JSON, body TEXT, emb VECTOR({self.dim}){attrs}, PRIMARY KEY (doc, ord))")
        self._sql("CREATE TABLE doc_acl (doc TEXT PRIMARY KEY, groups JSON)")
        vectors = f"EMBED WITH '{MODEL}' DIMENSION {self.dim} ASYNC" if self.asynchronous else "VECTOR emb"
        filters = f" FILTER ({', '.join(self.attr_names)})" if self.attr_names else ""
        self._sql(f"CREATE RETRIEVAL INDEX {INDEX} ON chunks (body) {vectors}{filters} TENANT tenant ACL groups ANALYZER {_sql_str(self.cfg['lexical_analyzer'])}")
        if self.asynchronous:
            self.db.register_embedder(MODEL, self.dim, self._model)

    def open(self, config: dict) -> None:
        self.cfg = self._merge(config)
        self._prepare()
        self.db = qsql.Database.open(self.cfg["file"], manual_embedding=self.asynchronous, **self._storage())
        if self.asynchronous:
            self.db.register_embedder(MODEL, self.dim, self._model)

    def _index(self) -> dict:
        return next(r for r in json.loads(self.db.retrieval_status_json()) if r["name"] == INDEX)

    def info(self) -> dict:
        out = super().info()
        if getattr(self, "lab", False):
            out["system"] = "Qsql (milestone E13, tables with retrieval indexes)"
            return out
        ix = self._index()
        out["system"] = "Qsql (milestone E13, a table with a retrieval index)"
        out["config"]["lexical_analyzer"] = ix["analyzer"]
        out["config"]["model"] = "documents are rows of the table chunks(doc, ord, ver, tenant, groups, body, emb, attributes); retrieval index chunks_ri"
        out["config"]["vectors"] = ix["vectors"]
        return out

    def capabilities(self) -> list[str]:
        caps = [c for c in super().capabilities() if c != "chunk_text"] + ["tables", "sql", "generations"]
        if getattr(self, "lab", False):
            return caps
        if self.asynchronous:
            caps.append("embedding_state")
        return caps

    # ---- writes: a document is its chunks' rows ----
    def put_document(self, doc: Document) -> None:
        self.put_documents([doc])

    def put_documents(self, docs: list[Document]) -> None:
        width = 7 + len(self.attr_names)
        for doc in docs:
            self.db.sql("DELETE FROM chunks WHERE doc = $1; DELETE FROM doc_acl WHERE doc = $1", [doc.doc_id])
            if not doc.chunks:
                if doc.acl:
                    self.db.sql("INSERT INTO doc_acl VALUES ($1, $2)", [doc.doc_id, json.dumps(sorted(set(doc.acl)))])
                continue
            groups = json.dumps(sorted(set(doc.acl)))
            params: list = []
            for c in doc.chunks:
                emb = None if self.asynchronous or c.vector is None else np.asarray(c.vector, dtype="<f4").tolist()
                params += [doc.doc_id, int(c.ordinal), int(doc.version), doc.tenant, groups, c.text, emb] + [doc.attrs[n] for n in self.attr_names]
            rows = ", ".join("(" + ", ".join(f"${r * width + i + 1}" for i in range(width)) + ")" for r in range(len(doc.chunks)))
            self.db.sql(f"INSERT INTO chunks VALUES {rows}", params)

    def delete_document(self, doc_id: str) -> None:
        self.db.sql("DELETE FROM chunks WHERE doc = $1; DELETE FROM doc_acl WHERE doc = $1", [doc_id])

    def _regroup(self, doc_id: str, change) -> None:
        rows = self._sql("SELECT groups FROM chunks WHERE doc = $1 LIMIT 1", [doc_id])["rows"]
        if rows:
            groups = set(rows[0][0] or [])
            change(groups)
            self.db.sql("UPDATE chunks SET groups = $1 WHERE doc = $2", [json.dumps(sorted(groups)), doc_id])
            return
        # a document without chunks: nothing to search, but the grant is remembered
        kept = self._sql("SELECT groups FROM doc_acl WHERE doc = $1", [doc_id])["rows"]
        groups = set(kept[0][0] or []) if kept else set()
        change(groups)
        self.db.sql("DELETE FROM doc_acl WHERE doc = $1", [doc_id])
        if groups:
            self.db.sql("INSERT INTO doc_acl VALUES ($1, $2)", [doc_id, json.dumps(sorted(groups))])

    def grant(self, doc_id: str, group: str) -> None:
        self._regroup(doc_id, lambda g: g.add(group))

    def revoke(self, doc_id: str, group: str) -> None:
        self._regroup(doc_id, lambda g: g.discard(group))

    # ---- scenarios in SQL (spec AT-4) ----
    def lab_sql(self, statements: list) -> list:
        out = []
        for sql, params in statements:
            t0 = time.perf_counter()
            try:
                rows = json.loads(self.db.sql(sql, params))[-1].get("rows", [])
            except Exception as e:  # the scenario judges the message
                out.append({"error": str(e)})
                break
            out.append({"rows": rows, "ms": (time.perf_counter() - t0) * 1000, "csn": json.loads(self.db.status_json())["csn"]})
        return out

    def lab_model(self, name: str, dim: int, delay_ms: float = 0.0) -> None:
        from ..acceptance.at4 import model_vector as vector_of

        def embed(texts: list[str], query: bool) -> list[list[float]]:
            if delay_ms:
                time.sleep(delay_ms / 1000)
            return [vector_of(name, t, dim).tolist() for t in texts]

        self.db.register_embedder(name, dim, embed)

    def embed_step(self) -> dict:
        return json.loads(self.db.embed_step())

    def generations(self, index: str) -> list:
        return [r for r in json.loads(self.db.retrieval_status_json()) if r["name"] == index]

    def embed_pending(self) -> dict:
        return json.loads(self.db.embed_pending())

    # ---- reads ----
    def _filter(self, f) -> str:
        op, *rest = f
        if op in ("and", "or"):
            return "(" + f" {op.upper()} ".join(self._filter(x) for x in rest) + ")"
        if op == "not":
            return f"(NOT {self._filter(rest[0])})"
        field, value = rest[0], rest[1]
        lit = lambda v: _sql_str(v) if isinstance(v, str) else str(int(v))  # noqa: E731
        if op == "in":
            return f"{field} IN ({', '.join(lit(v) for v in value)})"
        sym = {"eq": "=", "ne": "!=", "lt": "<", "le": "<=", "gt": ">", "ge": ">="}[op]
        return f"{field} {sym} {lit(value)}"

    def _select(self, q: Query, columns: str) -> tuple[str, list]:
        args, params = [INDEX, f"mode => {_sql_str(q.channel)}"], []
        if q.text is not None:
            params.append(q.text)
            args.append(f"text => ${len(params)}")
        if q.vector is not None:
            params.append(np.asarray(q.vector, dtype="<f4").tolist())
            args.append(f"vector => ${len(params)}")
            if self.asynchronous:
                args.append(f"model => '{MODEL}'")
        if q.fusion:
            args.append(f"fusion => {_sql_str(q.fusion)}")
        if q.window is not None:
            args.append(f"window => {int(q.window)}")
        sql = f"SELECT {columns} FROM retrieve({', '.join(args)})"
        if q.filters is not None:
            sql += f" WHERE {self._filter(q.filters)}"
        if q.principal is not None:
            sql += f" AS PRINCIPAL {_sql_str(q.principal)}"
        approx = "" if q.approx is None else f"APPROX ({q.approx}) "
        return sql + f" FETCH {approx}FIRST {int(q.k)} ROWS ONLY", params

    def search(self, q: Query) -> SearchResult:
        sql, params = self._select(q, "doc, ord, ver, score, details, pending")
        t0 = time.perf_counter()
        r = self._sql(sql, params)
        elapsed = (time.perf_counter() - t0) * 1000
        hits = [Hit(chunk_id(doc, ver, o), doc, ver, score, flags=["pending_embedding"] if pending else [], details=details) for doc, o, ver, score, details, pending in r["rows"]]
        plan = r.get("plan") or {}
        return SearchResult(hits, elapsed, strategy=r.get("strategy") if q.explain else None, estimated_recall=r.get("estimated_recall"), method=plan.get("method"), plan=plan)

    def why_not(self, q: Query, chunk: str) -> dict:
        # the version is a column of the application's: an old version's chunk is no longer there
        doc, ver, o = chunk.rsplit("#", 2)
        live = self._sql("SELECT ver FROM chunks WHERE doc = $1 AND ord = $2", [doc, int(o)])["rows"] if ver.lstrip("-").isdigit() and o.isdigit() else []
        key = f"({_sql_str(doc)}, {int(o)})" if live and live[0][0] == int(ver) else "('\x01no such row', 0)"
        sql, params = self._select(q, "doc")
        row = self._sql(f"WHY NOT ROW {key} CHUNK 0 {sql}", params)["rows"][0]
        out = {"stage": row[0], "csn": row[2], "explain_version": row[3]}
        if row[1] is not None:
            out["detail"] = row[1]
        return out

    def scan(self, channel: str) -> list[tuple]:
        if channel == "acl":
            rows = self._sql("SELECT DISTINCT doc, groups FROM chunks")["rows"] + self._sql("SELECT doc, groups FROM doc_acl")["rows"]
            pairs = {(doc, g) for doc, groups in rows for g in groups or []}
            return sorted(pairs)
        rows = self._sql("SELECT doc, ord, ver FROM chunks")["rows"]
        if channel == "base":
            return [(chunk_id(doc, ver, o), doc, ver) for doc, o, ver in rows]
        # what the index holds, named back to the application's ids; a chunk of a row that is
        # not in the table (there must be none) keeps the engine's name
        version = {(doc, o): ver for doc, o, ver in rows}
        out = []
        for _cid, name, _csn in self._sql(f"SELECT scan({_sql_str(channel)}, '{INDEX}')")["rows"]:
            doc, o = _row_of(name)
            ver = version.get((doc, o))
            out.append((chunk_id(doc, ver, o), doc, ver) if ver is not None else (f"orphan:{name}", doc, -1))
        return out

    def retrieval_status(self) -> dict:
        """Every live chunk with the state of its embedding, by the application's chunk ids."""
        rows = self._sql("SELECT doc, ord, ver FROM chunks")["rows"]
        version = {(doc, o): ver for doc, o, ver in rows}
        states = {}
        model = None
        for cid, state, model in self._sql(f"SELECT embeddings('{INDEX}')")["rows"]:
            doc, o = _row_of(cid.rsplit("#", 2)[0])
            states[chunk_id(doc, version.get((doc, o), -1), o)] = state
        ix = self._index()
        return {"model": model or ix["model"], "states": states, "counts": {"current": ix["current"], "pending": ix["pending"], "failed": ix["failed"]}, "last_error": ix["last_error"]}

    def analyzer_warnings(self) -> dict:
        return {"empty_token_fields": self._index()["empty_token_chunks"]}

    def set_fusion_profile(self, profile_json: str | None) -> None:
        self.db.sql(f"SET FUSION PROFILE {'NONE' if profile_json is None else _sql_str(profile_json)} ON {INDEX}")

    def fusion_profile(self) -> str | None:
        return self._sql(f"SELECT fusion_profile('{INDEX}')")["rows"][0][0]
