"""The comparison with common systems (qsql_at.compare) on a tiny made-up data set: every
system that is installed loads it, answers on every channel, keeps to the filter and reports
what a query sees right after a write. The real run is `qsql-at bench run`."""

import json
import zlib

import numpy as np
import pytest

from qsql_at.compare import data as bench_data
from qsql_at.compare.render import write_report
from qsql_at.compare.systems import SYSTEMS, make, rrf
from qsql_at.compare.worker import phase_fresh, phase_load, phase_query

WORDS = ["颱風", "停班", "停課", "營業稅", "申報", "延期", "請假", "病假", "補班", "資安", "遠距", "辦公", "法規", "公告", "交通", "捷運"]


def _installed(name: str) -> bool:
    mod = {"qsql": "qsql", "sqlite": "sqlite_vec", "duckdb": "duckdb", "lancedb": "lancedb", "chroma": "chromadb"}[name]
    try:
        __import__(mod)
    except ImportError:
        return False
    return name != "sqlite" or __import__("importlib").util.find_spec("jieba") is not None


@pytest.fixture(scope="module")
def tiny(tmp_path_factory):
    """600 passages of a few words, 40 questions, written in the shape `prepare` writes."""
    # the comparison is an extra (pip install -e ".[compare]"): without it these tests are
    # skipped (they once failed in the fixture, on the import of jieba)
    pytest.importorskip("jieba")
    d = tmp_path_factory.mktemp("bench-data")
    r = np.random.default_rng(3)
    n, dim, nq = 600, 16, 40
    vec = r.standard_normal((n, dim)).astype(np.float32)
    vec /= np.linalg.norm(vec, axis=1, keepdims=True)
    ids = [f"p-{i:04d}" for i in range(n)]
    texts = ["".join(r.choice(WORDS, 6)) + f"，第{i}段" for i in range(n)]
    buckets = np.array([zlib.crc32(p.encode()) % 1000 for p in ids], dtype=np.int32)
    with open(d / "corpus.jsonl", "w", encoding="utf-8") as f:
        for p, b, t in zip(ids, buckets, texts):
            f.write(json.dumps({"id": p, "source": "t", "bucket": int(b), "text": t}, ensure_ascii=False) + "\n")
    np.save(d / "passages.npy", vec)
    qi = r.choice(n, nq, replace=False)
    qv = vec[qi] + 0.05 * r.standard_normal((nq, dim)).astype(np.float32)
    qv /= np.linalg.norm(qv, axis=1, keepdims=True)
    np.save(d / "queries.npy", qv)
    (d / "tokens.txt").write_text("".join(" ".join(bench_data.segment(t)) + "\n" for t in texts), encoding="utf-8")
    with open(d / "queries.jsonl", "w", encoding="utf-8") as f:
        for j, i in enumerate(qi):
            q = texts[i][:4]
            f.write(json.dumps({"query_id": f"q{j}", "text": q, "bucket": "B1" if j % 2 else "B2", "source": "t", "relevant": [ids[i]],
                                "tokens": " ".join(bench_data.segment(q))}, ensure_ascii=False) + "\n")
    s = qv @ vec.T
    order = np.argsort(-s, axis=1, kind="stable")[:, :100]
    truth = {"dense_top": order.astype(np.int32), "dense_score": np.take_along_axis(s, order, axis=1)}
    for t in bench_data.SELECTIVITY:
        rows = np.flatnonzero(buckets < t)
        if len(rows) == 0:
            rows = np.array([0])
        sub = s[:, rows]
        k = min(10, len(rows))
        o = np.argsort(-sub, axis=1, kind="stable")[:, :k]
        truth[f"filter_{t}_top"] = rows[o].astype(np.int32)
        truth[f"filter_{t}_score"] = np.take_along_axis(sub, o, axis=1)
        truth[f"filter_{t}_rows"] = np.array([len(rows)])
    np.savez(d / "truth.npz", **truth)
    meta = {"passages": n, "dim": dim, "queries": nq, "filter_queries": 20, "dev_questions_available": nq, "sources": {"t": n},
            "manifest": {"model": "made up"}, "corpus_chars": sum(map(len, texts)),
            "jieba": {"mode": "lcut_for_search", "single_process_seconds_estimate": 0.0}, "selectivity": {}}
    (d / "meta.json").write_text(json.dumps(meta), encoding="utf-8")
    return bench_data.Data(str(d))


def test_rrf_is_by_rank_only():
    fused = rrf([[("a", 9.0), ("b", 1.0)], [("b", 0.1), ("c", 0.0)]])
    assert [d for d, _ in fused] == ["b", "a", "c"]


