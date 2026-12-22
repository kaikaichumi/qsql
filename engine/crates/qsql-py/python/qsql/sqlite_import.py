"""Bring a SQLite database over into a new Qsql file.

    from qsql.sqlite_import import import_sqlite

    report = import_sqlite("shop.sqlite", "shop.qsql")
    print(report)

The source is opened read-only and read in one transaction, so what is copied is one moment
of it. Tables, their columns, keys, NOT NULL, defaults, UNIQUE constraints, indexes and data
come over; views, CHECK, foreign keys, triggers, collations and generated columns come over
when the engine of this package accepts them (it is asked on a scratch database, once per
process), and are listed in the report when it does not. Every table is verified after it is
copied: its row count, and every value of every row.

SQLite lets a column hold values of any type; Qsql's columns have one. Each column gets the
type that keeps every value it holds as it is; where no type does, the report says which
values were written differently and how. Nothing is changed without being reported.

The new file is written under another name (`NEW.qsql.partial`) and gets its own name only
when everything has been copied and verified: an import that is interrupted leaves no file
that looks finished.
"""

from __future__ import annotations

import hashlib
import itertools
import json
import math
import os
import sqlite3
import struct
import tempfile
import threading
import time
import urllib.request
from collections import Counter
from dataclasses import dataclass, field
from typing import Any, Callable, Iterable, Iterator, Optional, Union

from . import _sqltext as sqltext
from ._errors import Error
from ._sqltext import quote

__all__ = ["import_sqlite", "ImportReport", "ImportFailed", "Item", "TableResult", "capabilities"]

EXACT_IN_REAL = 2**53  # integers up to this size are exact as a REAL
KEY_LIMIT = 2048  # bytes of an encoded primary key or index entry (see docs/sql.md)
NAME_LIMIT = 128  # bytes of a name
TARGET_BATCH_BYTES = 8 << 20  # rows read and committed at a time, roughly
STATEMENT_BYTES = 1 << 20  # parameters of one INSERT, roughly
FTS_SHADOWS = {
    "fts5": ("_data", "_idx", "_content", "_docsize", "_config"),
    "fts4": ("_content", "_segments", "_segdir", "_docsize", "_stat"),
    "fts3": ("_content", "_segments", "_segdir", "_docsize", "_stat"),
    "rtree": ("_node", "_parent", "_rowid"),
    "rtree_i32": ("_node", "_parent", "_rowid"),
    "geopoly": ("_node", "_parent", "_rowid"),
}


# ---- the report ----


@dataclass
class Item:
    """One line of the report: where (a table, a column, a view ...) and what."""

    where: str
    message: str
    sql: Optional[str] = None  # the statement as SQLite had it, or one to run

    def __str__(self) -> str:
        return f"{self.where}: {self.message}"


@dataclass
class TableResult:
    name: str
    rows: int
    verified: bool
    how: str
    source: str = "table"  # or "fts5 table", "rtree table" ...


@dataclass
class ImportReport:
    """What an import did. `str(report)` is the text a person reads; `as_dict()` the same
    for a program. `exact` says whether everything came over as it was."""

    source: str
    target: str
    tables: list[TableResult] = field(default_factory=list)
    decisions: list[Item] = field(default_factory=list)
    changed: list[Item] = field(default_factory=list)
    not_carried: list[Item] = field(default_factory=list)
    suggestions: list[Item] = field(default_factory=list)
    notes: list[Item] = field(default_factory=list)
    carried: list[Item] = field(default_factory=list)
    seconds: float = 0.0
    engine: dict = field(default_factory=dict)

    @property
    def exact(self) -> bool:
        """Nothing left behind and no value written differently."""
        return not self.not_carried and not self.changed

    @property
    def rows(self) -> int:
        return sum(t.rows for t in self.tables)

    def as_dict(self) -> dict:
        def items(xs):
            return [{"where": x.where, "message": x.message, **({"sql": x.sql} if x.sql else {})} for x in xs]

        return {
            "source": self.source,
            "target": self.target,
            "exact": self.exact,
            "seconds": round(self.seconds, 3),
            "tables": [t.__dict__ for t in self.tables],
            "carried": items(self.carried),
            "decisions": items(self.decisions),
            "changed": items(self.changed),
            "not_carried": items(self.not_carried),
            "suggestions": items(self.suggestions),
            "notes": items(self.notes),
            "engine": self.engine,
        }

    def __str__(self) -> str:
        return self.text()

    def text(self, timing: bool = False) -> str:
        out = [f"{self.source} -> {self.target}" + (f" ({self.seconds:.1f} s)" if timing else "")]
        if self.tables:
            out.append("")
            out.append("Tables (copied, then every row read back and compared):")
            width = max(sqltext.width(t.name) for t in self.tables)
            for t in self.tables:
                kind = "" if t.source == "table" else f"  ({t.source} in SQLite)"
                out.append(f"  {sqltext.pad(t.name, width)}  {t.rows:>10,} {'row ' if t.rows == 1 else 'rows'}  {'verified' if t.verified else 'NOT VERIFIED'}{kind}")
        sections = [
            ("Also carried over", self.carried),
            ("Decisions about types and keys", self.decisions),
            ("Values written differently", self.changed),
            ("Not carried over", self.not_carried),
            ("Suggestions (not done; ask for them, see below)", self.suggestions),
            ("Notes", self.notes),
        ]
        for title, xs in sections:
            if xs:
                out.append("")
                out.append(f"{title}:")
                for x in xs:
                    out.append(f"  {x}")
                    if xs is self.suggestions and x.sql:
                        out.append(f"      {x.sql}")
        out.append("")
        if self.exact:
            out.append("Everything came over as it was.")
        else:
            parts = []
            if self.changed:
                parts.append(f"{len(self.changed)} column(s) with values written differently")
            if self.not_carried:
                parts.append(f"{len(self.not_carried)} thing(s) not carried over")
            out.append("Not exact: " + ", ".join(parts) + " (listed above).")
        return "\n".join(out)


class ImportFailed(Error):
    """The import could not be finished; nothing was left under the target's name. `report`
    holds what had been found until then."""

    def __init__(self, message: str, report: Optional[ImportReport] = None):
        super().__init__(message)
        self.report = report


# ---- what the engine accepts ----

_caps: dict = {}
_caps_lock = threading.Lock()

_UNTYPED_VALUES = [None, 0, -1, 2**62 + 1, 2**63 - 1, -(2**63), 0.5, 0.1 + 0.2, -0.0, 1e300, math.inf, -math.inf, "", "x", "中文", "a\x00b", b"", b"\x00\xff"]


def capabilities(refresh: bool = False) -> dict:
    """What the engine of this package accepts of what a SQLite schema may hold, found by
    trying each on a scratch database (once per process and engine).

    untyped: a column without a type that keeps every value as it is; numeric: a NUMERIC
    column that keeps integers and reals as they are; check, foreign_key, generated, collate
    (NOCASE), collate_rtrim, default_expression, default_blob, autoincrement, on_conflict,
    without_rowid: those parts of CREATE TABLE (and that they work); foreign_key_enforced: rows
    that break one are refused; foreign_keys_pragma: PRAGMA foreign_keys turns that off;
    sequence: sqlite_sequence can be written; rowid_insert: a row number can be given; view,
    trigger; user_version, application_id: those PRAGMAs; sqlite_master: the schema as a table.
    """
    from . import _native, __version__

    key = (__version__, getattr(_native, "__file__", ""))
    with _caps_lock:
        if refresh or key not in _caps:
            _caps[key] = _probe()
        return dict(_caps[key])


def _probe() -> dict:
    import shutil

    from . import connect

    found = {}
    tmp = tempfile.mkdtemp(prefix="qsql-probe-")
    try:
        db = connect(os.path.join(tmp, "probe.qsql"), memory_budget="32M", background=False)
        try:

            def attempt(statements: list, check: Optional[Callable] = None, transaction: bool = True) -> bool:
                if transaction:
                    db.begin()
                try:
                    for s in statements:
                        sql, params = s if isinstance(s, tuple) else (s, None)
                        db.execute(sql, params)
                    return True if check is None else bool(check())
                except Exception:
                    return False
                finally:
                    if transaction:
                        db.rollback()

            def scalar(sql: str) -> Any:
                return db.execute(sql).scalar()

            def refused(sql: str) -> bool:
                try:
                    db.execute(sql)
                except Exception:
                    return True
                return False

            values = _UNTYPED_VALUES
            found["untyped"] = attempt(
                ["CREATE TABLE p_u (k INTEGER PRIMARY KEY, a)"]
                + [("INSERT INTO p_u (k, a) VALUES (?, ?)", [i, v]) for i, v in enumerate(values)],
                lambda: repr([r[0] for r in db.execute("SELECT a FROM p_u ORDER BY k")]) == repr(values),
            )
            found["check"] = attempt(
                ["CREATE TABLE p_c (a INTEGER CHECK (a > 0), b INTEGER, CONSTRAINT p_c_b CHECK (b < 10))", "INSERT INTO p_c VALUES (1, 1)"],
                lambda: refused("INSERT INTO p_c VALUES (-1, 1)") and refused("INSERT INTO p_c VALUES (1, 11)"),
            )
            fk = ["CREATE TABLE p_p (id INTEGER PRIMARY KEY)", "CREATE TABLE p_k (p INTEGER REFERENCES p_p (id) ON DELETE CASCADE, q INTEGER, FOREIGN KEY (q) REFERENCES p_p (id))"]
            found["foreign_key"] = attempt(fk)
            found["foreign_key_enforced"] = found["foreign_key"] and attempt(fk, lambda: refused("INSERT INTO p_k VALUES (9, NULL)"))
            found["foreign_keys_pragma"] = False
            if found["foreign_key_enforced"]:
                try:
                    for s in fk:
                        db.execute(s)
                    db.execute("PRAGMA foreign_keys = OFF")
                    found["foreign_keys_pragma"] = attempt(["INSERT INTO p_k VALUES (9, NULL)"])
                    db.execute("PRAGMA foreign_keys = ON")
                except Exception:
                    found["foreign_keys_pragma"] = False
            found["generated"] = attempt(
                ["CREATE TABLE p_g (a INTEGER, b INTEGER GENERATED ALWAYS AS (a + 1) STORED, c INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL, d INTEGER AS (a - 1))", "INSERT INTO p_g (a) VALUES (2)"],
                lambda: db.execute("SELECT b, c, d FROM p_g").first() == (3, 4, 1),
            )
            found["collate"] = attempt(
                ["CREATE TABLE p_n (a TEXT COLLATE NOCASE UNIQUE)", "INSERT INTO p_n VALUES ('A')"],
                lambda: refused("INSERT INTO p_n VALUES ('a')") and scalar("SELECT count(*) FROM p_n WHERE a = 'a'") == 1,
            )
            found["default_expression"] = attempt(
                ["CREATE TABLE p_d (k INTEGER PRIMARY KEY, a TEXT DEFAULT CURRENT_TIMESTAMP, b INTEGER DEFAULT (1 + 2))", "INSERT INTO p_d (k) VALUES (1)"],
                lambda: db.execute("SELECT length(a), b FROM p_d").first() == (19, 3),
            )
            found["default_blob"] = attempt(
                ["CREATE TABLE p_b (k INTEGER PRIMARY KEY, a BLOB DEFAULT x'00ff')", "INSERT INTO p_b (k) VALUES (1)"],
                lambda: scalar("SELECT a FROM p_b") == b"\x00\xff",
            )
            found["autoincrement"] = attempt(
                ["CREATE TABLE p_a (id INTEGER PRIMARY KEY AUTOINCREMENT, t TEXT)", "INSERT INTO p_a (t) VALUES ('x')", "INSERT INTO p_a (t) VALUES ('y')", "DELETE FROM p_a WHERE id = 2", "INSERT INTO p_a (t) VALUES ('z')"],
                lambda: scalar("SELECT max(id) FROM p_a") == 3,
            )
            found["rowid_insert"] = attempt(
                ["CREATE TABLE p_r (a TEXT)", "INSERT INTO p_r (rowid, a) VALUES (7, 'x')", "INSERT INTO p_r (a) VALUES ('y')"],
                lambda: [r[0] for r in db.execute("SELECT rowid FROM p_r ORDER BY rowid")] == [7, 8],
            )
            found["view"] = attempt(["CREATE TABLE p_v0 (a INTEGER)", "INSERT INTO p_v0 VALUES (1)", "CREATE VIEW p_v AS SELECT a + 1 AS b FROM p_v0"], lambda: scalar("SELECT b FROM p_v") == 2)
            found["trigger"] = attempt(
                ["CREATE TABLE p_t0 (a INTEGER)", "CREATE TABLE p_t1 (a INTEGER)", "CREATE TRIGGER p_t AFTER INSERT ON p_t0 BEGIN INSERT INTO p_t1 VALUES (NEW.a); END", "INSERT INTO p_t0 VALUES (5)"],
                lambda: scalar("SELECT a FROM p_t1") == 5,
            )
            found["user_version"] = attempt(["PRAGMA user_version = 7"], lambda: scalar("PRAGMA user_version") == 7, transaction=False)
            found["application_id"] = attempt(["PRAGMA application_id = 7"], lambda: scalar("PRAGMA application_id") == 7, transaction=False)
            found["sqlite_master"] = attempt(["SELECT type, name, tbl_name, sql FROM sqlite_master"], transaction=False)
            numbers = [3, 2.5, 1e20, 2**62 + 1, -0.5, None]
            found["numeric"] = attempt(
                ["CREATE TABLE p_m (k INTEGER PRIMARY KEY, n NUMERIC)"] + [("INSERT INTO p_m VALUES (?, ?)", [i, v]) for i, v in enumerate(numbers)],
                lambda: repr([r[0] for r in db.execute("SELECT n FROM p_m ORDER BY k")]) == repr(numbers),
            )
            found["on_conflict"] = attempt(
                ["CREATE TABLE p_o (k TEXT UNIQUE ON CONFLICT REPLACE, v INTEGER NOT NULL ON CONFLICT IGNORE)", "INSERT INTO p_o VALUES ('a', 1)", "INSERT INTO p_o VALUES ('a', 2)", "INSERT INTO p_o VALUES ('b', NULL)"],
                lambda: db.execute("SELECT k, v FROM p_o").rows == [("a", 2)],
            )
            found["collate_rtrim"] = attempt(["CREATE TABLE p_t (a TEXT COLLATE RTRIM UNIQUE)", "INSERT INTO p_t VALUES ('a')"], lambda: refused("INSERT INTO p_t VALUES ('a  ')"))
            found["without_rowid"] = attempt(["CREATE TABLE p_w (k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID", "INSERT INTO p_w VALUES ('a', 1)"], lambda: scalar("SELECT v FROM p_w WHERE k = 'a'") == 1)
            found["sequence"] = found["autoincrement"] and attempt(
                ["CREATE TABLE p_s (id INTEGER PRIMARY KEY AUTOINCREMENT, t TEXT)", "INSERT INTO p_s (t) VALUES ('x')", "UPDATE sqlite_sequence SET seq = 50 WHERE name = 'p_s'", "INSERT INTO p_s (t) VALUES ('y')"],
                lambda: scalar("SELECT max(id) FROM p_s") == 51,
            )
        finally:
            db.close()
            del db
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    return found


