"""A private PostgreSQL cluster for the pgvector baselines.

Lives under harness/.tools (binaries from conda-forge, data in .tools/pgdata), listens on
localhost only with trust auth, and never touches a system-wide PostgreSQL service.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

HARNESS_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_PORT = 54329
SERVER_OPTIONS = [
    "-c listen_addresses=localhost",
    "-c max_connections=50",
    "-c shared_buffers=1GB",
    "-c work_mem=64MB",
    "-c maintenance_work_mem=1GB",   # HNSW builds in memory; Windows caps this below 2GB
    "-c max_parallel_maintenance_workers=4",
]


def _exe(name: str) -> str:
    return name + (".exe" if sys.platform == "win32" else "")


def find_bindir() -> Path:
    env = os.environ.get("QSQL_AT_PG_BIN")
    candidates = [Path(env)] if env else []
    candidates += [HARNESS_ROOT / ".tools/pg/Library/bin", HARNESS_ROOT / ".tools/pg/bin"]
    for c in candidates:
        if (c / _exe("pg_ctl")).exists():
            return c
    raise FileNotFoundError("PostgreSQL binaries not found; set QSQL_AT_PG_BIN (see README)")


class PgCluster:
    def __init__(self, bindir: Path | None = None, datadir: Path | None = None, port: int = DEFAULT_PORT):
        self.bindir = bindir or find_bindir()
        self.datadir = datadir or HARNESS_ROOT / ".tools/pgdata"
        self.port = port
        self.logfile = self.datadir.parent / "pgdata.log"

    @property
    def dsn(self) -> str:
        return f"host=localhost port={self.port} user=postgres dbname=postgres"

    def _run(self, *args: str) -> subprocess.CompletedProcess:
        # output goes to a file: the server inherits handles, and a pipe would never reach EOF
        with open(self.datadir.parent / "pgctl.out", "ab") as out:
            return subprocess.run([str(self.bindir / _exe(args[0])), *args[1:]], stdout=out, stderr=out, check=False)

    def initdb(self) -> None:
        if (self.datadir / "PG_VERSION").exists():
            return
        self.datadir.parent.mkdir(parents=True, exist_ok=True)
        res = self._run("initdb", "-D", str(self.datadir), "-U", "postgres", "-A", "trust", "-E", "UTF8", "--locale=C")
        if res.returncode:
            raise RuntimeError(f"initdb failed; see {self.datadir.parent / 'pgctl.out'}")

    def running(self) -> bool:
        return self._run("pg_ctl", "-D", str(self.datadir), "status").returncode == 0

    def start(self) -> None:
        if self.running():
            return
        opts = " ".join([f"-p {self.port}", *SERVER_OPTIONS])
        res = self._run("pg_ctl", "-D", str(self.datadir), "-l", str(self.logfile), "-w", "-t", "120", "-o", opts, "start")
        if res.returncode:
            raise RuntimeError(f"pg_ctl start failed; see {self.logfile}")

    def stop(self, mode: str = "fast") -> None:
        if self.running():
            self._run("pg_ctl", "-D", str(self.datadir), "-m", mode, "-w", "stop")

    def crash_restart(self) -> None:
        """Immediate shutdown (no checkpoint, crash recovery on start), then start again."""
        self.stop("immediate")
        self.start()
