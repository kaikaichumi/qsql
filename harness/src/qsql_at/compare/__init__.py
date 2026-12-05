"""Qsql next to the systems people use for the same job (SQLite + FTS5 + sqlite-vec, DuckDB,
LanceDB, Chroma, PostgreSQL + pgvector), on the real zh-TW eval set: loading, size, memory,
retrieval quality and speed, filtered retrieval, what a query sees right after a write, and
plain relational SQL against SQLite. See harness/README.md ("和常見方案比較").
"""


class NotReady(Exception):
    """What a bench command was asked for cannot be done as asked: a system that does not
    exist, data that was not prepared, results that are not there. The message says what to
    do; `qsql-at bench` prints it and exits with 2 (these once came out as tracebacks)."""
