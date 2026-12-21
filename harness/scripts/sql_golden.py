"""SQLite's answers for the SQL test files of the engine (engine/crates/qsql-core/tests/sql).

    python -X utf8 sql_golden.py [--check] [FILE ...]

A test file is a list of statements, each followed by what SQLite answers to it; the engine's
test tests/sql_golden.rs runs the statements on Qsql and wants the same answers. This script
runs every file on a new SQLite database in memory and writes SQLite's answers into it, so the
answers come from SQLite and never from Qsql. With --check it writes nothing and names the
files that are not what it would write (exit status 1): a statement added without its answer,
an answer edited by hand, or another version of SQLite. The first line of a file says which
version wrote it.

The format, for adding cases:

    # a comment
    ## a heading                   begins a block: the test also runs every file with the
                                   database closed and opened again before each block
    SELECT 1 + 1;                  one statement, of one line or more
    ----                           and below the line what SQLite answered (this script
    2                              writes it): rows, one a line, their values separated by
                                   a space as NULL, 12, 1.5, "text" (as JSON writes a string)
                                   or x'00ff'; or `ok` (nothing to return, or a CREATE,
                                   DROP or ALTER), `changes 3` (an INSERT, UPDATE, DELETE or
                                   REPLACE that changed 3 rows), `error: the message`
    ---- qsql meant: the reason    Qsql answers otherwise on purpose; its own answer follows,
    error: ...                     written by hand (the test prints it where it differs).
                                   `known:` in place of `meant:` marks a difference that is
                                   a defect not fixed yet, with what Qsql answered then

A blank line ends a statement. A file runs from top to bottom on one database, in
autocommit mode: BEGIN and COMMIT are written where a transaction is wanted, and foreign keys
are off until a file turns them on, as in SQLite. A block must not need a temporary table or
an open transaction of the block before it. Rows are compared in order where the statement
has an ORDER BY outside parentheses, as a multiset otherwise. An error has to have SQLite's
text, unless it is one of those Qsql words its own way (WORDED_OTHERWISE in sql_golden.rs,
syntax errors for one): then that both refuse the statement is enough.
"""
import argparse
import json
import re
import sqlite3
import sys
from pathlib import Path

FOLDER = Path(__file__).resolve().parents[2] / "engine" / "crates" / "qsql-core" / "tests" / "sql"
HEADER = "# The answers below are SQLite {}'s, written by harness/scripts/sql_golden.py."
WRITES = re.compile(r"\s*(INSERT|UPDATE|DELETE|REPLACE)\b", re.IGNORECASE)
# (SQLite gives some of these columns, as an ALTER TABLE that checks the rows it has)
DEFINES = re.compile(r"\s*(CREATE|DROP|ALTER)\b", re.IGNORECASE)


class Record:
    def __init__(self, line, sql, mark):
        self.line, self.sql, self.mark = line, sql, mark


def parse(text):
    """The lines of a file as items: a line kept as it is, or a Record (its statement and the
    hand-written lines of Qsql's own answer; SQLite's answer is made again)."""
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    if lines and lines[0].startswith(HEADER.split("{}")[0]):
        lines = lines[1:]
    items, i = [], 0
    while i < len(lines):
        line = lines[i]
        if not line.strip() or line.startswith("#"):
            items.append(line)
            i += 1
            continue
        start, sql = i + 1, []
        while i < len(lines) and lines[i].strip() and not lines[i].startswith("----"):
            sql.append(lines[i])
            i += 1
        if not sql:
            raise SystemExit(f"line {start}: an answer without a statement (a blank line too many above it?)")
        mark = []
        if i < len(lines) and lines[i] == "----":
            i += 1
            while i < len(lines) and lines[i].strip() and not lines[i].startswith("----"):
                i += 1
        if i < len(lines) and lines[i].startswith("---- qsql "):
            while i < len(lines) and lines[i].strip():
                mark.append(lines[i])
                i += 1
        elif i < len(lines) and lines[i].startswith("----"):
            raise SystemExit(f"line {i + 1}: expected `----`, `---- qsql meant: ...` or `---- qsql known: ...`, not {lines[i]!r}")
        items.append(Record(start, "\n".join(sql), mark))
    return items


def show(v):
    if v is None:
        return "NULL"
    if isinstance(v, float):
        return repr(v)
    if isinstance(v, int):
        return str(v)
    if isinstance(v, str):
        return json.dumps(v, ensure_ascii=False)
    return f"x'{v.hex()}'"


def answer(con, sql, where):
    try:
        cur = con.execute(sql)
        rows = cur.fetchall()
    except sqlite3.ProgrammingError as e:
        if "one statement at a time" in str(e):
            raise SystemExit(f"{where}: one statement to a record, separated by a blank line")
        return [f"error: {e}"]
    except sqlite3.Error as e:
        return [f"error: {e}"]
    if cur.description is not None and not DEFINES.match(sql):
        return [" ".join(show(v) for v in row) for row in rows]
    if WRITES.match(sql):
        return [f"changes {con.execute('SELECT changes()').fetchone()[0]}"]
    return ["ok"]


def generate(path):
    items = parse(path.read_text(encoding="utf-8"))
    con = sqlite3.connect(":memory:", isolation_level=None)
    out = [HEADER.format(sqlite3.sqlite_version)]
    try:
        for item in items:
            if isinstance(item, str):
                out.append(item)
                continue
            out += [item.sql, "----", *answer(con, item.sql, f"{path.name}:{item.line}"), *item.mark]
    finally:
        con.close()
    return "\n".join(out) + "\n"


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("files", nargs="*", type=Path, help=f"default: every *.test in {FOLDER}")
    p.add_argument("--check", action="store_true", help="write nothing; exit 1 if a file is not up to date")
    a = p.parse_args()
    files = a.files or sorted(FOLDER.glob("*.test"))
    stale = []
    for path in files:
        old = path.read_bytes()
        new = generate(path)
        # (a checkout that ends its lines with CRLF is not out of date for that, but what this
        # writes ends them with LF)
        if new != old.decode("utf-8").replace("\r\n", "\n"):
            stale.append(path)
        if not a.check and new.encode("utf-8") != old:
            path.write_bytes(new.encode("utf-8"))
    if a.check:
        for path in stale:
            first = path.read_text(encoding="utf-8").split("\n", 1)[0]
            print(f"not up to date: {path.name}" + ("" if first == HEADER.format(sqlite3.sqlite_version) else f" ({first[2:]}; this is SQLite {sqlite3.sqlite_version})"))
        print(f"{len(files)} files, {len(stale)} not up to date")
        return 1 if stale else 0
    print(f"{len(files)} files, {len(stale)} written (SQLite {sqlite3.sqlite_version})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
