"""Qsql's writes against SQLite's on random schemas, constraints and triggers (see
qsql_at.writefuzz)."""

import pytest

qsql = pytest.importorskip("qsql")

from qsql_at import writefuzz  # noqa: E402


def test_an_error_names_its_constraint():
    assert writefuzz.constraint("UNIQUE constraint failed: t1.c") == "UNIQUE"
    assert writefuzz.constraint("FOREIGN KEY constraint failed") == "FOREIGN KEY"
    assert writefuzz.constraint("no such table: t9") is None


def test_rows_compare_as_sets():
    assert writefuzz.rows_key([(2, "b"), (1, None)]) == writefuzz.rows_key([(1, None), (2, "b")])
    assert writefuzz.rows_key([(0.1 + 0.2,)]) == writefuzz.rows_key([(0.3,)])
    # texts that differ in case only may come in either order
    assert writefuzz.same_order([("a",), ("A",)], [("A",), ("a",)])
    assert not writefuzz.same_order([("a",), ("b",)], [("b",), ("a",)])


def test_qsql_writes_like_sqlite():
    report = writefuzz.run(1, 60, 40)
    assert report.databases == 60 and report.statements > 1500
    assert not report.differing, "\n\n".join(report.shown)
