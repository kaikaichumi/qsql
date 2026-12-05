"""Runs the phases of every system one after another (never two at once, so timings do not
compete for the machine), each in a fresh process, and collects the results."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

from . import NotReady
from .systems import SYSTEMS, make, remove

ALL = [f"{n}:{v}" for n, (_, vs) in SYSTEMS.items() for v in vs]
PHASES = ("load", "query", "fresh")
# what `bench prepare` writes and every phase reads
DATA_FILES = ("meta.json", "corpus.jsonl", "passages.npy", "queries.jsonl", "queries.npy", "truth.npz", "tokens.txt")


def check(data_dir: str, specs: list[str], phases: list[str], work: Path | None = None) -> None:
    """Raises NotReady, saying what to do, when a run could not even start as asked. With
    `work` (where the systems keep their stores), also when the queries of a system are asked
    for without loading it and nothing loaded was kept."""
    if not specs:
        raise NotReady(f"沒有指定要跑的系統。可用的有：{', '.join(ALL)}")
    unknown = [s for s in specs if s not in ALL]
    if unknown:
        raise NotReady(f"不認得的系統：{'、'.join(unknown)}。可用的有：{', '.join(ALL)}")
    bad = [p for p in phases if p not in PHASES]
    if bad or not phases:
        raise NotReady(f"不認得的階段：{'、'.join(bad) or '（空的）'}。可用的有：{', '.join(PHASES)}")
    missing = [f for f in DATA_FILES if not (Path(data_dir) / f).is_file()]
    if missing:
        raise NotReady(f"{data_dir} 裡沒有準備好的比較資料（缺 {'、'.join(missing)}）。先執行：qsql-at bench prepare --corpus <資料集描述檔> --out {data_dir}")
    if work is not None and "query" in phases and "load" not in phases:
        unloaded = [s for s in specs if not make(*s.split(":")).store(work).exists()]
        if unloaded:
            raise NotReady(f"query 階段要用 load 階段建好的資料庫，但 {'、'.join(unloaded)} 還沒有（或上次跑完已經刪掉）。把 load 也列進 --phases，或先用 --keep 跑一次 load")


def _last_line(log: Path) -> str:
    try:
        lines = [line.strip() for line in log.read_text(encoding="utf-8", errors="replace").splitlines() if line.strip()]
    except OSError:
        return ""
    return lines[-1][:200] if lines else ""


def run(data_dir: str, out_dir: str, specs: list[str], phases: list[str], keep: bool = False, timeout_s: int = 6 * 3600) -> list[dict]:
    out = Path(out_dir)
    check(data_dir, specs, phases, out / "work")
    (out / "results").mkdir(parents=True, exist_ok=True)
    (out / "logs").mkdir(parents=True, exist_ok=True)
    work = out / "work"
    env = {**os.environ, "LANCE_LOG": "error", "RUST_LOG": "error", "PYTHONWARNINGS": "ignore", "ANONYMIZED_TELEMETRY": "False"}
    done = []
    for spec in specs:
        name, variant = spec.split(":")
        for phase in phases:
            res_path = out / "results" / f"{name}-{variant}-{phase}.json"
            log = out / "logs" / f"{name}-{variant}-{phase}.log"
            t0 = time.perf_counter()
            print(f"[{time.strftime('%H:%M:%S')}] {spec} {phase} ...", flush=True)
            with open(log, "w", encoding="utf-8") as f:
                try:
                    rc = subprocess.run([sys.executable, "-X", "utf8", "-W", "ignore", "-m", "qsql_at.compare.worker", phase, name, variant, data_dir, str(work), str(res_path)],
                                        stdout=f, stderr=subprocess.STDOUT, env=env, timeout=timeout_s).returncode
                except subprocess.TimeoutExpired:
                    rc = "timeout"
            # the reason at once (a package that is not installed, say), the whole log beside it
            status = "ok" if rc == 0 else f"failed ({rc}): {_last_line(log) or 'no output'}; see {log}"
            print(f"[{time.strftime('%H:%M:%S')}] {spec} {phase}: {status} in {time.perf_counter() - t0:.0f} s", flush=True)
            done.append({"spec": spec, "phase": phase, "rc": rc, "result": str(res_path)})
            if rc != 0 and phase == "load":
                break
        if not keep:
            s = make(name, variant)
            remove(s.store(work))
            remove(work / "fresh" / s.store(work).name)
    (out / "runs.json").write_text(json.dumps(done, indent=1), encoding="utf-8")
    return done