# ---- reading the source ----


class _BadText(bytes):
    """A TEXT value of SQLite that is not UTF-8: its bytes, kept as they are."""


def _lenient(data: bytes) -> Union[str, _BadText]:
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        return _BadText(data)


def _open_source(path: str) -> sqlite3.Connection:
    if not os.path.isfile(path):
        raise ImportFailed(f"{path}: no such file")
    with open(path, "rb") as f:
        head = f.read(16)
    if head != b"SQLite format 3\x00":
        raise ImportFailed(f"{path} is not a SQLite database (its first bytes are not 'SQLite format 3')")
    url = "file:" + urllib.request.pathname2url(os.path.abspath(path))
    try:
        con = sqlite3.connect(url + "?mode=ro", uri=True, isolation_level=None, check_same_thread=False)
        con.execute("SELECT count(*) FROM sqlite_master").fetchone()
    except sqlite3.Error as e:
        # a database in a directory this process may not write: read it as it lies, unless
        # a write-ahead log beside it holds what the file does not have yet
        if os.path.exists(path + "-wal"):
            raise ImportFailed(f"{path} cannot be opened read-only: {e}") from e
        con = sqlite3.connect(url + "?immutable=1", uri=True, isolation_level=None, check_same_thread=False)
    # one transaction: every table is read as of one moment
    con.execute("BEGIN")
    return con


# ---- the plan of a table ----


@dataclass
class _Stats:
    ints: int = 0
    reals: int = 0
    texts: int = 0
    blobs: int = 0
    nulls: int = 0
    int_min: Optional[int] = None
    int_max: Optional[int] = None
    big: int = 0  # integers a REAL does not hold exactly
    max_bytes: int = 0
    blob_min: Optional[int] = None
    blob_max: Optional[int] = None
    json_texts: Optional[int] = None
    not_bool: int = 0
    bad_text: int = 0
    neg_zero: int = 0  # reals that are -0.0 (counted when a copy was not what SQLite holds)

    @property
    def classes(self) -> set:
        return {k for k, n in (("integer", self.ints), ("real", self.reals), ("text", self.texts), ("blob", self.blobs)) if n}


@dataclass
class _Column:
    name: str
    cid: int
    declared: str
    notnull: bool
    default: Optional[str]
    hidden: int
    pk: int = 0  # place in the primary key, from 1
    text: Optional[sqltext.ColumnText] = None
    stats: _Stats = field(default_factory=_Stats)
    type: str = ""
    convert: Optional[Callable[[Any], Any]] = None
    canon_json: bool = False  # compare as JSON (keys in any order, numbers to 15 digits)
    generated: Optional[sqltext.Clause] = None  # a generated column the target computes
    override: Optional[tuple] = None
    bad_examples: list = field(default_factory=list)
    default_sql: Optional[str] = None  # the DEFAULT as Qsql reads it
    default_kind: str = "none"  # none, literal, expression, lost
    default_why: str = ""


@dataclass
class _Index:
    name: str
    unique: bool
    origin: str
    partial: bool
    columns: list  # (column name or None for an expression, desc, collation)
    sql: Optional[str]


@dataclass
class _Table:
    name: str
    columns: list[_Column]
    rows: int = 0
    has_rowid: bool = True
    without_rowid: bool = False
    alias: Optional[_Column] = None  # the INTEGER PRIMARY KEY that is the row number
    pk: list[str] = field(default_factory=list)
    target_pk: list[str] = field(default_factory=list)
    pk_as_unique: bool = False
    uniques: list[list[str]] = field(default_factory=list)
    indexes: list[_Index] = field(default_factory=list)
    text: Optional[sqltext.TableText] = None
    rowid_mode: str = "none"  # alias, none, same, explicit, column, renumbered
    rowid_min: Optional[int] = None
    rowid_max: Optional[int] = None
    sequence: Optional[int] = None  # sqlite_sequence of an AUTOINCREMENT table
    autoincrement: bool = False
    module: Optional[str] = None  # a virtual table copied as a table
    features: set = field(default_factory=set)
    dropped: dict = field(default_factory=dict)
    fk_violations: int = 0
    fk_blocked: bool = False
    bad_text_reader: bool = False
    counter_set: bool = False
    counter_error: str = ""
    index_items: list = field(default_factory=list)
    dropped_indexes: list = field(default_factory=list)
    module_note: Optional[Item] = None
    module_lost: Optional[Item] = None
    conflicts_kept: set = field(default_factory=set)

    def column(self, name: str) -> Optional[_Column]:
        return next((c for c in self.columns if sqltext.same_name(c.name, name)), None)

    @property
    def written(self) -> list[_Column]:
        """The columns whose values the import writes (a generated column the target
        computes is read back and compared, never written)."""
        return [c for c in self.columns if c.generated is None]


class _Retry(Exception):
    """Copy this table again with a changed plan."""

    def __init__(self, change: Callable[[_Table], None], why: str):
        super().__init__(why)
        self.change = change


# ---- the import ----


def import_sqlite(
    source: "str | os.PathLike[str]",
    target: "str | os.PathLike[str]",
    *,
    overwrite: bool = False,
    column_types: Optional[dict] = None,
    keep_rowids: bool = True,
    progress: Optional[Callable[[str, str, int, int], None]] = None,
    memory_budget: "int | str | None" = "64M",
) -> ImportReport:
    """Copy the SQLite database `source` into a new Qsql file `target` and verify it.

    overwrite: replace `target` if it exists (it is replaced only at the end, when the new
        file is complete); without it an existing target is an error.
    column_types: types asked for, by "table.column" (or a (table, column) tuple): "JSON"
        for text that holds JSON, "VECTOR(n)" for BLOBs of n float32 numbers (little-endian,
        as numpy's tobytes() writes them) or texts like "[0.1, 0.2]", "BOOLEAN" for 0 and 1,
        or INTEGER, REAL, TEXT, BLOB. A value that does not convert stops the import. The
        report's suggestions name the columns where one of these fits.
    keep_rowids: a table without a primary key whose row numbers have gaps gets a column
        "rowid" INTEGER PRIMARY KEY that keeps them (Qsql numbers such rows itself, from 1).
        With False the rows are numbered anew, and the report says so.
    progress: called now and then with (table, phase, done, total); phase is "copy" or "verify".
    memory_budget: of the new database while it is written (see qsql.connect); 64M keeps an
        import of any size to some 110 MiB and takes as long as a larger one. The file is
        opened later with whatever budget its programs give.

    Returns the report; raises ImportFailed (with `.report`) when the import cannot be
    finished, and then no file is left under the target's name.
    """
    report = ImportReport(os.fspath(source), os.fspath(target))
    try:
        importer = _Importer(os.fspath(source), os.fspath(target), overwrite, column_types or {}, keep_rowids, progress, memory_budget)
        importer.report = report
        return importer.run()
    except ImportFailed as e:
        e.report = e.report or report
        raise


