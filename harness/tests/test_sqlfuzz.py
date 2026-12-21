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


def test_keys_and_indexes_find_what_a_comparison_finds():
    # values of every type against columns of every type: through an index, without one, by
    # a key that is a text, in joins and in IN (SELECT ...), as literals and as parameters
    report = sqlfuzz.run_keys(12, queries=150)
    assert report.queries > 3000
    assert not report.mismatches, "\n".join(report.mismatches[:5])


def test_joins_of_larger_tables_give_what_sqlite_gives():
    # tables of hundreds and thousands of rows, with some indexes or none: joined in another
    # order than written, looked up or hashed, outer joins that their conditions make inner
    # ones, pages of an ORDER BY along a key
    report = sqlfuzz.run_joins(10, queries=40)
    assert report.queries == 400 and report.both_failed == 0 and report.too_long < 20
    assert not report.mismatches, "\n".join(report.mismatches[:5])