SPECS = [f"{n}:{v}" for n, (_, vs) in SYSTEMS.items() for v in vs if n != "chroma"]


@pytest.mark.parametrize("spec", SPECS)
def test_every_system_loads_answers_and_keeps_to_the_filter(spec, tiny, tmp_path):
    name, variant = spec.split(":")
    if not _installed(name):
        pytest.skip(f"{name} is not installed")
    s = make(name, variant)
    ld = phase_load(s, tiny, tmp_path)
    assert ld["rows"] == 600 and ld["bytes"] > 0
    q = phase_query(make(name, variant), tiny, tmp_path)
    assert set(q["channels"]) == set(s.channels)
    for t, f in q["filters"].items():
        for ch, r in f.items():
            if ch != "rows":
                assert r["violations"] == 0, (spec, t, ch)
                assert r["errors"] == 0, (spec, t, ch)
    if "dense" in s.channels:
        assert q["channels"]["dense"]["exact_recall@10"] >= 0.9, spec
        assert q["filters"]["500"]["dense"]["shortfall"] == 0
    fr = phase_fresh(make(name, variant), tiny, tmp_path)
    assert fr["steps"] and not any("error" in st for st in fr["steps"]), fr["steps"]
    if name in ("qsql", "sqlite"):
        assert all(st["ok"] in (True, None) for st in fr["steps"]), [st for st in fr["steps"] if st["ok"] is False]


def test_bench_says_what_to_do_instead_of_a_traceback(tiny, tmp_path, capsys):
    """A system that does not exist, data that was not prepared, results that are not there:
    each once came out as a traceback (KeyError, FileNotFoundError)."""
    from qsql_at.cli import main

    def said(*argv):
        code = main(["bench", *argv])
        err = capsys.readouterr().err
        assert "Traceback" not in err, err
        return code, err

    out = tmp_path / "o"
    code, err = said("run", "--data", str(tiny.dir), "--out", str(out), "--systems", "nosuch:thing,qsql:default")
    assert code == 2 and "nosuch:thing" in err and "sqlite:jieba" in err, err
    code, err = said("run", "--data", str(tiny.dir), "--out", str(out), "--systems", "qsql:nosuch")
    assert code == 2 and "qsql:nosuch" in err and "qsql:unlimited" in err, err
    code, err = said("run", "--data", str(tiny.dir), "--out", str(out), "--systems", "qsql:default", "--phases", "load,warm")
    assert code == 2 and "warm" in err and "fresh" in err, err
    code, err = said("run", "--data", str(tmp_path / "no-data"), "--out", str(out), "--systems", "qsql:default")
    assert code == 2 and "bench prepare" in err and "meta.json" in err, err
    code, err = said("run", "--data", str(tiny.dir), "--out", str(out), "--systems", "qsql:default", "--phases", "query")
    assert code == 2 and "qsql:default" in err and "--keep" in err, err
    assert not out.exists(), "nothing was started, so nothing was created"
    code, err = said("report", "--out", str(tmp_path / "empty"))
    assert code == 2 and "bench run" in err, err
    code, err = said("prepare", "--corpus", str(tmp_path / "none.json"), "--out", str(tmp_path / "d"))
    assert code == 2 and "none.json" in err, err
    # a manifest whose data is not there (the corpora are not in the repository)
    (tmp_path / "m.json").write_text(json.dumps({"root": "set", "passage_vectors": "v/p.npy", "query_vectors": "v/q.npy", "dim": 4}), encoding="utf-8")
    code, err = said("prepare", "--corpus", str(tmp_path / "m.json"), "--out", str(tmp_path / "d"))
    assert code == 2 and str(tmp_path / "v" / "p.npy") in err and "eval/README.md" in err, err
    assert not (tmp_path / "d").exists()
    code, err = said("relational", "--rows", "0", "--out", str(out))
    assert code == 2 and "--rows" in err, err


