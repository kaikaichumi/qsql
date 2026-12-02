"""Qsql's relational SQL against SQLite on random writes and queries (see qsql_at.sqlfuzz)."""

import pytest

qsql = pytest.importorskip("qsql")

from qsql_at import sqlfuzz  # noqa: E402


def test_values_compare_by_kind():
    assert sqlfuzz.same_rows([[1, None, "a"]], [[1, None, "a"]], True)
    assert not sqlfuzz.same_rows([[1]], [[1.0]], True), "an integer is not a real"
    assert sqlfuzz.same_rows([[2, "b"], [1, "a"]], [[1, "a"], [2, "b"]], False)
    assert not sqlfuzz.same_rows([[2, "b"], [1, "a"]], [[1, "a"], [2, "b"]], True)
    assert sqlfuzz.same_rows([[0.1 + 0.2]], [[0.3]], True)


def test_qsql_answers_like_sqlite(tmp_path):
    report = sqlfuzz.Report()
    for seed in range(1, 9):
        sqlfuzz.run_seed(seed, statements=250, report=report, workdir=str(tmp_path))
    assert report.queries > 800 and report.writes > 500 and report.reopens > 5
    assert not report.mismatches, "\n".join(report.mismatches[:5])
