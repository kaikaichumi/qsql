"""Qsql's scalar functions against SQLite's on random calls (see qsql_at.funcfuzz)."""

import pytest

qsql = pytest.importorskip("qsql")

from qsql_at import funcfuzz  # noqa: E402


def test_values_compare_by_kind():
    assert funcfuzz.same(True, 1), "SQLite has no booleans"
    assert not funcfuzz.same(1, 1.0), "an integer is not a real"
    assert not funcfuzz.same("1", 1)
    assert funcfuzz.same(0.1 + 0.2, 0.3)


def test_known_differences_are_told_from_new_ones():
    assert funcfuzz.known(("upper", "SELECT upper('é')", "É", "é")) == ("upper() and lower() of letters beyond A to Z", True)
    assert funcfuzz.known(("json", "SELECT json('1e3')", "1000.0", "1e3"))[1] is True
    assert funcfuzz.known(("cast TEXT", "SELECT CAST(x'ff' AS TEXT)", "\ufffd", "error: Could not decode to UTF-8 column"))[1] is True
    # what SQLite answered otherwise before 3.55 is known beside such a one, and new beside 3.55
    older = funcfuzz.known(("printf", "SELECT printf('')", "", None))
    assert (older is None) == (funcfuzz.SQLITE >= (3, 55)), older
    assert funcfuzz.known(("printf", "SELECT printf('')", None, "")) is None
    assert funcfuzz.own_refusal("invalid input: sql: JSON cannot hold a BLOB; use hex() or CAST it to TEXT")
    assert not funcfuzz.own_refusal("invalid input: sql: cannot compare INTEGER with TEXT")
    assert funcfuzz.known(("abs", "SELECT abs(-1)", 1, -1)) is None
    assert funcfuzz.known(("printf", "SELECT printf('%d', 1)", "2", "1")) is None


def test_qsql_answers_like_sqlite():
    calls, new = 0, []
    for seed in range(1, 6):
        report = funcfuzz.run(4000, seed)
        calls += report.calls
        # most calls are answered by both: the comparison compares something
        assert report.both_failed + sum(report.refused.values()) < report.calls / 4
        new += [m for m in report.mismatches if funcfuzz.known(m) is None]
    assert calls == 20000
    assert not new, "\n".join(map(repr, new[:5]))