class _Importer:
    def __init__(self, source, target, overwrite, column_types, keep_rowids, progress, memory_budget):
        self.source = source
        self.target = target
        self.overwrite = overwrite
        self.keep_rowids = keep_rowids
        self.progress = progress
        self.memory_budget = memory_budget
        self.report = ImportReport(source, target)
        self.overrides = self._overrides(column_types)
        self.src: Optional[sqlite3.Connection] = None
        self.db = None
        self.caps: dict = {}
        self._last_progress = 0.0

    # ---- the whole ----

    def run(self) -> ImportReport:
        started = time.perf_counter()
        partial = self.target + ".partial"
        if os.path.abspath(self.source) == os.path.abspath(self.target):
            raise ImportFailed("the source and the target are the same file", self.report)
        if os.path.exists(self.target) and os.path.getsize(self.target) > 0 and not self.overwrite:
            raise ImportFailed(f"{self.target} exists; choose another name or ask to overwrite it", self.report)
        self.src = _open_source(self.source)
        try:
            self.caps = capabilities()
            self.report.engine = dict(self.caps)
            schema = self._schema()
            tables = self._plan(schema)
            self._remove(partial)
            from . import connect

            self.db = connect(partial, memory_budget=self.memory_budget, background=False)
            try:
                self._fill(tables, schema)
                self._sort_report(tables)
            finally:
                db, self.db = self.db, None
                db.close()
            del db
            os.replace(partial, self.target)
        except BaseException as e:
            if self.db is not None:
                try:
                    self.db.close()
                except Exception:
                    pass
                self.db = None
            self._remove(partial, quiet=True)
            if isinstance(e, ImportFailed):
                e.report = e.report or self.report
                raise
            if isinstance(e, (sqlite3.Error, Error)):
                raise ImportFailed(f"{type(e).__name__}: {e}", self.report) from e
            raise
        finally:
            self.src.close()
        self.report.seconds = time.perf_counter() - started
        return self.report

    def _sort_report(self, tables: list) -> None:
        """Each section of the report table by table, in the order of the tables (a column
        planned again while it was copied said its part last)."""
        low = sqltext._ascii_lower
        position = {low(t.name): i for i, t in enumerate(tables)}
        owners = {low(ix.name): low(t.name) for t in tables for ix in t.indexes}
        owners.update({low(x.where[6:]): low(t.name) for t in tables for x in t.dropped_indexes})
        names = sorted(position, key=len, reverse=True)
        last = len(position)

        def key(item: Item) -> int:
            kind, _, rest = item.where.partition(" ")
            if kind == "table":
                return position.get(low(rest), last)
            if kind == "index":
                return position.get(owners.get(low(rest), ""), last)
            where = low(item.where)
            return next((position[n] for n in names if where.startswith(n + ".")), last)

        for section in (self.report.carried, self.report.decisions, self.report.changed, self.report.not_carried, self.report.suggestions, self.report.notes):
            section.sort(key=key)

    @staticmethod
    def _remove(path: str, quiet: bool = False) -> None:
        if not os.path.exists(path):
            return
        try:
            os.remove(path)
        except OSError as e:
            if not quiet:
                raise ImportFailed(f"{path} is left from an import and cannot be removed (is another import writing it?): {e}") from e

    def _overrides(self, given: dict) -> dict:
        out = {}
        for key, kind in given.items():
            if isinstance(key, tuple):
                table, column = key
            else:
                table, _, column = str(key).rpartition(".")
            if not table or not column:
                raise ImportFailed(f"column_types: {key!r} is not table.column")
            out[(sqltext._ascii_lower(table), sqltext._ascii_lower(column))] = _parse_override(str(kind))
        return out

    def _tick(self, table: str, phase: str, done: int, total: int, force: bool = False) -> None:
        if self.progress is None:
            return
        now = time.perf_counter()
        if force or now - self._last_progress >= 0.2:
            self._last_progress = now
            self.progress(table, phase, done, total)

    # ---- the schema ----

    def _schema(self) -> dict:
        rows = self.src.execute("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY rowid").fetchall()
        kinds = {}
        try:
            for _schema, name, kind, *_ in self.src.execute("PRAGMA main.table_list"):
                kinds[name] = kind
        except sqlite3.Error:
            pass
        virtual = {}
        for kind, name, _tbl, sql in rows:
            if kind == "table" and sql and sql.lstrip().upper().startswith("CREATE VIRTUAL"):
                parsed = sqltext.parse_virtual_table(sql)
                virtual[name] = parsed if parsed else ("?", [])
        shadows = set()
        for name, (module, _args) in virtual.items():
            for suffix in FTS_SHADOWS.get(module, ()):
                shadows.add(sqltext._ascii_lower(name + suffix))
        out = {"tables": [], "virtual": [], "views": [], "triggers": [], "internal": [], "indexes": {}}
        for kind, name, tbl, sql in rows:
            low = sqltext._ascii_lower(name)
            if kind == "table":
                if name in virtual:
                    out["virtual"].append((name, sql, *virtual[name]))
                elif kinds.get(name) == "shadow" or low in shadows:
                    continue
                elif low.startswith("sqlite_"):
                    out["internal"].append(name)
                else:
                    out["tables"].append((name, sql))
            elif kind == "view":
                out["views"].append((name, sql))
            elif kind == "trigger":
                out["triggers"].append((name, tbl, sql))
            elif kind == "index":
                out["indexes"][name] = sql
        return out

    # ---- planning ----

    def _plan(self, schema: dict) -> list[_Table]:
        tables = []
        for name, sql in schema["tables"]:
            tables.append(self._table(name, sql, schema["indexes"]))
        for name, sql, module, args in schema["virtual"]:
            t = self._virtual(name, sql, module, args)
            if t is not None:
                tables.append(t)
        for name in schema["internal"]:
            if sqltext._ascii_lower(name) == "sqlite_sequence":
                continue
            self.report.notes.append(Item(f"table {name}", "SQLite's own (statistics of the query planner); Qsql keeps its own and needs none of it"))
        too_long = [n for t in tables for n in [t.name, *(c.name for c in t.columns), *(i.name for i in t.indexes)] if len(n.encode("utf-8")) > NAME_LIMIT]
        if too_long:
            raise ImportFailed(f"names longer than Qsql's limit of {NAME_LIMIT} bytes: " + ", ".join(too_long), self.report)
        unknown = [f"{t}.{c}" for (t, c) in self.overrides if not any(sqltext._ascii_lower(x.name) == t and x.column(c) for x in tables)]
        if unknown:
            raise ImportFailed("column_types names columns that are not there: " + ", ".join(unknown), self.report)
        for t in tables:
            self._decide(t)
        self._order(tables)
        return tables

    def _table(self, name: str, sql: Optional[str], index_sql: dict, virtual: bool = False) -> _Table:
        cols = []
        try:
            info = self.src.execute("SELECT cid, name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?)", (name,)).fetchall()
        except sqlite3.OperationalError:
            # a SQLite before 3.26 (and before generated columns): table_info has it all
            info = self.src.execute("SELECT cid, name, type, \"notnull\", dflt_value, pk, 0 FROM pragma_table_info(?)", (name,)).fetchall()
        for cid, cname, declared, notnull, default, pk, hidden in info:
            if virtual and hidden:
                continue  # a virtual table's own columns (an FTS table's rank ...)
            cols.append(_Column(cname, cid, declared or "", bool(notnull), default, hidden, pk))
        t = _Table(name, cols)
        t.text = sqltext.parse_create_table(sql or "")
        if t.text:
            for c in cols:
                c.text = t.text.column(c.name)
        t.without_rowid = bool(t.text and t.text.without_rowid)
        t.has_rowid = not t.without_rowid
        t.pk = [c.name for c in sorted((c for c in cols if c.pk), key=lambda c: c.pk)]
        if t.has_rowid and len(t.pk) == 1:
            c = t.column(t.pk[0])
            if c.declared.upper() == "INTEGER" and not self.src.execute(f"SELECT 1 FROM {quote(name)} WHERE rowid IS NOT {quote(c.name)} LIMIT 1").fetchone():
                t.alias = c
        if t.has_rowid:
            t.rows, t.rowid_min, t.rowid_max = self.src.execute(f"SELECT count(*), min(rowid), max(rowid) FROM {quote(name)}").fetchone()
        else:
            t.rows = self.src.execute(f"SELECT count(*) FROM {quote(name)}").fetchone()[0]
        for _seq, iname, unique, origin, partial in self.src.execute("SELECT seq, name, \"unique\", origin, partial FROM pragma_index_list(?)", (name,)).fetchall():
            columns = []
            for _seqno, cid, cname, desc, coll, key in self.src.execute("SELECT seqno, cid, name, desc, coll, key FROM pragma_index_xinfo(?) ORDER BY seqno", (iname,)):
                if key:
                    columns.append((cname if cid >= 0 else ("rowid" if cid == -1 else None), bool(desc), coll))
            ix = _Index(iname, bool(unique), origin, bool(partial), columns, index_sql.get(iname))
            if origin == "u" and all(n and n != "rowid" for n, _d, _c in columns):
                # a UNIQUE constraint: it goes into CREATE TABLE
                t.uniques.append([n for n, _d, _c in columns])
            elif origin != "pk":
                t.indexes.append(ix)
        self._stats(t)
        if t.text and any(c.clause("primary key") and c.clause("primary key").autoincrement for c in t.text.columns):
            t.autoincrement = True
            try:
                row = self.src.execute("SELECT seq FROM sqlite_sequence WHERE name = ?", (name,)).fetchone()
                t.sequence = row[0] if row else None
            except sqlite3.Error:
                t.sequence = None
        return t

    def _virtual(self, name: str, sql: str, module: str, args: list) -> Optional[_Table]:
        where = f"table {name}"
        if module in ("fts3", "fts4", "fts5"):
            columns, options = sqltext.virtual_options(args)
            content = options.get("content")
            text_columns = ", ".join(quote(c) for c in columns)
            if content is not None and content == "":
                self.report.not_carried.append(Item(where, f"an {module} full-text index without content of its own (content=''): it holds no text to copy", sql))
                return None
            if content:
                self.report.not_carried.append(Item(where, f"an {module} full-text index over table {content}, whose rows are copied as that table", sql))
                self.report.suggestions.append(Item(where, "search the text with a retrieval index", f"CREATE RETRIEVAL INDEX {quote(name + '_ri')} ON {quote(content)} ({', '.join(quote(c) for c in columns if c.lower() != 'rowid')})"))
                return None
            try:
                t = self._table(name, None, {}, virtual=True)
            except sqlite3.Error as e:
                self.report.not_carried.append(Item(where, f"an {module} table this Python's SQLite cannot read ({e})", sql))
                return None
            t.module = module
            t.module_note = Item(where, f"an {module} full-text table: copied as an ordinary table with its {len(t.columns)} column(s) and its rows", sql)
            t.module_lost = Item(where, f"its {module} full-text index (MATCH): Qsql searches text with a retrieval index (see the suggestions)", sql)
            self.report.suggestions.append(Item(where, "search the text with a retrieval index", f"CREATE RETRIEVAL INDEX {quote(name + '_ri')} ON {quote(name)} ({text_columns})"))
            return t
        if module in ("rtree", "rtree_i32"):
            try:
                t = self._table(name, None, {}, virtual=True)
            except sqlite3.Error as e:
                self.report.not_carried.append(Item(where, f"an {module} table this Python's SQLite cannot read ({e})", sql))
                return None
            t.module = module
            t.alias = t.columns[0]
            t.pk = [t.alias.name]
            t.alias.stats.int_max = t.rowid_max
            t.module_note = Item(where, f"an {module} spatial index: copied as an ordinary table of its boxes ({', '.join(c.name for c in t.columns)})", sql)
            t.module_lost = Item(where, "its spatial index: Qsql has none; a search for boxes reads the whole table", sql)
            return t
        self.report.not_carried.append(Item(where, f"a virtual table of module {module}: Qsql has no virtual tables", sql))
        return None

    def _stats(self, t: _Table) -> None:
        """What each column holds. One scan says which kinds of value a column has (most
        have one); only the columns that need more are counted further: those of several
        kinds, the parts of keys (how long their values get), and declared booleans."""
        table = quote(t.name)
        mixed = []
        for start in range(0, len(t.columns), 150):
            part = t.columns[start : start + 150]
            exprs = [f"count({quote(c.name)}), min(nullif(typeof({quote(c.name)}), 'null')), max(nullif(typeof({quote(c.name)}), 'null'))" for c in part]
            row = self.src.execute(f"SELECT {', '.join(exprs)} FROM {table}").fetchone()
            for i, c in enumerate(part):
                count, low, high = row[3 * i : 3 * i + 3]
                s = c.stats
                s.nulls = t.rows - count
                if low is not None and low == high:
                    setattr(s, {"integer": "ints", "real": "reals", "text": "texts", "blob": "blobs"}[low], count)
                elif low is not None:
                    mixed.append(c)
        if mixed:
            exprs = []
            for c in mixed:
                q = quote(c.name)
                exprs += [f"sum(typeof({q}) = '{k}')" for k in ("integer", "real", "text", "blob")]
                exprs.append(f"sum(CASE WHEN typeof({q}) = 'integer' THEN {q} > {EXACT_IN_REAL} OR {q} < -{EXACT_IN_REAL} END)")
            row = self.src.execute(f"SELECT {', '.join(exprs)} FROM {table}").fetchone()
            for i, c in enumerate(mixed):
                s = c.stats
                s.ints, s.reals, s.texts, s.blobs, s.big = (x or 0 for x in row[5 * i : 5 * i + 5])
        keyed = {sqltext._ascii_lower(n) for n in t.pk} | {sqltext._ascii_lower(n) for cols in t.uniques for n in cols}
        keyed |= {sqltext._ascii_lower(n) for ix in t.indexes for n, _d, _c in ix.columns if n}
        sized = [c for c in t.columns if sqltext._ascii_lower(c.name) in keyed and (c.stats.texts or c.stats.blobs)]
        booleans = [c for c in t.columns if "BOOL" in c.declared.upper() and c.stats.classes == {"integer"}]
        exprs = [f"max(CASE WHEN typeof({quote(c.name)}) IN ('text', 'blob') THEN length(CAST({quote(c.name)} AS BLOB)) END)" for c in sized]
        exprs += [f"sum({quote(c.name)} NOT IN (0, 1))" for c in booleans]
        if t.alias is not None:
            exprs.append(f"max({quote(t.alias.name)})")
        if exprs:
            row = self.src.execute(f"SELECT {', '.join(exprs)} FROM {table}").fetchone()
            for c, v in zip(sized, row):
                c.stats.max_bytes = v or 0
            for c, v in zip(booleans, row[len(sized) :]):
                c.stats.not_bool = v or 0
            if t.alias is not None:
                t.alias.stats.int_max = row[-1]

    # ---- decisions ----

    def _decide(self, t: _Table) -> None:
        caps = self.caps
        if t.module_note is not None:
            self.report.decisions.append(t.module_note)
        # optional parts of CREATE TABLE that the engine takes
        for feature, cap in (("check", "check"), ("foreign key", "foreign_key"), ("generated", "generated"), ("collate", "collate"), ("default expression", "default_expression"), ("autoincrement", "autoincrement")):
            if caps.get(cap):
                t.features.add(feature)
        for c in t.columns:
            c.override = self.overrides.get((sqltext._ascii_lower(t.name), sqltext._ascii_lower(c.name)))
            gen = c.text.clause("generated") if c.text else None
            if gen is not None and "generated" in t.features:
                c.generated = gen
            self._column_type(t, c)
            self._classify_default(c)
        self._keys(t)
        self._rowids(t)
        if self._uses(t, "foreign key"):
            try:
                t.fk_violations = len(self.src.execute("SELECT 1 FROM pragma_foreign_key_check(?)", (t.name,)).fetchall())
            except sqlite3.Error:
                t.fk_violations = 0
            # an engine that checks foreign keys would refuse these rows
            t.fk_blocked = bool(t.fk_violations and self.caps.get("foreign_key_enforced"))

    def _classify_default(self, c: _Column) -> None:
        """What becomes of a column's DEFAULT: a literal Qsql takes, an expression (which
        only an engine with expression defaults takes), or nothing (and why)."""
        c.default_sql, c.default_kind, c.default_why = None, "none", ""
        text = c.default
        if text is None or c.generated is not None:
            return
        value, is_literal = _default_value(c.declared, text)
        if not is_literal:
            stripped = text.strip()
            if stripped.upper() in ("CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME"):
                c.default_sql = stripped.upper()
            elif stripped.startswith("(") and stripped.endswith(")"):
                c.default_sql = sqltext.requote(stripped)
            else:
                c.default_sql = f"({sqltext.requote(stripped)})"
            c.default_kind = "expression"
            return
        if value is None:
            return
        try:
            value = c.convert(value) if c.convert else value
        except Exception:
            value = None
        if isinstance(value, (bytes, bytearray)):
            if self.caps.get("default_blob") and _fits(c.type, value):
                c.default_sql, c.default_kind = sqltext.literal(value), "literal"
            else:
                c.default_kind, c.default_why = "lost", "this engine takes no BLOB as a DEFAULT"
            return
        if value is None or not _fits(c.type, value):
            c.default_kind, c.default_why = "lost", f"{text} is not {_a(c.type)}, and the column is {c.type} (see its type above)"
            return
        c.default_sql, c.default_kind = sqltext.literal(value), "literal"

    def _column_type(self, t: _Table, c: _Column) -> None:
        """Choose the column's type, the conversion of its values, and say why."""
        self._choose_type(t, c)
        # A REAL column of this engine has one zero, as a REAL column of SQLite has up to
        # 3.53 at least (it writes -0.0 as the integer 0). A SQLite that keeps the sign
        # there, and a column that was told to be REAL, hold a -0.0 that the copy cannot.
        # (`_verify` counts them, when a copy was not what SQLite holds.)
        if c.type == "REAL" and c.stats.neg_zero:
            inner = c.convert
            c.convert = _one_zero if inner is None else (lambda v, inner=inner: _one_zero(inner(v)))
            self.report.changed.append(Item(f"{t.name}.{c.name}", f"{c.stats.neg_zero:,} negative zero(s) (-0.0) are 0.0 now: a REAL column of Qsql has one zero"))

    def _choose_type(self, t: _Table, c: _Column) -> None:
        s = c.stats
        where = f"{t.name}.{c.name}"
        # a column planned again (texts that are not UTF-8 were found) says it anew
        self.report.decisions[:] = [x for x in self.report.decisions if x.where != where]
        self.report.changed[:] = [x for x in self.report.changed if x.where != where]
        classes = s.classes
        declared = c.declared.upper()
        affinity = _affinity(declared)
        if c.override is not None:
            self._override(t, c)
            return
        bad = s.bad_text
        c.convert = None
        if not classes:
            c.type = _type_for_declared(declared, affinity, self.caps)
            if c.type != _obvious(affinity) or not declared:
                self.report.decisions.append(Item(where, f"{c.type or 'no type'}: the column holds no value; chosen by its declared type {c.declared or '(none)'}"))
            return
        if affinity == "NUMERIC" and self.caps.get("numeric") and classes <= {"integer", "real"} and "BOOL" not in declared:
            # a NUMERIC column keeps integers and reals apart and takes either later, as
            # SQLite's does
            c.type = "NUMERIC"
            if not any(w in declared for w in ("NUM", "DEC")):
                self.report.decisions.append(Item(where, f"NUMERIC: declared {c.declared}; it holds {_classes_text(s)}, and a NUMERIC column keeps them as SQLite does"))
            return
        if classes == {"integer"}:
            c.type = "INTEGER"
        elif classes == {"real"} and s.neg_zero and affinity == "BLOB" and self.caps.get("untyped"):
            # SQLite keeps the sign of a zero in a column without a type; so does the copy
            c.type = ""
            self.report.decisions.append(Item(where, f"no type (ANY): declared {c.declared or 'without a type'}, and among its reals {s.neg_zero:,} negative zero(s) (-0.0), which a REAL column keeps as 0.0"))
            return
        elif classes == {"real"}:
            c.type = "REAL"
        elif classes == {"blob"}:
            c.type = "BLOB"
        elif classes == {"text"} and not bad:
            c.type = "TEXT"
        elif classes == {"integer", "real"} and not s.big and not self.caps.get("untyped"):
            c.type = "REAL"
            c.convert = _int_to_real
            self.report.decisions.append(Item(where, f"REAL: {s.ints:,} integer(s) beside {s.reals:,} real(s); the integers are stored as reals with the same value (3 becomes 3.0)"))
            return
        elif self.caps.get("untyped"):
            c.type = ""
            c.convert = _bad_text_as_blob if bad else None
            self.report.decisions.append(Item(where, f"no type (ANY): it holds {_classes_text(s)}" + (f" and {bad:,} text(s) that are not UTF-8" if bad else "") + ", which no one type keeps; a column without a type keeps each value as it is"))
            if bad:
                self.report.changed.append(Item(where, f"{bad:,} text(s) that are not valid UTF-8 are BLOBs of the same bytes (Qsql's texts are UTF-8)" + _examples(c.bad_examples)))
            return
        else:
            self._lossy(t, c)
            return
        # one kind of value: say so where the declared type would make one expect another
        # (an FTS table's columns have no type, and hold text)
        if c.type != _obvious(affinity) and not (t.module and c.type == "TEXT"):
            every = f"every value is {_a(next(iter(classes)))}"
            if any(w in declared for w in ("DATE", "TIME")):
                self.report.decisions.append(Item(where, f"{c.type}: declared {c.declared}, and {every}; the dates keep the form they had"))
            elif declared:
                self.report.decisions.append(Item(where, f"{c.type}: declared {c.declared}, and {every}"))
            else:
                self.report.decisions.append(Item(where, f"{c.type}: declared without a type, and {every}"))

    def _lossy(self, t: _Table, c: _Column) -> None:
        """A column no type of this engine keeps exactly: the type that keeps most values,
        and the others written in a way that is reported."""
        s = c.stats
        where = f"{t.name}.{c.name}"
        classes = s.classes
        what = _classes_text(s)
        if classes == {"integer", "real"}:
            c.type = "REAL"
            c.convert = _int_to_real
            self.report.decisions.append(Item(where, f"REAL: it holds {what}"))
            self.report.changed.append(Item(where, f"{s.big:,} integer(s) beyond 2^53 are reals now, the nearest a REAL holds" + self._sample(t, c, f"typeof({quote(c.name)}) = 'integer' AND ({quote(c.name)} > {EXACT_IN_REAL} OR {quote(c.name)} < -{EXACT_IN_REAL})", _int_to_real)))
            return
        if "blob" in classes or s.bad_text:
            c.type = "BLOB"
            c.convert = _as_bytes
            others = s.ints + s.reals + s.texts - s.bad_text
            self.report.decisions.append(Item(where, f"BLOB: it holds {what}" + (f" and {s.bad_text:,} text(s) that are not UTF-8" if s.bad_text else "") + "; this engine has no column that keeps values of several types"))
            if others:
                self.report.changed.append(Item(where, f"{others:,} value(s) that were not BLOBs are BLOBs of their text in UTF-8 (5 becomes b'5')" + self._sample(t, c, f"typeof({quote(c.name)}) <> 'blob'", _as_bytes)))
            if s.bad_text:
                self.report.changed.append(Item(where, f"{s.bad_text:,} text(s) that are not valid UTF-8 are BLOBs of the same bytes (Qsql's texts are UTF-8)" + _examples(c.bad_examples)))
            return
        c.type = "TEXT"
        c.convert = _as_text
        numbers = s.ints + s.reals
        self.report.decisions.append(Item(where, f"TEXT: it holds {what}; this engine has no column that keeps values of several types"))
        self.report.changed.append(Item(where, f"{numbers:,} number(s) are TEXT now, written as their exact decimal digits (5 becomes '5')" + self._sample(t, c, f"typeof({quote(c.name)}) IN ('integer', 'real')", _as_text)))

    def _sample(self, t: _Table, c: _Column, condition: str, convert: Callable) -> str:
        key = _key_expr(t)
        self.src.text_factory = _lenient
        try:
            rows = self.src.execute(f"SELECT {key}, {quote(c.name)} FROM {quote(t.name)} WHERE ({condition}) AND {quote(c.name)} IS NOT NULL LIMIT 3").fetchall()
        finally:
            self.src.text_factory = str
        return _examples([(_key_label(t, k), v, convert(v)) for k, v in rows])

    def _override(self, t: _Table, c: _Column) -> None:
        kind, dim = c.override
        where = f"{t.name}.{c.name}"
        c.type = kind if kind != "VECTOR" else f"VECTOR({dim})"
        c.convert = _override_converter(where, kind, dim)
        c.canon_json = kind == "JSON"
        self.report.decisions.append(Item(where, f"{c.type}, as asked (declared {c.declared or 'without a type'}; it holds {_classes_text(c.stats)})"))

    def _keys(self, t: _Table) -> None:
        where = f"table {t.name}"
        kept = []
        for cols in t.uniques:
            columns = [t.column(n) for n in cols]
            unkeyable = [c.name for c in columns if c.type == "JSON" or c.type.startswith("VECTOR")]
            if unkeyable:
                self.report.not_carried.append(Item(where, f"UNIQUE ({', '.join(cols)}): {', '.join(unkeyable)} cannot be part of a key in Qsql"))
            elif self._too_long(t, columns, extra=0):
                self.report.not_carried.append(Item(where, f"UNIQUE ({', '.join(cols)}): a value is longer than Qsql's {KEY_LIMIT} bytes for a key"))
            else:
                kept.append(cols)
        t.uniques = kept
        if t.alias is not None:
            t.target_pk = [t.alias.name]
            t.rowid_mode = "alias"
            return
        if not t.pk:
            return
        cols = [t.column(n) for n in t.pk]
        nulls = sum(c.stats.nulls for c in cols)
        unkeyable = [c.name for c in cols if c.type == "JSON" or c.type.startswith("VECTOR")]
        if unkeyable:
            self.report.not_carried.append(Item(where, f"its primary key ({', '.join(t.pk)}): {', '.join(unkeyable)} cannot be part of a key in Qsql"))
            return
        if self._too_long(t, cols, extra=0):
            self.report.not_carried.append(Item(where, f"its primary key ({', '.join(t.pk)}): a key is longer than Qsql's {KEY_LIMIT} bytes"))
            return
        if nulls and not t.without_rowid:
            t.pk_as_unique = True
            nulled = self.src.execute(f"SELECT count(*) FROM {quote(t.name)} WHERE {' OR '.join(quote(c.name) + ' IS NULL' for c in cols)}").fetchone()[0]
            self.report.decisions.append(Item(where, f"UNIQUE ({', '.join(t.pk)}) instead of PRIMARY KEY: {nulled:,} row(s) have NULL in it, which SQLite allows in the primary key of a table with rowids and Qsql does not; UNIQUE keeps the rows apart in the same way"))
            return
        t.target_pk = list(t.pk)
        if t.has_rowid:
            self.report.notes.append(Item(where, "SQLite gave its rows row numbers beside the primary key; in Qsql a table with a primary key has none (rowid is not there)"))

    def _too_long(self, t: _Table, cols: list, extra: int) -> bool:
        """Whether a key over these columns may be longer than an index entry can be."""
        bound = sum(_key_bytes(c) for c in cols) + extra
        if bound <= KEY_LIMIT - 16:
            return False
        sizes = " + ".join(f"coalesce(length(CAST({quote(c.name)} AS BLOB)), 0) + 9" for c in cols)
        longest = self.src.execute(f"SELECT max({sizes}) FROM {quote(t.name)}").fetchone()[0] or 0
        return longest + extra > KEY_LIMIT - 16

    def _rowids(self, t: _Table) -> None:
        """How the row numbers of a table without a primary key come over."""
        if t.rowid_mode == "alias" or not t.has_rowid or t.target_pk:
            return
        where = f"table {t.name}"
        if t.module and t.module.startswith("fts") and not t.column("rowid"):
            # the rowid of a full-text table is the document's number, and a search with a
            # retrieval index gives the columns of its table: it has to be one
            t.rowid_mode = "column"
            self.report.decisions.append(Item(where, 'its row numbers are a column "rowid" INTEGER PRIMARY KEY, so that a search with a retrieval index on it gives them back'))
            return
        if t.rows == 0 or (t.rowid_min == 1 and t.rowid_max == t.rows):
            # Qsql numbers rows from 1 as they come, and they come in rowid order
            t.rowid_mode = "same"
            return
        if self.caps.get("rowid_insert"):
            t.rowid_mode = "explicit"
            return
        if self.keep_rowids and not t.column("rowid"):
            t.rowid_mode = "column"
            self.report.decisions.append(Item(where, f'a column "rowid" INTEGER PRIMARY KEY that keeps its row numbers: they have gaps ({t.rows:,} rows numbered {t.rowid_min} to {t.rowid_max}), and Qsql numbers the rows of a table without a primary key itself, from 1. SELECT rowid gives what it gave; SELECT * shows the column too'))
            return
        t.rowid_mode = "renumbered"
        self.report.not_carried.append(Item(where, f"its row numbers: they had gaps ({t.rows:,} rows numbered {t.rowid_min} to {t.rowid_max}); the rows are numbered 1 to {t.rows:,} in the same order"))

    def _order(self, tables: list[_Table]) -> None:
        """Tables a foreign key refers to come before the tables that refer to them."""
        if not self.caps.get("foreign_key_enforced") or self.caps.get("foreign_keys_pragma"):
            return
        names = {sqltext._ascii_lower(t.name): t for t in tables}
        order, seen = [], set()

        def visit(t, path):
            key = sqltext._ascii_lower(t.name)
            if key in seen or key in path:
                return
            path.add(key)
            for parent in self._parents(t):
                if parent in names:
                    visit(names[parent], path)
            seen.add(key)
            order.append(t)

        for t in tables:
            visit(t, set())
        tables[:] = order

    def _parents(self, t: _Table) -> list[str]:
        try:
            return [sqltext._ascii_lower(r[0]) for r in self.src.execute("SELECT DISTINCT \"table\" FROM pragma_foreign_key_list(?)", (t.name,))]
        except sqlite3.Error:
            return []

    # ---- writing ----

    def _fill(self, tables: list[_Table], schema: dict) -> None:
        if self.caps.get("foreign_keys_pragma"):
            self.db.execute("PRAGMA foreign_keys = OFF")
        for t in tables:
            self._copy(t)
        if self.caps.get("foreign_keys_pragma"):
            self.db.execute("PRAGMA foreign_keys = ON")
        self._views(schema["views"])
        self._triggers(schema["triggers"])
        self._settings()
        for t in tables:
            self._report_table(t)

    def _copy(self, t: _Table) -> None:
        for _attempt in range(8):
            try:
                self._create(t)
                # indexes made before the rows grow with them: an index made over rows that
                # are there already is sorted in memory, which took more than the rows did
                self._indexes(t)
                self._counter(t)
                self._load(t)
                self._sequence(t)
                self._check_counter(t)
                self._verify(t)
                return
            except _Retry as r:
                if self.db.in_transaction:
                    self.db.rollback()
                try:
                    self.db.execute(f"DROP TABLE IF EXISTS {quote(t.name)}")
                except Error:
                    pass
                r.change(t)
        raise ImportFailed(f"table {t.name}: could not be copied after several changes of plan", self.report)

    def _create(self, t: _Table) -> None:
        """CREATE TABLE with every optional part the engine takes; a part it refuses here
        after all is left out and reported."""
        while True:
            sql = self._create_sql(t)
            try:
                self.db.execute(sql)
                return
            except Error as e:
                left = [f for f in ("generated", "check", "foreign key", "collate", "default expression", "autoincrement") if f in t.features and self._uses(t, f)]
                if not left:
                    raise ImportFailed(f"table {t.name}: the engine refused {sql!r}: {e}", self.report) from e
                feature = left[0]
                t.features.discard(feature)
                t.dropped[feature] = str(e)
                if feature == "generated":
                    for c in t.columns:
                        if c.generated is not None:
                            c.generated = None

    def _uses(self, t: _Table, feature: str) -> bool:
        if feature == "generated":
            return any(c.generated is not None for c in t.columns)
        if feature == "autoincrement":
            return t.autoincrement
        if feature == "default expression":
            return any(c.default_kind == "expression" for c in t.columns)
        kinds = {"check": ("check",), "foreign key": ("references", "foreign key"), "collate": ("collate",)}[feature]
        if t.text is None:
            return False
        return any(cl.kind in kinds for cl in t.text.constraints) or any(cl.kind in kinds for c in t.columns if c.text for cl in c.text.clauses)

    def _create_sql(self, t: _Table) -> str:
        defs = []
        t.conflicts_kept = set()
        if t.rowid_mode == "column":
            defs.append('"rowid" INTEGER PRIMARY KEY')
        single_int_pk = len(t.target_pk) == 1 and t.column(t.target_pk[0]).type == "INTEGER"
        for c in t.columns:
            parts = [quote(c.name)]
            if c.type:
                parts.append(c.type)
            if single_int_pk and sqltext.same_name(c.name, t.target_pk[0]):
                parts.append("PRIMARY KEY" + self._on_conflict(t, "primary key", [c.name]))
                if t.autoincrement and "autoincrement" in t.features:
                    parts.append("AUTOINCREMENT")
            if c.generated is not None:
                parts.append(f"GENERATED ALWAYS AS ({sqltext.requote(c.generated.inner)}) {'STORED' if c.generated.stored else 'VIRTUAL'}")
            if c.notnull:
                parts.append("NOT NULL" + self._on_conflict(t, "not null", [c.name]))
            if self._default_kept(t, c):
                parts.append(f"DEFAULT {c.default_sql}")
            if c.text:
                for cl in c.text.clauses:
                    if cl.kind == "collate" and "collate" in t.features and self._collation_ok(cl.inner):
                        parts.append(f"COLLATE {cl.inner}")
                    elif cl.kind == "check" and "check" in t.features:
                        parts.append(sqltext.requote(cl.text))
                    elif cl.kind == "references" and "foreign key" in t.features and not t.fk_blocked:
                        parts.append(sqltext.requote(cl.text))
            defs.append(" ".join(parts))
        if t.target_pk and not single_int_pk:
            defs.append(f"PRIMARY KEY ({', '.join(quote(n) for n in t.target_pk)})" + self._on_conflict(t, "primary key", t.target_pk))
        if t.pk_as_unique:
            defs.append(f"UNIQUE ({', '.join(quote(n) for n in t.pk)})" + self._on_conflict(t, "primary key", t.pk))
        for cols in t.uniques:
            defs.append(f"UNIQUE ({', '.join(quote(n) for n in cols)})" + self._on_conflict(t, "unique", cols))
        if t.text:
            for cl in t.text.constraints:
                if cl.kind == "check" and "check" in t.features:
                    defs.append(sqltext.requote(cl.text))
                elif cl.kind == "foreign key" and "foreign key" in t.features and not t.fk_blocked:
                    defs.append(sqltext.requote(cl.text))
        # WITHOUT ROWID as written, where the engine takes it and the key came over
        tail = " WITHOUT ROWID" if t.without_rowid and self.caps.get("without_rowid") and t.target_pk == t.pk else ""
        return f"CREATE TABLE {quote(t.name)} (\n    " + ",\n    ".join(defs) + "\n)" + tail

    def _collation_ok(self, name: str) -> bool:
        n = name.upper()
        return n in ("BINARY", "NOCASE") or (n == "RTRIM" and bool(self.caps.get("collate_rtrim")))

    def _on_conflict(self, t: _Table, kind: str, columns: list) -> str:
        """The ON CONFLICT clause SQLite had on this constraint, where the engine takes it."""
        if not self.caps.get("on_conflict") or t.text is None:
            return ""
        want = {sqltext._ascii_lower(n) for n in columns}
        for cl in t.text.constraints:
            if cl.kind == kind and cl.on_conflict and {sqltext._ascii_lower(n) for n in cl.columns} == want:
                t.conflicts_kept.add(id(cl))
                return f" ON CONFLICT {cl.on_conflict}"
        if len(columns) == 1:
            column = t.text.column(columns[0])
            for cl in column.clauses if column else []:
                if cl.kind == kind and cl.on_conflict:
                    t.conflicts_kept.add(id(cl))
                    return f" ON CONFLICT {cl.on_conflict}"
        return ""

    @staticmethod
    def _default_kept(t: _Table, c: _Column) -> bool:
        return c.default_kind == "literal" or (c.default_kind == "expression" and "default expression" in t.features)

    def _counter(self, t: _Table) -> None:
        """An AUTOINCREMENT table never gives a number twice, also not one whose row was
        deleted. Qsql numbers new rows above the highest number it has given; a row with
        SQLite's highest is written and deleted, so that the next one is above it."""
        t.counter_set = False
        if not t.autoincrement or t.alias is None or t.sequence is None or t.sequence <= (t.alias.stats.int_max or 0):
            return
        if "autoincrement" in t.features and self.caps.get("sequence"):
            return  # sqlite_sequence is written after the rows (see _sequence)
        sql, values = self._placeholder_row(t, t.sequence)
        try:
            # two commits: a row written and deleted in one transaction moves no counter
            self.db.execute(sql, values)
            self.db.execute(f"DELETE FROM {quote(t.name)} WHERE {quote(t.alias.name)} = ?", [t.sequence])
            t.counter_set = True
        except Error as e:
            t.counter_error = str(e)

    def _placeholder_row(self, t: _Table, number: Optional[int]) -> tuple:
        """An INSERT of a row with `number` (None: the engine's next) and the least of values."""
        values = []
        names = []
        for c in t.written:
            if c is t.alias:
                if number is not None:
                    names.append(c.name)
                    values.append(number)
            elif c.notnull and not self._default_kept(t, c):
                names.append(c.name)
                values.append(_placeholder(c.type))
        if not names:
            return f"INSERT INTO {quote(t.name)} DEFAULT VALUES RETURNING {quote(t.alias.name)}", []
        return f"INSERT INTO {quote(t.name)} ({', '.join(quote(n) for n in names)}) VALUES ({', '.join('?' * len(values))}) RETURNING {quote(t.alias.name)}", values

    def _check_counter(self, t: _Table) -> None:
        """Whether the next row gets the number SQLite would give: a row is written in a
        transaction that is taken back. An engine that, as SQLite without AUTOINCREMENT,
        numbers after the highest row there gives a deleted number again."""
        if not t.counter_set or "autoincrement" in t.features:
            return
        sql, values = self._placeholder_row(t, None)
        self.db.begin()
        try:
            got = self.db.execute(sql, values).scalar()
        except Error as e:
            got, t.counter_error = None, f"what it gives next could not be tried ({e})"
        finally:
            self.db.rollback()
        if got is not None and got != t.sequence + 1:
            t.counter_set = False
            t.counter_error = f"this engine numbers a new row after the highest one there, as SQLite does without AUTOINCREMENT (it gives {got} next)"

    def _sequence(self, t: _Table) -> None:
        """An engine with SQLite's sqlite_sequence gets SQLite's number, once the rows (which
        move it to the highest of theirs) are in."""
        if not t.autoincrement or "autoincrement" not in t.features or not self.caps.get("sequence") or t.sequence is None:
            return
        try:
            now = self.db.execute("SELECT seq FROM sqlite_sequence WHERE name = ?", [t.name]).scalar()
            if now is None:
                self.db.execute("INSERT INTO sqlite_sequence (name, seq) VALUES (?, ?)", [t.name, t.sequence])
            elif now < t.sequence:
                self.db.execute("UPDATE sqlite_sequence SET seq = ? WHERE name = ?", [t.sequence, t.name])
            t.counter_set = True
        except Error as e:
            t.counter_error = str(e)

    def _select(self, t: _Table, columns: list[_Column], rowid: bool, by_key: bool = False) -> str:
        """The rows of a SQLite table in the order of its row numbers (the order they are
        written in), or `by_key`: in the order the copy keeps them, by its primary key."""
        cols = ", ".join(quote(c.name) for c in columns)
        head = "rowid, " if rowid else ""
        if by_key and t.target_pk and t.alias is None:
            order = " ORDER BY " + ", ".join(f"{quote(n)} COLLATE BINARY" for n in t.target_pk)
        else:
            order = " ORDER BY rowid" if t.has_rowid else ""
        return f"SELECT {head}{cols} FROM {quote(t.name)}{order}"

    def _target_rowid(self, t: _Table) -> Optional[str]:
        """The name the target's row number is written under, if it is written."""
        return {"explicit": "rowid", "column": "rowid"}.get(t.rowid_mode)

    def _load(self, t: _Table) -> None:
        columns = t.written
        rowid_name = self._target_rowid(t)
        names = ([rowid_name] if rowid_name else []) + [c.name for c in columns]
        if not names:
            return
        converters = [(i + (1 if rowid_name else 0), c.convert) for i, c in enumerate(columns) if c.convert]
        # how many rows a transaction and a statement take follows the size of the rows read
        batch, per_statement = 100, 1
        head = f"INSERT INTO {quote(t.name)} ({', '.join(quote(n) for n in names)}) VALUES "
        one = "(" + ", ".join("?" * len(names)) + ")"
        statements = {}
        self.src.text_factory = _lenient if t.bad_text_reader else str
        cur = self.src.cursor()
        done = 0
        try:
            cur.execute(self._select(t, columns, rowid=bool(rowid_name)))
            while True:
                rows = cur.fetchmany(batch)
                if not rows:
                    break
                if converters:
                    rows = [_converted(r, converters) for r in rows]
                size = max(16, sum(map(_row_bytes, rows[:: max(1, len(rows) // 100)])) // len(rows[:: max(1, len(rows) // 100)]))
                batch = max(1, min(20000, TARGET_BATCH_BYTES // size))
                per_statement = max(1, min(200, 2000 // len(names), STATEMENT_BYTES // size))
                self.db.begin()
                try:
                    for k in range(0, len(rows), per_statement):
                        chunk = rows[k : k + per_statement]
                        sql = statements.get(len(chunk))
                        if sql is None:
                            sql = statements[len(chunk)] = head + ", ".join([one] * len(chunk))
                        self.db.execute(sql, [v for row in chunk for v in row])
                    self.db.commit()
                except BaseException:
                    self.db.rollback()
                    raise
                done += len(rows)
                self._tick(t.name, "copy", done, t.rows)
        except sqlite3.OperationalError as e:
            if "decode" in str(e) and not t.bad_text_reader:
                raise _Retry(self._find_bad_text, str(e)) from e
            raise
        except ImportFailed:
            raise
        except Error as e:
            raise self._load_failure(t, e) from e
        finally:
            cur.close()
            self.src.text_factory = str
        self._tick(t.name, "copy", done, t.rows, force=True)

    def _load_failure(self, t: _Table, e: Error) -> Exception:
        """What to do about a row the engine refused: change the plan, or give up."""
        message = str(e)
        low = message.lower()
        named = next((ix for ix in t.indexes if low.startswith(f"invalid input: {ix.name.lower()}:")), None)
        if named is not None:
            # an index whose entry is longer than the engine takes: the table without it
            def change(t, named=named, message=message):
                t.indexes.remove(named)
                t.dropped_indexes.append(Item(f"index {named.name}", message, named.sql))
            return _Retry(change, message)
        if "the limit is" in low and "key" in low:
            if low.startswith("invalid input: primary key") and t.target_pk:
                def change(t, message=message):
                    self.report.not_carried.append(Item(f"table {t.name}", f"its primary key ({', '.join(t.target_pk)}): {message}"))
                    t.target_pk = []
                    self._rowids(t)
                return _Retry(change, message)
            if t.uniques or t.pk_as_unique:
                def change(t, message=message):
                    for cols in t.uniques:
                        self.report.not_carried.append(Item(f"table {t.name}", f"UNIQUE ({', '.join(cols)}): {message}"))
                    if t.pk_as_unique:
                        self.report.not_carried.append(Item(f"table {t.name}", f"UNIQUE ({', '.join(t.pk)}): {message}"))
                    t.uniques, t.pk_as_unique = [], False
                return _Retry(change, message)
        optional = [f for f in ("check", "foreign key", "generated", "collate") if f in t.features and self._uses(t, f)]
        if optional:
            guess = [f for f in optional if f.split()[0] in low] or optional

            def change(t, guess=guess, message=message):
                for f in guess:
                    t.features.discard(f)
                    t.dropped[f] = f"a row of SQLite was refused under it: {message}"
                    if f == "generated":
                        for c in t.columns:
                            c.generated = None
            return _Retry(change, message)
        return ImportFailed(f"table {t.name}: the engine refused a row: {message}", self.report)

    def _find_bad_text(self, t: _Table) -> None:
        """Read the table again, keeping the texts that are not UTF-8 as bytes, and plan
        their columns anew."""
        self.src.text_factory = _lenient
        try:
            key = _key_expr(t)
            for c in t.columns:
                c.stats.bad_text = 0
            cur = self.src.execute(f"SELECT {key}, {', '.join(quote(c.name) for c in t.columns)} FROM {quote(t.name)}")
            while True:
                rows = cur.fetchmany(5000)
                if not rows:
                    break
                for row in rows:
                    for c, v in zip(t.columns, row[1:]):
                        if isinstance(v, _BadText):
                            c.stats.bad_text += 1
                            if len(c.bad_examples) < 3:
                                c.bad_examples.append((_key_label(t, row[0]), bytes(v), bytes(v)))
        finally:
            self.src.text_factory = str
        t.bad_text_reader = True
        for c in t.columns:
            if c.stats.bad_text:
                self._column_type(t, c)
                self._classify_default(c)

    def _indexes(self, t: _Table) -> None:
        """The table's indexes: as written in SQLite when the engine takes that, else the
        nearest plain index, and the report says what that leaves out (once the table is
        copied: a table copied again makes them again)."""
        t.index_items = []
        for ix in t.indexes:
            where = f"index {ix.name}"
            names = [n for n, _d, _c in ix.columns]
            desc = any(d for _n, d, _c in ix.columns)
            # a collation the index has from its column is reported with the column
            written = ix.sql is not None and "COLLATE" in sqltext.words_of(ix.sql)
            colls = sorted({cl for _n, _d, cl in ix.columns if cl and cl.upper() != "BINARY"}) if written else []
            expression = any(n is None for n in names)
            plain = not expression and "rowid" not in names and not ix.partial and not desc and not colls
            cols = [t.column(n) for n in names if n and t.column(n) is not None]
            unkeyable = [c.name for c in cols if c.type == "JSON" or c.type.startswith("VECTOR")]
            if unkeyable:
                t.index_items.append(("not_carried", Item(where, f"{', '.join(unkeyable)} cannot be part of an index in Qsql", ix.sql)))
                continue
            extra = sum(_key_bytes(t.column(n)) for n in t.target_pk) if t.target_pk else 9
            if cols and self._too_long(t, cols, extra):
                t.index_items.append(("not_carried", Item(where, f"an entry would be longer than Qsql's {KEY_LIMIT} bytes", ix.sql)))
                continue
            simple = f"CREATE {'UNIQUE ' if ix.unique else ''}INDEX {quote(ix.name)} ON {quote(t.name)} ({', '.join(quote(c.name) for c in cols)})"
            if plain:
                self._run_ddl(t, where, simple, ix.sql)
                continue
            if ix.sql:
                try:
                    self.db.execute(sqltext.requote(ix.sql))
                    t.index_items.append(("carried", Item(where, "as written in SQLite", ix.sql)))
                    continue
                except Error as e:
                    refusal = str(e)
            else:
                refusal = "SQLite has no statement for it"
            if expression or "rowid" in names:
                t.index_items.append(("not_carried", Item(where, f"an index on an expression; the engine refused it ({refusal})", ix.sql)))
                continue
            if ix.partial and ix.unique:
                t.index_items.append(("not_carried", Item(where, f"a partial UNIQUE index (unique among the rows its WHERE picks); the engine refused it ({refusal})", ix.sql)))
                continue
            what = []
            if ix.partial:
                what.append("made over every row, as the engine refused its WHERE")
            if desc:
                what.append("made ascending, which serves the same queries (Qsql reads an index in either direction)")
            if colls:
                what.append(f"made without COLLATE {', '.join(colls)}: it tells case apart")
            if self._run_ddl(t, where, simple, ix.sql):
                if colls and ix.unique:
                    what[-1] = f"made without COLLATE {', '.join(colls)}: unique with case told apart, so 'A' and 'a' may both be there now"
                    t.index_items.append(("not_carried", Item(where, "; ".join(what), ix.sql)))
                else:
                    t.index_items.append(("decisions", Item(where, "; ".join(what), ix.sql)))

    def _run_ddl(self, t: _Table, where: str, sql: str, original: Optional[str]) -> bool:
        try:
            self.db.execute(sql)
            return True
        except Error as e:
            t.index_items.append(("not_carried", Item(where, f"the engine refused it: {e}", original or sql)))
            return False

    # ---- verification ----

    def _verify(self, t: _Table) -> None:
        """Read every row back from both sides and compare every value, with its type. Both
        are read in the order of the copy's key and compared row by row; where that order is
        not SQLite's (keys of several types), and where a row differs, an order-free digest of
        the rows decides (each row's values hashed, the hashes added up, in buckets), and the
        rows of the buckets that differ are compared to name them."""
        got = self.db.execute(f"SELECT count(*) FROM {quote(t.name)}").scalar()
        if got == t.rows and self._same_in_order(t):
            self._tick(t.name, "verify", t.rows * 2, t.rows * 2, force=True)
            return
        source = _Digest()
        target = _Digest()
        for row in self._source_rows(t):
            source.add(row)
            self._tick(t.name, "verify", source.rows, t.rows * 2)
        for row in self._target_rows(t):
            target.add(row)
            self._tick(t.name, "verify", t.rows + target.rows, t.rows * 2)
        if got == t.rows and source.equal(target):
            self._tick(t.name, "verify", t.rows * 2, t.rows * 2, force=True)
            return
        missing, extra = self._differences(t, source, target)
        zeros = self._negative_zeros(t)
        if zeros:
            def change(t, zeros=zeros):
                for c, n in zeros:
                    c.stats.neg_zero = n
                    self._column_type(t, c)
                    self._classify_default(c)
            raise _Retry(change, "negative zeros in REAL columns")
        generated = [c for c in t.columns if c.generated is not None]
        if generated and "generated" in t.features:
            def change(t, missing=missing, extra=extra):
                t.features.discard("generated")
                t.dropped["generated"] = "Qsql computed other values than SQLite had" + _row_pairs(missing, extra)
                for c in t.columns:
                    c.generated = None
            raise _Retry(change, "generated columns differ")
        raise ImportFailed(
            f"table {t.name}: the copy is not what SQLite holds ({t.rows:,} rows there, {got:,} here)" + _row_pairs(missing, extra),
            self.report,
        )

    def _negative_zeros(self, t: _Table) -> list:
        """The columns the copy has as REAL in which SQLite holds a -0.0 that was not known
        of, with how many. (SQLite writes -0.0 as '0.0' and has no function everywhere that
        tells the two apart, so the zeros are read.)"""
        columns = [c for c in t.columns if c.type == "REAL" and c.generated is None and not c.stats.neg_zero]
        if not columns:
            return []
        counts = [0] * len(columns)
        names = [quote(c.name) for c in columns]
        cur = self.src.execute(f"SELECT {', '.join(names)} FROM {quote(t.name)} WHERE " + " OR ".join(f"{q} = 0" for q in names))
        while True:
            rows = cur.fetchmany(5000)
            if not rows:
                break
            for row in rows:
                for i, v in enumerate(row):
                    if type(v) is float and v == 0.0 and math.copysign(1.0, v) < 0:
                        counts[i] += 1
        return [(c, n) for c, n in zip(columns, counts) if n]

    def _columns_compared(self, t: _Table) -> list[_Column]:
        return t.columns

    def _same_in_order(self, t: _Table) -> bool:
        done = 0
        for a, b in itertools.zip_longest(self._source_rows(t, by_key=True), self._target_rows(t)):
            if a is None or b is None or not _same_row(a, b):
                return False
            done += 1
            if not done % 4096:
                self._tick(t.name, "verify", done * 2, t.rows * 2)
        return True

    def _source_rows(self, t: _Table, by_key: bool = False) -> Iterator[tuple]:
        """The rows of SQLite as the target should hold them."""
        columns = self._columns_compared(t)
        rowid = t.rowid_mode in ("same", "explicit", "column")
        converters = [(i + (1 if rowid else 0), c.convert) for i, c in enumerate(columns) if c.convert]
        json_cols = [i + (1 if rowid else 0) for i, c in enumerate(columns) if c.canon_json]
        self.src.text_factory = _lenient if t.bad_text_reader else str
        cur = self.src.cursor()
        try:
            cur.execute(self._select(t, columns, rowid=rowid, by_key=by_key))
            while True:
                rows = cur.fetchmany(5000)
                if not rows:
                    break
                for row in rows:
                    if converters:
                        row = _converted(row, converters)
                    if json_cols:
                        row = _canon_json(row, json_cols, parse=True)
                    yield tuple(row)
        finally:
            cur.close()
            self.src.text_factory = str

    def _target_rows(self, t: _Table) -> Iterator[tuple]:
        columns = self._columns_compared(t)
        rowid = t.rowid_mode in ("same", "explicit", "column")
        names = (["rowid"] if rowid else []) + [c.name for c in columns]
        json_cols = [i + (1 if rowid else 0) for i, c in enumerate(columns) if c.canon_json]
        key = list(t.target_pk) if t.target_pk else ["rowid"]
        for row in pages(self.db, t.name, names, key):
            if json_cols:
                row = _canon_json(row, json_cols)
            yield tuple(row)

    def _differences(self, t: _Table, source: "_Digest", target: "_Digest") -> tuple[list, list]:
        """Rows of SQLite not in the copy, and rows of the copy not in SQLite (a few)."""
        buckets = [b for b in range(_Digest.BUCKETS) if source.sums[b] != target.sums[b] or source.counts[b] != target.counts[b]][:2]
        a, b = Counter(), Counter()
        for row in self._source_rows(t):
            if _Digest.bucket(row) in buckets:
                a[repr(row)] += 1
        for row in self._target_rows(t):
            if _Digest.bucket(row) in buckets:
                b[repr(row)] += 1
        return list((a - b).elements())[:3], list((b - a).elements())[:3]

    # ---- views, triggers, settings ----

    def _views(self, views: list) -> None:
        if not views:
            return
        if not self.caps.get("view"):
            for name, sql in views:
                self.report.not_carried.append(Item(f"view {name}", "this engine has no views", sql))
            return
        left = list(views)
        errors = {}
        while left:
            progress = False
            for name, sql in list(left):
                try:
                    self.db.execute(sqltext.requote(sql))
                    self.report.carried.append(Item(f"view {name}", "as written in SQLite"))
                    left.remove((name, sql))
                    progress = True
                except Error as e:
                    errors[name] = str(e)
            if not progress:
                break
        for name, sql in left:
            self.report.not_carried.append(Item(f"view {name}", f"the engine refused it: {errors[name]}", sql))

    def _triggers(self, triggers: list) -> None:
        if not triggers:
            return
        if not self.caps.get("trigger"):
            for name, _tbl, sql in triggers:
                self.report.not_carried.append(Item(f"trigger {name}", "this engine has no triggers", sql))
            return
        for name, _tbl, sql in triggers:
            try:
                self.db.execute(sqltext.requote(sql))
                self.report.carried.append(Item(f"trigger {name}", "as written in SQLite"))
            except Error as e:
                self.report.not_carried.append(Item(f"trigger {name}", f"the engine refused it: {e}", sql))

    def _settings(self) -> None:
        for pragma in ("user_version", "application_id"):
            value = self.src.execute(f"PRAGMA {pragma}").fetchone()[0]
            if not value:
                continue
            if self.caps.get(pragma):
                self.db.execute(f"PRAGMA {pragma} = {int(value)}")
                self.report.carried.append(Item(f"PRAGMA {pragma}", str(value)))
            else:
                self.report.not_carried.append(Item(f"PRAGMA {pragma}", f"it was {value}; this engine keeps no such number (a program that reads it to know the version of its schema must keep it elsewhere)"))

    # ---- the report of a table ----

    def _report_table(self, t: _Table) -> None:
        where = f"table {t.name}"
        source = "table" if t.module is None else f"{t.module} table"
        self.report.tables.append(TableResult(t.name, t.rows, True, "every value compared", source))
        for section, item in t.index_items:
            getattr(self.report, section).append(item)
        if t.module_lost is not None:
            self.report.not_carried.append(t.module_lost)
        self.report.not_carried.extend(t.dropped_indexes)
        if t.without_rowid and self.caps.get("without_rowid") and t.target_pk == t.pk:
            self.report.carried.append(Item(where, "WITHOUT ROWID"))
        elif t.without_rowid:
            self.report.notes.append(Item(where, "WITHOUT ROWID: a table with a primary key in Qsql is kept in the order of that key, which is what WITHOUT ROWID asks for"))
        names = {"check": "CHECK", "foreign key": "FOREIGN KEY", "generated": "GENERATED", "collate": "COLLATE", "default expression": "DEFAULT"}
        if "collate" in t.features and "collate" not in t.dropped and t.text:
            # collations the engine has come over; the others are named one by one
            for c in t.text.columns:
                for cl in c.clauses:
                    if cl.kind == "collate" and not self._collation_ok(cl.inner):
                        self.report.not_carried.append(Item(f"{t.name}.{c.name}", f"COLLATE {cl.inner}: a column of this engine is BINARY or NOCASE; the column compares by its bytes"))
        for feature, label in names.items():
            clauses = self._clauses(t, feature)
            if feature == "collate" and "collate" in t.features and "collate" not in t.dropped:
                clauses = [x for x in clauses if self._collation_ok(x.rsplit(" ", 1)[-1])]
            if feature == "default expression":
                clauses = [f"{c.name} DEFAULT {c.default}" for c in t.columns if c.default_kind == "expression"]
            if not clauses:
                continue
            if feature in t.features and feature not in t.dropped and not (feature == "foreign key" and t.fk_blocked):
                self.report.carried.append(Item(where, f"{label}: " + "; ".join(clauses)))
                continue
            reason = t.dropped.get(feature) or self._why_not(feature)
            if feature == "generated":
                for c in t.columns:
                    cl = c.text.clause("generated") if c.text else None
                    if cl is not None:
                        self.report.not_carried.append(Item(f"{t.name}.{c.name}", f"GENERATED ALWAYS AS ({cl.inner}) {'STORED' if cl.stored else 'VIRTUAL'}: {reason}; the column holds the values SQLite had computed, and is not computed again when its row changes"))
                continue
            if feature == "foreign key" and t.fk_violations:
                orphans = f"{t.fk_violations:,} row(s) refer to rows that are not there (SQLite checks only when a program turns PRAGMA foreign_keys on)"
                reason = orphans if t.fk_blocked else f"{reason}; {orphans}"
            self.report.not_carried.append(Item(where, f"{label}: " + "; ".join(clauses) + f" ({reason})"))
        for c in t.columns:
            if c.default_kind == "lost":
                self.report.not_carried.append(Item(f"{t.name}.{c.name}", f"DEFAULT {c.default}: {c.default_why}"))
        self._report_autoincrement(t)
        for cl in self._all_clauses(t):
            if cl.on_conflict and id(cl) in t.conflicts_kept:
                self.report.carried.append(Item(where, cl.text))
            elif cl.on_conflict:
                why = "Qsql has no ON CONFLICT clause in a table (write INSERT ... ON CONFLICT or INSERT OR REPLACE in the statements)" if not self.caps.get("on_conflict") else "its constraint did not come over (see above)"
                self.report.not_carried.append(Item(where, f"{cl.text}: {why}"))
        for c in t.columns:
            self._suggest(t, c)

    def _report_autoincrement(self, t: _Table) -> None:
        if not t.autoincrement or t.alias is None:
            return
        where = f"table {t.name}"
        top = t.alias.stats.int_max or 0
        clause = f"{t.alias.name} INTEGER PRIMARY KEY AUTOINCREMENT"
        if "autoincrement" in t.features and not t.counter_error:
            self.report.carried.append(Item(where, clause + (f"; numbers go on after {t.sequence}, as in SQLite" if t.sequence else "")))
        elif t.counter_set:
            self.report.notes.append(Item(where, f"{clause}: Qsql's INTEGER PRIMARY KEY gives new rows numbers above the highest it has given; it was set to SQLite's {t.sequence}, so the next row gets {t.sequence + 1}, as in SQLite"))
        elif t.counter_error:
            self.report.not_carried.append(Item(where, f"{clause}: SQLite had given numbers up to {t.sequence}, and the next row gets {top + 1}, a number SQLite gave before: {t.counter_error}"))
        else:
            self.report.notes.append(Item(where, f"{clause}: Qsql's INTEGER PRIMARY KEY gives new rows numbers above the highest it has given; the next row gets {max(top, t.sequence or 0) + 1}, as in SQLite"))

    def _why_not(self, feature: str) -> str:
        return {
            "check": "this engine has no CHECK constraints",
            "foreign key": "this engine has no foreign keys",
            "generated": "this engine has no generated columns",
            "collate": "this engine has no COLLATE: text compares by its bytes, with case",
            "default expression": "this engine takes only a literal as a DEFAULT",
            "autoincrement": "this engine has no AUTOINCREMENT",
        }[feature]

    def _all_clauses(self, t: _Table) -> list:
        if t.text is None:
            return []
        return list(t.text.constraints) + [cl for c in t.text.columns for cl in c.clauses]

    def _clauses(self, t: _Table, feature: str) -> list[str]:
        kinds = {"check": ("check",), "foreign key": ("references", "foreign key"), "generated": (), "collate": ("collate",), "default expression": (), "autoincrement": ()}[feature]
        if t.text is None:
            return []
        out = [cl.text for cl in t.text.constraints if cl.kind in kinds]
        for c in t.text.columns:
            out += [f"{c.name} {cl.text}" for cl in c.clauses if cl.kind in kinds]
        if feature == "generated":
            out = [f"{c.name} {c.clause('generated').text}" for c in t.text.columns if c.clause("generated")]
        return out

    def _suggest(self, t: _Table, c: _Column) -> None:
        """Types the column's values fit better than the one they have, checked against every
        value (after a look at the first ones, which most columns fail)."""
        s = c.stats
        where = f"{t.name}.{c.name}"
        if c.override is not None:
            return

        def ask(kind: str) -> str:
            return f'ask with column_types={{"{t.name}.{c.name}": "{kind}"}}, or qsql import --type "{t.name}.{c.name}={kind}"'

        if c.type == "TEXT" and s.texts and not s.bad_text:
            kind = self._text_kind(t, c)
            if kind and kind.startswith("VECTOR"):
                self.report.suggestions.append(Item(where, f"every value is a list of {kind[7:-1]} numbers: as {kind} it is a vector Qsql can search; " + ask(kind)))
            elif kind == "JSON":
                self.report.suggestions.append(Item(where, "every value is a JSON object or array: as JSON its values come back as dicts and lists, and text that is not JSON is refused; " + ask("JSON")))
        if c.type == "BLOB" and s.blobs:
            size = self._blob_vectors(t, c)
            if size:
                dim = size // 4
                self.report.suggestions.append(Item(where, f"every value is {size} bytes, which read as {dim} float32 numbers: as VECTOR({dim}) it is a vector Qsql can search; " + ask(f"VECTOR({dim})")))
        if c.type == "INTEGER" and "BOOL" in c.declared.upper() and s.ints and not s.not_bool:
            self.report.suggestions.append(Item(where, "declared BOOLEAN and every value is 0 or 1: Qsql has a BOOLEAN type (TRUE and FALSE; = 1 and = 0 still work); " + ask("BOOLEAN")))

    def _first(self, t: _Table, c: _Column, kind: str, n: int = 50) -> list:
        q = quote(c.name)
        return [r[0] for r in self.src.execute(f"SELECT {q} FROM {quote(t.name)} WHERE typeof({q}) = '{kind}' LIMIT {n}")]

    def _blob_vectors(self, t: _Table, c: _Column) -> Optional[int]:
        """The size of every BLOB of the column when each reads as float32 numbers."""
        first = self._first(t, c, "blob")
        size = len(first[0]) if first else 0
        if size < 8 or size % 4 or any(len(b) != size for b in first):
            return None
        for b in first:
            xs = struct.unpack(f"<{size // 4}f", b)
            # numbers that are not finite, huge, or all (nearly) zero: something else
            if not all(math.isfinite(x) and abs(x) < 1e6 for x in xs) or all(abs(x) < 1e-30 for x in xs):
                return None
        q = quote(c.name)
        lo, hi = self.src.execute(f"SELECT min(length({q})), max(length({q})) FROM {quote(t.name)} WHERE typeof({q}) = 'blob'").fetchone()
        return size if lo == hi == size else None

    def _text_kind(self, t: _Table, c: _Column) -> Optional[str]:
        """JSON when every text of the column is a JSON object or array; VECTOR(n) when every
        one is a list of n numbers."""
        first = self._first(t, c, "text")
        parsed = []
        for text in first:
            if text[:1] not in ("{", "["):
                return None
            try:
                parsed.append(json.loads(text))
            except ValueError:
                return None
        q = quote(c.name)
        table = quote(t.name)
        try:
            valid = self.src.execute(f"SELECT count(*) FROM {table} WHERE typeof({q}) = 'text' AND substr({q}, 1, 1) IN ('{{', '[') AND json_valid({q})").fetchone()[0]
        except sqlite3.Error:
            return None  # a SQLite without its JSON functions
        if valid != c.stats.texts:
            return None
        lists = all(isinstance(x, list) and len(x) >= 2 and all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in x) for x in parsed)
        if lists:
            n, lo, hi = self.src.execute(f"SELECT sum(json_type({q}) = 'array'), min(json_array_length({q})), max(json_array_length({q})) FROM {table} WHERE typeof({q}) = 'text'").fetchone()
            if n == c.stats.texts and lo == hi and lo >= 2 and lo == len(parsed[0]):
                others = self.src.execute(f"SELECT count(*) FROM {table}, json_each({table}.{q}) AS e WHERE typeof({table}.{q}) = 'text' AND e.type NOT IN ('integer', 'real')").fetchone()[0]
                if not others:
                    return f"VECTOR({lo})"
        return "JSON"


# ---- reading rows of a Qsql table a page at a time ----


def pages(db, table: str, columns: list[str], key: list[str], size: int = 2000) -> Iterator[tuple]:
    """Every row of `table` (the values of `columns`) in the order of `key`, read a page at a
    time so that memory does not grow with the table. `key` is the primary key, or
    ["rowid"] for a table without one."""

    def name(c: str) -> str:
        return "rowid" if c == "rowid" else quote(c)

    # the key's values are read first, and left out of what is given
    lead_in = len(key)
    cols = ", ".join([name(k) for k in key] + [name(c) for c in columns])
    keys = [name(k) for k in key]
    order = ", ".join(keys)
    base = f"SELECT {cols} FROM {quote(table)}"
    first = db.execute(f"{base} ORDER BY {order} LIMIT {size}").rows
    yield from (r[lead_in:] for r in first)
    if len(first) < size:
        return
    if len(key) == 1:
        last = first[-1][0]
        while True:
            rows = db.execute(f"{base} WHERE {keys[0]} > ? ORDER BY {order} LIMIT {size}", [last]).rows
            yield from (r[lead_in:] for r in rows)
            if len(rows) < size:
                return
            last = rows[-1][0]
    # a key of several columns: from the first column's last value on, skipping the rows
    # of that value given already
    last = first[-1][0]
    given = {r[:lead_in] for r in first if r[0] == last}
    limit = size
    while True:
        rows = db.execute(f"{base} WHERE {keys[0]} >= ? ORDER BY {order} LIMIT {limit + len(given)}", [last]).rows
        fresh = [r for r in rows if not (r[0] == last and r[:lead_in] in given)]
        yield from (r[lead_in:] for r in fresh)
        if len(rows) < limit + len(given):
            return
        if not fresh:
            # the rows of one value fill the page: take more at a time
            limit *= 2
            continue
        if fresh[-1][0] != last:
            last = fresh[-1][0]
            given = set()
        given |= {r[:lead_in] for r in fresh if r[0] == last}


# ---- digests ----


class _Digest:
    """Rows added up as 128-bit hashes, in buckets: equal for the same rows in any order."""

    BUCKETS = 1024
    MASK = (1 << 128) - 1

    def __init__(self):
        self.sums = [0] * self.BUCKETS
        self.counts = [0] * self.BUCKETS
        self.rows = 0

    @staticmethod
    def hash(row: tuple) -> int:
        return int.from_bytes(hashlib.blake2b(repr(row).encode("utf-8", "surrogatepass"), digest_size=16).digest(), "little")

    @classmethod
    def bucket(cls, row: tuple) -> int:
        return cls.hash(row) % cls.BUCKETS

    def add(self, row: tuple) -> None:
        h = self.hash(row)
        b = h % self.BUCKETS
        self.sums[b] = (self.sums[b] + h) & self.MASK
        self.counts[b] += 1
        self.rows += 1

    def equal(self, other: "_Digest") -> bool:
        return self.sums == other.sums and self.counts == other.counts


# ---- values ----


def _same_row(a: tuple, b: tuple) -> bool:
    """Equal values of the same types (1 is not 1.0 is not True), and -0.0 is not 0.0."""
    return a == b and list(map(type, a)) == list(map(type, b)) and (0.0 not in a or repr(a) == repr(b))


def _row_bytes(row) -> int:
    """About what a row takes: the bytes of its texts and BLOBs, 8 for anything else."""
    n = 0
    for v in row:
        if isinstance(v, (str, bytes)):
            n += len(v) + 8
        elif isinstance(v, list):
            n += 4 * len(v) + 8
        else:
            n += 8
    return n


def _converted(row: tuple, converters: list) -> list:
    row = list(row)
    for i, f in converters:
        v = row[i]
        if v is not None:
            row[i] = f(v)
    return row


def _canon_json(row, positions: list, parse: bool = False) -> list:
    """`row` with its JSON values written in one way; `parse`: they are JSON text yet."""
    row = list(row)
    for i in positions:
        v = row[i]
        row[i] = _json_text(json.loads(v) if parse and v is not None else v)
    return row


def _json_text(v: Any) -> Any:
    """A JSON value written so that equal values read the same: keys sorted, numbers to 15
    significant digits (the engine reads a JSON number to within its last digit)."""
    if v is None:
        return None

    def norm(x):
        if isinstance(x, float):
            return float(f"{x:.15g}")
        if isinstance(x, dict):
            return {k: norm(y) for k, y in x.items()}
        if isinstance(x, list):
            return [norm(y) for y in x]
        return x

    return json.dumps(norm(v), sort_keys=True, ensure_ascii=False)


def _int_to_real(v: Any) -> Any:
    return float(v) if type(v) is int else v


def _one_zero(v: Any) -> Any:
    return 0.0 if type(v) is float and v == 0.0 else v


def _as_text(v: Any) -> Any:
    if isinstance(v, str):
        return v
    if isinstance(v, float):
        return repr(v)
    if isinstance(v, int):
        return str(v)
    return v


def _as_bytes(v: Any) -> Any:
    if isinstance(v, _BadText):
        return bytes(v)
    if isinstance(v, bytes):
        return v
    return _as_text(v).encode("utf-8")


def _bad_text_as_blob(v: Any) -> Any:
    return bytes(v) if isinstance(v, _BadText) else v


def _parse_override(kind: str) -> tuple[str, int]:
    k = kind.strip().upper()
    if k.startswith("VECTOR"):
        inner = k[6:].strip()
        if inner.startswith("(") and inner.endswith(")") and inner[1:-1].strip().isdigit() and int(inner[1:-1]) > 0:
            return "VECTOR", int(inner[1:-1])
        raise ImportFailed(f"column_types: {kind!r}: write VECTOR(n) with the number of dimensions")
    if k in ("INTEGER", "REAL", "TEXT", "BLOB", "BOOLEAN", "JSON"):
        return k, 0
    raise ImportFailed(f"column_types: {kind!r} is not a type the import converts to (INTEGER, REAL, TEXT, BLOB, BOOLEAN, JSON, VECTOR(n))")


def _override_converter(where: str, kind: str, dim: int) -> Callable[[Any], Any]:
    def fail(v, why):
        raise ImportFailed(f"{where}: the value {v!r:.80} {why}")

    if kind == "VECTOR":
        def vector(v):
            if isinstance(v, (bytes, bytearray)):
                if len(v) != 4 * dim:
                    fail(v, f"is {len(v)} bytes, not {4 * dim} ({dim} float32 numbers)")
                return list(struct.unpack(f"<{dim}f", v))
            if isinstance(v, str):
                try:
                    xs = json.loads(v)
                except ValueError:
                    fail(v, "is not a list of numbers")
                if not isinstance(xs, list) or len(xs) != dim or not all(isinstance(x, (int, float)) and not isinstance(x, bool) for x in xs):
                    fail(v, f"is not a list of {dim} numbers")
                return [struct.unpack("<f", struct.pack("<f", float(x)))[0] for x in xs]
            fail(v, "is not a BLOB or a text of numbers")

        return vector
    if kind == "BOOLEAN":
        def boolean(v):
            if v in (0, 1) and not isinstance(v, (str, bytes)):
                return bool(v)
            fail(v, "is not 0 or 1")

        return boolean
    if kind == "JSON":
        # the text is written as it is (the engine reads it); compared, it is parsed
        def as_json(v):
            if not isinstance(v, str):
                fail(v, "is not a text")
            try:
                json.loads(v)
            except ValueError:
                fail(v, "is not JSON")
            return v

        return as_json
    if kind == "INTEGER":
        def integer(v):
            if isinstance(v, int):
                return v
            if isinstance(v, float) and v.is_integer():
                return int(v)
            if isinstance(v, str) and v.strip().lstrip("+-").isdigit():
                return int(v)
            fail(v, "is not an integer")

        return integer
    if kind == "REAL":
        def real(v):
            if isinstance(v, (int, float)):
                return float(v)
            try:
                return float(v)
            except (TypeError, ValueError):
                fail(v, "is not a number")

        return real
    if kind == "TEXT":
        def text(v):
            if isinstance(v, _BadText):
                fail(v, "is not UTF-8")
            if isinstance(v, bytes):
                try:
                    return v.decode("utf-8")
                except UnicodeDecodeError:
                    fail(v, "is not UTF-8")
            return _as_text(v)

        return text
    return _as_bytes


def _affinity(declared: str) -> str:
    """SQLite's rules for the affinity of a declared type."""
    d = declared.upper()
    if "INT" in d:
        return "INTEGER"
    if "CHAR" in d or "CLOB" in d or "TEXT" in d:
        return "TEXT"
    if not d or "BLOB" in d:
        return "BLOB"
    if "REAL" in d or "FLOA" in d or "DOUB" in d:
        return "REAL"
    return "NUMERIC"


def _obvious(affinity: str) -> str:
    return {"INTEGER": "INTEGER", "TEXT": "TEXT", "REAL": "REAL", "BLOB": "BLOB", "NUMERIC": "NUMERIC"}[affinity]


def _type_for_declared(declared: str, affinity: str, caps: dict) -> str:
    """The type of a column that holds no value: what its declared type says."""
    if affinity == "NUMERIC":
        if any(w in declared for w in ("DATE", "TIME")):
            return "TEXT"
        if "BOOL" in declared:
            return "INTEGER"
        if caps.get("numeric"):
            return "NUMERIC"
        return "REAL" if any(w in declared for w in ("DEC", "NUM", "MONEY")) else "INTEGER"
    if affinity == "BLOB" and not declared:
        return "" if caps.get("untyped") else "TEXT"
    return affinity


def _classes_text(s: _Stats) -> str:
    """'3 integers, 2 texts and 1 BLOB'."""
    parts = []
    for n, word in ((s.ints, "integer"), (s.reals, "real"), (s.texts - s.bad_text, "text"), (s.blobs, "BLOB")):
        if n:
            parts.append(f"{n:,} {word}{'s' if n != 1 else ''}")
    if not parts:
        return "no value"
    return ", ".join(parts[:-1]) + " and " + parts[-1] if len(parts) > 1 else parts[0]


def _a(word: str) -> str:
    """'an integer', 'a TEXT': the article for a type's name."""
    word = {"integer": "integer", "real": "real", "text": "text", "blob": "BLOB"}.get(word, word)
    return ("an " if word[:1].upper() in "AEIOU" or word.startswith("INTEGER") else "a ") + word


def _examples(rows: list) -> str:
    """' (for example rowid 7: 5 -> '5', ...)' of (where, before, after)."""
    if not rows:
        return ""
    shown = ", ".join(f"{k}: {_short(a)} -> {_short(b)}" for k, a, b in rows[:3])
    return f" (for example {shown})"


def _key_label(t: _Table, key: Any) -> str:
    """Which row: 'rowid 7', 'code 'hr'', '(a, b) ['x', 2]'."""
    if t.has_rowid:
        return f"rowid {key}"
    if len(t.pk) == 1:
        return f"{t.pk[0]} {_short(key, 40)}"
    return f"({', '.join(t.pk)}) {_short(key, 40)}"


def _row_pairs(missing: list, extra: list) -> str:
    out = ""
    if missing:
        out += "; in SQLite but not so in the copy: " + "; ".join(_short(m, 200) for m in missing)
    if extra:
        out += "; in the copy but not so in SQLite: " + "; ".join(_short(x, 200) for x in extra)
    return out


def _short(v: Any, n: int = 60) -> str:
    text = v if isinstance(v, str) and v.startswith("(") else repr(v)
    return text if len(text) <= n else text[: n - 1] + "…"


def _key_expr(t: _Table) -> str:
    if t.has_rowid:
        return "rowid"
    return quote(t.pk[0]) if len(t.pk) == 1 else "json_array(" + ", ".join(quote(n) for n in t.pk) + ")"


def _key_bytes(c: _Column) -> int:
    s = c.stats
    if s.texts or s.blobs:
        return (s.max_bytes or 0) + 9
    return 9


def _fits(kind: str, v: Any) -> bool:
    if kind == "":
        return True
    if kind == "INTEGER":
        return isinstance(v, int) and not isinstance(v, bool)
    if kind == "REAL":
        return isinstance(v, (int, float)) and not isinstance(v, bool)
    if kind == "TEXT":
        return isinstance(v, str)
    if kind == "BLOB":
        return isinstance(v, bytes)
    if kind == "BOOLEAN":
        return isinstance(v, bool)
    return False


def _placeholder(kind: str) -> Any:
    if kind.startswith("VECTOR"):
        return [0.0] * int(kind[7:-1])
    return {"INTEGER": 0, "REAL": 0.0, "TEXT": "", "BLOB": b"", "BOOLEAN": False, "JSON": "null"}.get(kind, 0)


def _default_value(declared: str, text: str) -> tuple[Any, bool]:
    """The value SQLite stores for a column's DEFAULT, and whether the DEFAULT is a literal
    (a constant written out) rather than an expression evaluated for each row."""
    sig = sqltext.significant(sqltext.tokens(text))
    inner = sig
    while len(inner) >= 2 and inner[0].text == "(" and inner[-1].text == ")":
        inner = inner[1:-1]
    signs = 0
    while signs < len(inner) and inner[signs].text in ("+", "-"):
        signs += 1
    rest = inner[signs:]
    literal = len(rest) == 1 and (rest[0].kind in ("number", "string", "blob") or rest[0].upper in ("NULL", "TRUE", "FALSE")) and not (signs and rest[0].kind != "number")
    if not literal:
        return None, False
    mem = sqlite3.connect(":memory:")
    try:
        mem.execute(f"CREATE TABLE d (x {declared} DEFAULT {text})")
        mem.execute("INSERT INTO d DEFAULT VALUES")
        return mem.execute("SELECT x FROM d").fetchone()[0], True
    except sqlite3.Error:
        return None, False
    finally:
        mem.close()