def test_a_manifest_names_its_files_relative_to_itself(tmp_path, monkeypatch):
    from pathlib import Path

    from qsql_at.realdata import MANIFEST_PATHS, load_manifest, missing_data

    (tmp_path / "datasets").mkdir()
    (tmp_path / "set" / "corpus").mkdir(parents=True)
    (tmp_path / "set" / "corpus" / "passages.ref.jsonl").write_text("", encoding="utf-8")
    (tmp_path / "vectors").mkdir()
    (tmp_path / "vectors" / "p.npy").write_bytes(b"")
    elsewhere = tmp_path / "abs" / "q.npy"
    manifest = tmp_path / "datasets" / "m.json"
    manifest.write_text(json.dumps({"root": "../set", "passage_vectors": "../vectors/p.npy", "query_vectors": str(elsewhere), "dim": 4}), encoding="utf-8")
    (tmp_path / "cwd").mkdir()
    monkeypatch.chdir(tmp_path / "cwd")      # not where the manifest is, nor the repository
    m = load_manifest(manifest)
    assert Path(m["root"]) == (tmp_path / "set").resolve()
    assert Path(m["passage_vectors"]) == (tmp_path / "vectors" / "p.npy").resolve()
    assert Path(m["query_vectors"]) == elsewhere, "an absolute path is taken as it is"
    assert missing_data(m) == [str(elsewhere)]
    with pytest.raises(FileNotFoundError, match="no dataset manifest"):
        load_manifest(tmp_path / "datasets" / "none.json")

    # the manifests in the repository say where their files are from where they are: they once
    # held the absolute paths of the machine they were written on
    shipped = sorted((Path(__file__).resolve().parents[2] / "eval" / "datasets").glob("*.json"))
    assert shipped, "eval/datasets holds the manifests"
    for path in shipped:
        raw = json.loads(path.read_text(encoding="utf-8"))
        for key in MANIFEST_PATHS:
            assert not Path(raw[key]).is_absolute() and ":" not in raw[key], f"{path.name}: {key} = {raw[key]!r}"


def test_report_renders(tiny, tmp_path):
    if not _installed("qsql"):
        pytest.skip("qsql is not installed")
    out = tmp_path / "bench"
    (out / "results").mkdir(parents=True)
    (out / "data").mkdir()
    (out / "data" / "meta.json").write_text((tiny.dir / "meta.json").read_text(encoding="utf-8"), encoding="utf-8")
    (tmp_path / "work").mkdir()
    for phase, fn in (("load", phase_load), ("query", phase_query), ("fresh", phase_fresh)):
        res = fn(make("qsql", "default"), tiny, tmp_path / "work")
        res.update({"ok": True, "phase": phase, "system": "qsql", "variant": "default", "label": "Qsql"})
        (out / "results" / f"qsql-default-{phase}.json").write_text(json.dumps(res, default=float), encoding="utf-8")
    text = write_report(str(out)).read_text(encoding="utf-8")
    assert "| Qsql | lexical |" in text and "寫入後立即查詢" in text
    # memory: what the process allocated for itself, and no result of the earlier kind
    assert "載入時記憶體（峰值增加）" in text and "比該階段開始時多出來的部分" in text and "＊" not in text

    # a result of before 2026-12-15 has the resident set alone, and the report says what that is
    for phase in ("load", "query"):
        path = out / "results" / f"qsql-default-{phase}.json"
        res = json.loads(path.read_text(encoding="utf-8"))
        path.write_text(json.dumps({k: v for k, v in res.items() if "private" not in k}), encoding="utf-8")
    text = write_report(str(out)).read_text(encoding="utf-8")
    row = next(line for line in text.splitlines() if line.startswith("| Qsql | ") and " 秒 | " in line)
    assert row.count("＊") == 4, row
    assert "＊ 2026-12-15 之前量的結果" in text and "比該階段開始時多出來的部分" not in text


def test_the_vectors_a_worker_reads_are_not_in_its_memory(tmp_path):
    """The worker hands out every vector of the file while it loads a system, and reads the
    vectors of the answers while it checks them. Neither may show in the figures, which are
    the system's: the file was mapped once, and every page read of it was counted as resident
    memory of the process."""
    from qsql_at.compare.worker import Peak

    n, dim = 16384, 1024                                   # 64 MiB
    r = np.random.default_rng(5)
    path = tmp_path / "passages.npy"
    np.save(path, r.standard_normal((n, dim), dtype=np.float32))
    whole = np.load(path)
    vectors = bench_data.Vectors(path)
    assert len(vectors) == n and vectors.shape == (n, dim) and vectors.dtype == np.float32
    assert np.array_equal(vectors.rows(0, 7), whole[:7]) and np.array_equal(vectors.rows(n - 3, n), whole[-3:])
    assert np.array_equal(vectors[4321], whole[4321]) and vectors.rows(5, 5).shape == (0, dim)
    with pytest.raises(IndexError):
        vectors.rows(n - 1, n + 1)
    del whole

    peak = Peak()
    total = 0.0
    for lo in range(0, n, 1024):
        total += float(vectors.rows(lo, lo + 1024)[:, 0].sum())
    for i in r.integers(0, n, 3000):
        total += float(vectors[int(i)][0])
    m = peak.stop()
    assert m["private_is"] and total == total
    assert m["peak_private"] - m["base_private"] < 24 << 20, m
    assert m["peak_rss"] - m["base_rss"] < 24 << 20, m
