"""Run context: suite parameters, adapter factory and raw result logs."""

from __future__ import annotations

import hashlib
import json
import os
from dataclasses import dataclass, replace
from pathlib import Path

from .checks import Violations
from .remote import RemoteAdapter


@dataclass(frozen=True)
class Suite:
    name: str
    tier: str
    n_flat: int        # AT-2 / AT-8 corpus size (one chunk per document)
    dim: int
    queries: int       # AT-8 queries per group; AT-2 queries per principal and channel
    probes: int        # AT-2 leak probes per principal and channel
    l4_docs: int       # AT-2 L4 revocations per correlation mode
    l5_docs: int       # AT-2 L5 documents written to another tenant
    tenants: int
    bg_groups: int
    bg_users: int
    at1_docs: int      # AT-1 initial documents (1-8 chunks each)
    at1_ops: int
    at1_crashes: int
    corpus: str = ""   # path of a real-data manifest (realdata.py); empty means synthetic


# 建議起點: sizes follow spec §4.1-4.2; query counts are sized to the time budgets there
SUITES = {
    "smoke": Suite("smoke", "S", 10_000, 128, 10, 10, 5, 1_000, 10, 20, 50, 2_000, 3_000, 10),
    "standard": Suite("standard", "M", 100_000, 1024, 30, 20, 20, 10_000, 50, 100, 1_000, 20_000, 100_000, 100),
    "full": Suite("full", "L", 1_000_000, 1024, 100, 50, 50, 10_000, 50, 100, 1_000, 200_000, 1_000_000, 1_000),
}


def suite_with(name: str, overrides: dict[str, str]) -> Suite:
    base = SUITES[name]
    return replace(base, **{k: type(getattr(base, k))(v) for k, v in overrides.items()})


class RawLog:
    """Per-query rows, published with the report so anyone can recompute the numbers."""

    def __init__(self, path: Path):
        path.parent.mkdir(parents=True, exist_ok=True)
        self._f = open(path, "a", encoding="utf-8")

    def write(self, row: dict) -> None:
        self._f.write(json.dumps(row, ensure_ascii=False) + "\n")

    def close(self) -> None:
        self._f.close()


class RunContext:
    def __init__(self, system: str, suite: Suite, seed: int, run_dir: Path):
        self.system = system
        self.suite = suite
        self.seed = seed
        self.run_dir = run_dir
        self.violations = Violations()
        self.tag = hashlib.sha1(run_dir.name.encode()).hexdigest()[:8]
        self.system_info: dict | None = None
        self.capabilities: list[str] | None = None
        self._raw: dict[str, RawLog] = {}

    def flat_corpus(self, **kw):
        """The AT-2 / AT-8 corpus: synthetic, or the real passages and questions of the
        suite's manifest with the same attributes and filter modes."""
        s = self.suite
        if s.corpus:
            from .realdata import build_real_corpus

            return build_real_corpus(s.corpus, self.seed, s.n_flat, **kw)
        from .corpus import build_flat_corpus

        return build_flat_corpus(self.seed, s.n_flat, s.dim, **kw)

    def adapter(self, test_id: str, suffix: str = "", **config) -> RemoteAdapter:
        slug = test_id.lower().replace("-", "") + (f"_{suffix}" if suffix else "")
        remote = RemoteAdapter(self.system, self.run_dir / "logs" / f"{slug}.log")
        remote.setup({"path": str(self.run_dir / "work" / f"{slug}.sqlite"), "database": f"qsqlat_{self.tag}_{slug}", **config})
        if self.system_info is None:
            self.system_info = remote.info()
            self.capabilities = remote.capabilities()
        return remote

    def ensure_info(self) -> None:
        if self.system_info is None:
            self.adapter("probe", dim=8).close()

    def raw(self, test_id: str) -> RawLog:
        if test_id not in self._raw:
            self._raw[test_id] = RawLog(self.run_dir / "raw" / f"{test_id}.jsonl")
        return self._raw[test_id]

    def server_crash(self, remote=None) -> None:
        """For server-backed systems, crash the server as well: immediate shutdown, then recovery."""
        if self.system.startswith("pgvector") and os.environ.get("QSQL_AT_PG_MANAGED", "1") == "1":
            from .pgcluster import PgCluster

            PgCluster().crash_restart()
        if self.system == "qsql-http" and remote is not None and remote.config:
            # the adapter in the killed driver started one qsql-server per store; kill it too
            # (TerminateProcess: no flush, no shutdown), the restarted driver starts a new one
            import psutil

            pid_file = Path(str(Path(remote.config["path"]).with_suffix("")) + "-server") / "server.pid"
            try:
                psutil.Process(int(pid_file.read_text())).kill()
            except (OSError, ValueError, psutil.Error):
                pass

    def close(self) -> None:
        for log in self._raw.values():
            log.close()
