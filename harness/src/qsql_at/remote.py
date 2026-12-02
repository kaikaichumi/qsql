"""Harness-side proxy for an adapter running in a driver subprocess (see driver.py)."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import psutil

from .types import (
    AdapterError, Document, Query, SearchResult, Unsupported, doc_to_wire, query_to_wire, result_from_wire,
)


class DriverDied(RuntimeError):
    pass


class RemoteAdapter:
    def __init__(self, system: str, log_path: Path):
        self.system = system
        self.log_path = Path(log_path)
        self.config: dict | None = None
        self._next = 0
        self._proc: subprocess.Popen | None = None
        self._spawn()

    def _spawn(self) -> None:
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self._log = open(self.log_path, "ab")
        self._proc = subprocess.Popen(
            [sys.executable, "-m", "qsql_at.driver", self.system],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self._log,
        )

    def _send(self, method: str, params: dict) -> int:
        self._next += 1
        line = json.dumps({"id": self._next, "m": method, "p": params}).encode() + b"\n"
        try:
            self._proc.stdin.write(line)
            self._proc.stdin.flush()
        except OSError as e:
            raise DriverDied(f"driver for {self.system} is gone; see {self.log_path}") from e
        return self._next

    def _recv(self, rid: int):
        line = self._proc.stdout.readline()
        if not line:
            raise DriverDied(f"driver for {self.system} exited ({self._proc.poll()}); see {self.log_path}")
        msg = json.loads(line)
        if msg["id"] != rid:
            raise RuntimeError(f"protocol out of sync: expected {rid}, got {msg['id']}")
        if msg["ok"]:
            return msg.get("r")
        if msg["err"] == "Unsupported":
            raise Unsupported(msg["msg"])
        raise AdapterError(f"{msg['msg']}\n{msg.get('tb', '')}")

    def call(self, method: str, **params):
        return self._recv(self._send(method, params))

    # ---- adapter API ----
    def setup(self, config: dict) -> None:
        self.config = dict(config)
        self.call("setup", config=self.config)

    def open(self, config: dict) -> None:
        self.config = dict(config)
        self.call("open", config=self.config)

    def info(self) -> dict:
        return self.call("info")

    def capabilities(self) -> list[str]:
        return self.call("capabilities")

    def analyzer_variants(self) -> list[str]:
        return self.call("analyzer_variants")

    def load_begin(self) -> None:
        self.call("load_begin")

    def load_end(self) -> None:
        self.call("load_end")

    def begin(self) -> None:
        self.call("begin")

    def commit(self) -> dict:
        return self.call("commit")

    def rollback(self) -> None:
        self.call("rollback")

    def put_documents(self, docs: list[Document]) -> None:
        self.call("put_documents", docs=[doc_to_wire(d) for d in docs])

    def delete_document(self, doc_id: str) -> None:
        self.call("delete_document", doc_id=doc_id)

    def grant(self, doc_id: str, group: str) -> None:
        self.call("grant", doc_id=doc_id, group=group)

    def revoke(self, doc_id: str, group: str) -> None:
        self.call("revoke", doc_id=doc_id, group=group)

    def set_membership(self, principal: str, groups: list[str]) -> None:
        self.call("set_membership", principal=principal, groups=list(groups))

    def search(self, q: Query) -> SearchResult:
        return self.search_batch([q])[0]

    def search_batch(self, queries: list[Query]) -> list[SearchResult]:
        return [result_from_wire(r) for r in self.call("search_batch", queries=[query_to_wire(q) for q in queries])]

    def scan(self, channel: str) -> list[tuple]:
        return [tuple(row) for row in self.call("scan", channel=channel)]

    def set_fusion_profile(self, profile_json: str | None) -> None:
        self.call("set_fusion_profile", profile_json=profile_json)

    def fusion_profile(self) -> str | None:
        return self.call("fusion_profile")

    def why_not(self, q: Query, chunk_id: str) -> dict:
        return self.call("why_not", query=query_to_wire(q), chunk_id=chunk_id)

    def retrieval_status(self) -> dict:
        return self.call("retrieval_status")

    def embed_pending(self) -> dict:
        return self.call("embed_pending")

    def lab_sql(self, statements: list) -> list:
        return self.call("lab_sql", statements=statements)

    def lab_model(self, name: str, dim: int, delay_ms: float = 0.0) -> None:
        self.call("lab_model", name=name, dim=dim, delay_ms=delay_ms)

    def embed_step(self) -> dict:
        return self.call("embed_step")

    def generations(self, index: str) -> list:
        return self.call("generations", index=index)

    def analyzer_warnings(self) -> dict:
        return self.call("analyzer_warnings")

    def powercut_simulation(self, seed: int, rounds: int, crashes: int) -> dict:
        return self.call("powercut_simulation", seed=seed, rounds=rounds, crashes=crashes)

    def checkpoint(self) -> None:
        self.call("checkpoint")

    def probe_analyzer(self, name: str) -> None:
        self.call("probe_analyzer", name=name)

    # ---- crash testing ----
    def commit_nowait(self) -> None:
        """Send COMMIT without reading the ack; the caller kills the driver right after."""
        self._send("commit", {})

    def kill(self) -> None:
        """kill -9 equivalent (TerminateProcess on Windows)."""
        self._proc.kill()
        self._proc.wait()
        self._close_pipes()

    def restart(self) -> None:
        self._spawn()
        self.call("open", config=self.config)

    def rss_bytes(self) -> int:
        """Resident memory of the driver and its descendants: on Windows a venv's python.exe
        is a small launcher whose child is the real interpreter."""
        try:
            proc = psutil.Process(self._proc.pid)
            total = proc.memory_info().rss
            for child in proc.children(recursive=True):
                try:
                    total += child.memory_info().rss
                except psutil.Error:
                    pass
            return total
        except psutil.Error:
            return 0

    def close(self, teardown: bool = True) -> None:
        if self._proc is None:
            return
        try:
            if self._proc.poll() is None:
                self.call("shutdown", teardown=teardown)
                self._proc.wait(timeout=60)
        except (DriverDied, AdapterError, subprocess.TimeoutExpired):
            self._proc.kill()
            self._proc.wait()
        finally:
            self._close_pipes()
            self._proc = None

    def _close_pipes(self) -> None:
        for f in (self._proc.stdin, self._proc.stdout):
            try:
                f.close()
            except OSError:
                pass
        self._log.close()
