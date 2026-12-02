"""Qsql in server mode (milestone E6): the same engine behind `qsql-server` (HTTP/JSON), driven
through its SQL surface. The adapter starts one server process per store (its own data
directory and port), so AT-1's kill -9 of the driver can be mirrored on the server by the run
context (see context.server_crash), and talks to it with urllib only.

Every operation is SQL: PUT DOCUMENT, GRANT, SET MEMBERSHIP, SELECT ... FROM retrieve(...),
EXPLAIN, WHY NOT, and the status()/scan()/acl_pairs() functions. Transactions are bound to a
session token sent as X-Qsql-Session.
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

import numpy as np

from ..adapter import Adapter
from ..types import Document, Hit, Query, SearchResult

SERVER_EXE = os.environ.get("QSQL_SERVER_EXE", str(Path(__file__).resolve().parents[4] / "engine" / "target" / "release" / ("qsql-server.exe" if os.name == "nt" else "qsql-server")))


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _sql_str(s: str) -> str:
    return "'" + s.replace("'", "''") + "'"


def _vec(v) -> str:
    return "[" + ", ".join(repr(float(x)) for x in np.asarray(v, dtype="<f4").tolist()) + "]"


class QsqlHttpAdapter(Adapter):
    name = "qsql-http"

    def __init__(self, **preset):
        super().__init__(**preset)
        self.proc: subprocess.Popen | None = None
        self.base = ""
        self.db = ""
        self.session = uuid.uuid4().hex[:12]

    # ---- the server process ----
    def _merge(self, config: dict) -> dict:
        cfg = {"lexical_analyzer": "zh_tw", "stats_scope": "tenant", **self.preset, **config}
        cfg["dir"] = str(Path(cfg["path"]).with_suffix("")) + "-server"
        cfg["db"] = "at"
        return cfg

    def _start(self) -> None:
        d = Path(self.cfg["dir"])
        d.mkdir(parents=True, exist_ok=True)
        port = int(self.cfg.get("port") or _free_port())
        args = [SERVER_EXE, "--data-dir", str(d), "--port", str(port)]
        if self.cfg.get("memory_budget") is not None:
            args += ["--memory-budget", str(int(self.cfg["memory_budget"]))]
        if self.cfg.get("checkpoint_bytes") is not None:
            args += ["--checkpoint-bytes", str(int(self.cfg["checkpoint_bytes"]))]
        log = open(d / "server.log", "ab")
        self.proc = subprocess.Popen(args, stdout=log, stderr=log)
        (d / "server.pid").write_text(str(self.proc.pid))
        self.base = f"http://127.0.0.1:{port}"
        for _ in range(200):
            try:
                self._call("GET", "/health")
                return
            except (urllib.error.URLError, ConnectionError, OSError):
                time.sleep(0.05)
        raise RuntimeError(f"qsql-server did not start; see {d / 'server.log'}")

    def _call(self, method: str, path: str, body: dict | None = None, session: bool = False):
        data = None if body is None else json.dumps(body).encode()
        headers = {"Content-Type": "application/json"}
        if session:
            headers["X-Qsql-Session"] = self.session
        req = urllib.request.Request(self.base + path, data=data, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=600) as r:
                return json.loads(r.read().decode())
        except urllib.error.HTTPError as e:
            msg = json.loads(e.read().decode()).get("error", str(e))
            if e.code == 400:
                raise ValueError(msg) from None
            raise RuntimeError(f"{e.code}: {msg}") from None

    def _sql(self, sql: str, params: list | None = None) -> list[dict]:
        body = {"sql": sql, "params": [np.asarray(p, dtype="<f4").tolist() for p in (params or [])]}
        return self._call("POST", f"/db/{self.db}/sql", body, session=True)["results"]

    def setup(self, config: dict) -> None:
        self.cfg = self._merge(config)
        d = Path(self.cfg["dir"])
        if d.exists():
            for f in d.iterdir():
                f.unlink()
        self._start()
        attrs = [[name, kind] for name, kind in self.cfg.get("attr_schema", {}).items()]
        self.db = self.cfg["db"]
        self._call("POST", f"/db/{self.db}", {"dim": int(self.cfg["dim"]), "attrs": attrs, "analyzer": self.cfg["lexical_analyzer"], "stats_scope": self.cfg["stats_scope"]})

    def open(self, config: dict) -> None:
        self.cfg = self._merge(config)
        self.db = self.cfg["db"]
        self._start()

    def teardown(self) -> None:
        if self.proc is not None:
            self.proc.kill()
            self.proc.wait()
            self.proc = None

    # leaving without a teardown still stops the server this adapter started
    release = teardown

    def info(self) -> dict:
        status = self._sql("SELECT status()")[0]["rows"][0][0]
        return {
            "system": "Qsql (milestone E7, server mode over HTTP/SQL)",
            "versions": {"format": status["format"], "server": "qsql-server"},
            "config": {
                "lexical_analyzer": status["analyzer"],
                "stats_scope": status["stats_scope"],
                "mode": "server: one process per store, SQL over HTTP/JSON, transactions bound to a session token",
                "storage": "the same single file and log as the embedded mode",
                "memory_budget": status["storage"].get("memory_budget"),
                "storage_status": status["storage"],
            },
        }

    def capabilities(self) -> list[str]:
        return ["txn", "lexical", "bm25", "tenant_stats", "dense", "filters", "acl", "scan", "reopen",
                "exact_dense", "approx", "server", "why_not", "estimated_recall", "analyzer_warnings", "hybrid", "details", "fusion_profile",
                "memory_budget", "powercut_sim", "checkpoint", "chunk_text", "sql"]

    def analyzer_variants(self) -> list[str]:
        return [r[0] for r in self._sql("SELECT analyzers()")[0]["rows"]]

    # ---- writes ----
    def begin(self) -> None:
        self._sql("BEGIN")

    def commit(self) -> dict:
        return {"commit": self._sql("COMMIT")[0]["rows"][0][0]}

    def rollback(self) -> None:
        self._sql("ROLLBACK")

    def put_document(self, doc: Document) -> None:
        self.put_documents([doc])

    def put_documents(self, docs: list[Document]) -> None:
        stmts, params = [], []
        for doc in docs:
            chunks = []
            for c in doc.chunks:
                params.append(c.vector)
                chunks.append(f"({c.ordinal}, {_sql_str(c.text)}, ${len(params)})")
            attrs = ", ".join(f"{k} => {_sql_str(v) if isinstance(v, str) else int(v)}" for k, v in doc.attrs.items())
            stmts.append(
                f"PUT DOCUMENT {_sql_str(doc.doc_id)} VERSION {int(doc.version)} TENANT {_sql_str(doc.tenant)} "
                f"ACL ({', '.join(_sql_str(g) for g in doc.acl)}) ATTRS ({attrs}) CHUNKS ({', '.join(chunks)})"
            )
        # keep each request a sane size
        for i in range(0, len(stmts), 200):
            batch = stmts[i:i + 200]
            # renumber the parameters of this batch
            offset = sum(len(d.chunks) for d in docs[:i])
            text = ";\n".join(batch)
            if offset:
                import re
                text = re.sub(r"\$(\d+)", lambda m: f"${int(m.group(1)) - offset}", text)
            n = sum(len(d.chunks) for d in docs[i:i + 200])
            self._sql(text, params[offset:offset + n])

    def delete_document(self, doc_id: str) -> None:
        self._sql(f"DELETE DOCUMENT {_sql_str(doc_id)}")

    def grant(self, doc_id: str, group: str) -> None:
        self._sql(f"GRANT {_sql_str(group)} ON DOCUMENT {_sql_str(doc_id)}")

    def revoke(self, doc_id: str, group: str) -> None:
        self._sql(f"REVOKE {_sql_str(group)} ON DOCUMENT {_sql_str(doc_id)}")

    def set_membership(self, principal: str, groups: list[str]) -> None:
        self._sql(f"SET MEMBERSHIP {_sql_str(principal)} GROUPS ({', '.join(_sql_str(g) for g in groups)})")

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

    def _select(self, q: Query, columns: str = "rank, chunk_id, doc_id, version, score, details") -> tuple[str, list]:
        args, params = [f"mode => {_sql_str(q.channel)}"], []
        if q.text is not None:
            args.append(f"text => {_sql_str(q.text)}")
        if q.vector is not None:
            params.append(q.vector)
            args.append(f"vector => ${len(params)}")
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
        sql += f" FETCH {approx}FIRST {int(q.k)} ROWS ONLY"
        return sql, params

    def search(self, q: Query) -> SearchResult:
        sql, params = self._select(q)
        t0 = time.perf_counter()
        r = self._sql(sql, params)[0]
        elapsed = (time.perf_counter() - t0) * 1000
        hits = [Hit(cid, did, ver, score, details=details) for _rank, cid, did, ver, score, details in r["rows"]]
        plan = r.get("plan") or {}
        return SearchResult(hits, elapsed, strategy=r.get("strategy") if q.explain else None, estimated_recall=r.get("estimated_recall"), method=plan.get("method"), plan=plan)

    def why_not(self, q: Query, chunk_id: str) -> dict:
        sql, params = self._select(q, "chunk_id")
        row = self._sql(f"WHY NOT {_sql_str(chunk_id)} {sql}", params)[0]["rows"][0]
        out = {"stage": row[0], "csn": row[2], "explain_version": row[3]}
        if row[1] is not None:
            out["detail"] = row[1]
        return out

    def scan(self, channel: str) -> list[tuple]:
        if channel == "acl":
            return [tuple(r) for r in self._sql("SELECT acl_pairs()")[0]["rows"]]
        return [tuple(r) for r in self._sql(f"SELECT scan({_sql_str(channel)})")[0]["rows"]]

    def analyzer_warnings(self) -> dict:
        return {"empty_token_fields": self._sql("SELECT status()")[0]["rows"][0][0]["empty_token_chunks"]}

    def probe_analyzer(self, name: str) -> None:
        self._sql(f"SELECT analyze({_sql_str(name)}, 'probe')")

    def set_fusion_profile(self, profile_json: str | None) -> None:
        self._sql("SET FUSION PROFILE NONE" if profile_json is None else f"SET FUSION PROFILE {_sql_str(profile_json)}")

    def fusion_profile(self) -> str | None:
        return self._sql("SELECT fusion_profile()")[0]["rows"][0][0]

    def checkpoint(self) -> None:
        self._sql("CHECKPOINT")

    def powercut_simulation(self, seed: int, rounds: int, crashes: int) -> dict:
        # runs inside the server process: the same engine, the same simulator
        return self._call("POST", "/powercut", {"seed": seed, "rounds": rounds, "crashes": crashes})
