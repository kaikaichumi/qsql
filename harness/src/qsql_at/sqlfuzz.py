"""Differential test of Qsql's relational SQL (milestone E7) against SQLite.

One seed builds the same three tables in a Qsql file and in an in-memory SQLite database,
then interleaves random writes (inserts, upserts, updates, deletes, transactions that commit
or roll back, indexes created and dropped) with random queries (filters, joins, grouping,
subqueries, set operations, ordering with limits, window functions, every kind of join,
recursive queries, row values, collations, JSON, and an aggregate and collations the program
registers, in Python, on both sides alike). Every statement runs on both sides; the
results must be the same rows (as a list when the query fixes a total order, as a multiset
otherwise), a statement that fails on one side must fail on the other, and after every batch
of writes the tables must hold the same rows. Along the way the Qsql file is checkpointed and
reopened, sometimes under a memory budget, so answers come from the delta, from the leaves
and through the page pool.

What a query computes has to be what SQLite computes, for values of any type: a fourth table
holds a column without a type (numbers, texts and BLOBs), texts that are numbers and texts
that are not, and large integers, and the generator compares across types (literals, columns,
joins, IN and CASE), computes with texts and BLOBs, divides by zero and overflows, and takes
texts as conditions. It stays inside what both systems store alike (a value fits its column's
type: storing is strict in Qsql), reals that are multiples of 0.5 (sums are exact in any
order), ASCII text, explicit primary keys, and updates of unique columns one row at a time
(SQLite checks uniqueness row by row, Qsql at the end of the statement).
"""

from __future__ import annotations

import base64
import json
import math
import os
import re
import random
import sqlite3
import tempfile
import time
from dataclasses import dataclass, field

WORDS = ["a", "ab", "abc", "Ab", "B", "b", "ba", "c", "cab", "d", "da", "e"]
# texts that are numbers, or begin with one, or look like one
NUMERIC_TEXTS = ["5", " 5", "5.0", "-3", "1e1", "12abc", "0x5", "", "7", "10", "2.5", "-0", ".5", "1.5x", "9223372036854775807", "abc"]
# (BLOBs that are UTF-8 text: SQLite gives their bytes as text, which Python has to read)
BLOBS = [b"", b"5", b"12", b"a", b"-1.5", b" 7"]
BIG = [9223372036854775807, -9223372036854775808, 4611686018427387904, 3037000500]

TABLES = {
    "t1": [("id", "int"), ("a", "int"), ("b", "int"), ("s", "text"), ("r", "real"), ("u", "int")],
    "t2": [("id", "int"), ("t1_id", "int"), ("c", "int"), ("s", "text")],
    "t3": [("k", "text"), ("n", "int"), ("v", "real"), ("w", "text")],
    "t4": [("id", "int"), ("i", "int"), ("t", "text"), ("x", "any"), ("r", "real")],
}
DDL = [
    "CREATE TABLE t1 (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER NOT NULL, s TEXT, r REAL, u INTEGER)",
    "CREATE TABLE t2 (id INTEGER PRIMARY KEY, t1_id INTEGER, c INTEGER, s TEXT)",
    "CREATE TABLE t3 (k TEXT, n INTEGER, v REAL, w TEXT, PRIMARY KEY (k, n))",
    "CREATE UNIQUE INDEX t1_u ON t1 (u)",
    "CREATE TABLE t4 (id INTEGER PRIMARY KEY, i INTEGER, t TEXT, x, r REAL)",
]
KEYS = {"t1": ["id"], "t2": ["id"], "t3": ["k", "n"], "t4": ["id"]}


def reverse(a: str, b: str) -> int:
    """A collation of the program: texts in the reverse of their order."""
    return (a < b) - (a > b)


def by_length(a: str, b: str) -> int:
    """Another: shorter texts first, texts of one length in their order (no two texts equal)."""
    return ((len(a), a) > (len(b), b)) - ((len(a), a) < (len(b), b))


COLLATIONS = {"rev": reverse, "bylen": by_length}


class SumOfSquares:
    """An aggregate of the program, a window function too: the sum of the integers' squares."""

    def __init__(self):
        self.total = 0

    def step(self, x):
        if isinstance(x, int):
            self.total += x * x

    def inverse(self, x):
        if isinstance(x, int):
            self.total -= x * x

    def value(self):
        return self.total

    finalize = value
INDEXABLE = [("t1", ["a"]), ("t1", ["s", "b"]), ("t1", ["b", "a"]), ("t2", ["t1_id"]), ("t2", ["c", "s"]), ("t2", ["s"]), ("t3", ["w"]), ("t3", ["n", "v"]), ("t3", ["v"]), ("t4", ["t"]), ("t4", ["x"]), ("t4", ["i"]), ("t4", ["x", "i"]), ("t4", ["r"]), ("t4", ["t", "x"])]


@dataclass
class Col:
    name: str  # as written in the query, qualified
    kind: str


@dataclass
class Report:
    seeds: int = 0
    statements: int = 0
    queries: int = 0
    writes: int = 0
    both_failed: int = 0
    # answers that differ only in which of equal numbers (1 and 1.0) a set operation,
    # DISTINCT or GROUP BY kept, or an ORDER BY put first: that depends on the order the rows
    # were read in, which differs (an index of SQLite's, a key of Qsql's)
    equal_numbers: int = 0
    too_long: int = 0
    reopens: int = 0
    table_checks: int = 0
    mismatches: list[str] = field(default_factory=list)
    seconds: float = 0.0


def lit(v) -> str:
    if v is None:
        return "NULL"
    if isinstance(v, str):
        return "'" + v + "'"
    if isinstance(v, bytes):
        return f"x'{v.hex()}'"
    return repr(v)


class Gen:
    def __init__(self, rng: random.Random):
        self.r = rng
        # values of the kind asked for only (what is written into a column of that type)
        self.strict = False

    # ---- values ----
    def value(self, kind: str, null: float = 0.15):
        if self.r.random() < null:
            return None
        if kind == "int":
            return self.r.randint(-5, 20)
        if kind == "real":
            return self.r.randint(-10, 40) / 2.0
        if kind == "any":
            # (large integers only here: arithmetic on them that is written into an INTEGER
            # column would overflow into a REAL, which Qsql does not store there)
            if self.r.random() < 0.1:
                return self.r.choice(BIG)
            return self.value(self.r.choice(["int", "real", "text", "text", "blob"]), 0)
        if kind == "blob":
            return self.r.choice(BLOBS)
        return self.r.choice(WORDS) if self.r.random() < 0.6 else self.r.choice(NUMERIC_TEXTS)

    def mixed(self, scope, depth=1) -> str:
        """An expression of any type: a column or a literal of any kind, or arithmetic, `||` or
        a function over such, divisions by zero and overflows included."""
        r = self.r
        if depth <= 0 or r.random() < 0.55:
            if scope and r.random() < 0.7:
                return r.choice(scope).name
            return lit(self.value("any", 0.05))
        x, y = self.mixed(scope, depth - 1), self.mixed(scope, depth - 1)
        return r.choice([
            f"({x} + {y})", f"({x} - {y})", f"({x} * {y})", f"({x} / {y})", f"({x} % {y})", f"({x} || {y})",
            f"(-{x})", f"({x} & {y})", f"({x} << 1)", f"(~{x})", f"({x} / 0)", f"({x} * 9223372036854775807)",
            f"coalesce({x}, {y})", f"iif({x}, {y}, 0)", f"CAST({x} AS {r.choice(['INTEGER', 'REAL', 'TEXT', 'NUMERIC', 'BLOB'])})",
            f"abs({x} % 1000)", f"length({x})", f"CASE {x} WHEN {y} THEN 1 WHEN 5 THEN 2 WHEN '5' THEN 3 ELSE 4 END", f"max({x}, {y})", f"min({x}, {y})", f"nullif({x}, {y})",
        ])

    def mixed_bool(self, scope, depth=1) -> str:
        """A condition over values of any type: compared across types, or a value as a condition."""
        r = self.r
        x, y = self.mixed(scope, depth), self.mixed(scope, depth)
        k = r.randint(0, 9)
        if k <= 3:
            return f"{x} {self.cmp()} {y}"
        if k == 4:
            return f"{x} {r.choice(['', 'NOT '])}IN ({', '.join(self.mixed(scope, 0) for _ in range(r.randint(1, 4)))})"
        if k == 5:
            return f"{x} {r.choice(['', 'NOT '])}BETWEEN {y} AND {self.mixed(scope, 0)}"
        if k == 6:
            return f"{x} IS {r.choice(['', 'NOT '])}{y}"
        if k == 7:
            return f"{r.choice(['', 'NOT '])}{x}"
        if k == 8:
            return f"({x} {r.choice(['AND', 'OR'])} {y})"
        return f"{x} {r.choice(['', 'NOT '])}LIKE {self.mixed(scope, 0)}"

    # ---- expressions ----
    def of(self, scope: list[Col], kind: str) -> list[Col]:
        return [c for c in scope if c.kind == kind]

    def int_(self, scope, depth=2) -> str:
        cols = self.of(scope, "int")
        pick = self.r.random()
        if depth <= 0 or pick < 0.45:
            if cols and self.r.random() < 0.8:
                return self.r.choice(cols).name
            return str(self.r.randint(-5, 20))
        x, y = self.int_(scope, depth - 1), self.int_(scope, depth - 1)
        if not self.strict and self.r.random() < 0.15:
            # a number of a text, a division by zero, an overflow
            other = self.mixed(scope, 0)
            return self.r.choice([f"({x} + {other})", f"({other} * 2)", f"({x} / 0)", f"({x} % 0)", f"({x} * {self.r.choice(BIG)})", f"(-{other})", f"({other} % 3)"])
        choice = self.r.randint(0, 12)
        if choice == 9:
            return f"({x} {self.r.choice(['&', '|'])} {y})"
        if choice == 10:
            return f"({x} {self.r.choice(['<<', '>>'])} {self.r.randint(-2, 3)})"
        if choice == 11:
            return self.r.choice([f"(~{x})", f"(-{x})", f"(+{x})", f"nullif({x}, {y})", f"iif({self.bool_(scope, depth - 1)}, {x}, {y})", f"max({x}, {y})", f"min({x}, {y})", f"sign({x})"])
        if choice == 12:
            return f"({self.bool_(scope, depth - 1)})"
        if choice == 0:
            return f"({x} + {y})"
        if choice == 1:
            return f"({x} - {y})"
        if choice == 2:
            return f"({x} * {self.r.randint(-3, 3)})"
        if choice == 3:
            return f"({x} / {self.r.choice([-3, -2, 2, 3, 5])})"
        if choice == 4:
            return f"({x} % {self.r.choice([2, 3, 7])})"
        if choice == 5:
            return f"abs({x})"
        if choice == 6:
            return f"coalesce({x}, {self.r.randint(-5, 20)})"
        if choice == 7 and self.of(scope, "text"):
            return f"length({self.text(scope, depth - 1)})"
        return f"CASE WHEN {self.bool_(scope, depth - 1)} THEN {x} ELSE {y} END"

    def real(self, scope, depth=2) -> str:
        cols = self.of(scope, "real")
        if depth <= 0 or self.r.random() < 0.5:
            if cols and self.r.random() < 0.8:
                return self.r.choice(cols).name
            return repr(self.r.randint(-10, 40) / 2.0)
        x = self.real(scope, depth - 1)
        choice = self.r.randint(0, 4)
        if choice == 0:
            return f"({x} + {self.int_(scope, depth - 1)})"
        if choice == 1:
            return f"({x} * {self.r.choice([-2, 0.5, 2, 4])})"
        if choice == 2:
            return f"abs({x})"
        if choice == 3:
            return f"coalesce({x}, {self.r.randint(-10, 40) / 2.0!r})"
        return f"({x} - {self.real(scope, depth - 1)})"

    def text(self, scope, depth=2) -> str:
        cols = self.of(scope, "text")
        if depth <= 0 or self.r.random() < 0.55:
            if cols and self.r.random() < 0.8:
                return self.r.choice(cols).name
            return lit(self.r.choice(WORDS))
        x = self.text(scope, depth - 1)
        choice = self.r.randint(0, 7)
        if choice == 6:
            return f"({x} || {self.int_(scope, depth - 1)})"
        if choice == 7:
            return self.r.choice([f"replace({x}, 'a', 'xy')", f"trim({x}, 'a')", f"substr({x}, {self.r.randint(-3, 3)}, {self.r.randint(-2, 3)})", f"iif({self.bool_(scope, depth - 1)}, {x}, 'z')", f"quote({x})", f"hex({x})", f"printf('%5s|%-3d', {x}, {self.int_(scope, depth - 1)})"])
        if choice == 0:
            return f"({x} || {self.text(scope, depth - 1)})"
        if choice == 1:
            return f"upper({x})"
        if choice == 2:
            return f"lower({x})"
        if choice == 3:
            return f"substr({x}, {self.r.randint(1, 3)}, {self.r.randint(0, 3)})"
        if choice == 4:
            return f"coalesce({x}, {lit(self.r.choice(WORDS))})"
        return f"CASE WHEN {self.bool_(scope, depth - 1)} THEN {x} ELSE {lit(self.r.choice(WORDS))} END"

    def cmp(self) -> str:
        return self.r.choice(["=", "!=", "<>", "<", "<=", ">", ">="])

    def bool_(self, scope, depth=2, subqueries=None) -> str:
        choice = self.r.random()
        if not self.strict and choice > 0.8:
            return self.mixed_bool(scope, min(depth, 1))
        if depth > 0 and choice < 0.3:
            x, y = self.bool_(scope, depth - 1, subqueries), self.bool_(scope, depth - 1, subqueries)
            return self.r.choice([f"({x} AND {y})", f"({x} OR {y})", f"(NOT {x})"])
        kinds = [k for k in ("int", "real", "text") if self.of(scope, k)] or ["int"]
        kind = self.r.choice(kinds)
        if self.r.random() < 0.15:
            return self.special(scope, depth - 1, kind)
        choice = self.r.randint(0, 9)
        if subqueries and choice >= 8:
            return self.r.choice(subqueries)()
        if kind == "int":
            x = self.int_(scope, depth - 1)
            if choice <= 3:
                return f"{x} {self.cmp()} {self.int_(scope, depth - 1)}"
            if choice == 4:
                return f"{x} IN ({', '.join(str(self.r.randint(-5, 20)) for _ in range(self.r.randint(1, 4)))})"
            if choice == 5:
                lo = self.r.randint(-5, 15)
                return f"{x} {self.r.choice(['', 'NOT '])}BETWEEN {lo} AND {lo + self.r.randint(0, 8)}"
            if choice == 6:
                return f"{x} IS {self.r.choice(['', 'NOT '])}NULL"
            if choice == 7 and self.of(scope, "real"):
                return f"{x} {self.cmp()} {self.real(scope, depth - 1)}"
            return f"{x} {self.cmp()} {self.r.randint(-5, 20)}"
        if kind == "real":
            x = self.real(scope, depth - 1)
            if choice <= 4:
                return f"{x} {self.cmp()} {self.real(scope, depth - 1)}"
            if choice == 5:
                return f"{x} IS {self.r.choice(['', 'NOT '])}NULL"
            return f"{x} {self.cmp()} {self.int_(scope, depth - 1)}"
        x = self.text(scope, depth - 1)
        if choice <= 3:
            return f"{x} {self.cmp()} {self.text(scope, depth - 1)}"
        if choice <= 5:
            pattern = self.r.choice(["a%", "%b", "%a%", "_b%", "c_b", "%", "ab", "_", "%d_"])
            return f"{x} {self.r.choice(['', 'NOT '])}LIKE '{pattern}'"
        if choice == 6:
            return f"{x} IS {self.r.choice(['', 'NOT '])}NULL"
        return f"{x} IN ({', '.join(lit(self.r.choice(WORDS)) for _ in range(self.r.randint(1, 3)))})"

    def special(self, scope, depth, kind) -> str:
        """Conditions SQLite has beside the usual ones."""
        same = {"int": self.int_, "real": self.real, "text": self.text}[kind]
        x, y, z = same(scope, depth), same(scope, depth), same(scope, depth)
        a, b = self.int_(scope, 0), self.int_(scope, 0)
        choice = self.r.randint(0, 7)
        if choice == 0:
            return f"{x} IS {self.r.choice(['', 'NOT '])}{y}"
        if choice == 1:
            return f"{x} IS {self.r.choice(['', 'NOT '])}DISTINCT FROM {y}"
        if choice == 2:
            return f"({x}, {a}) {self.cmp()} ({y}, {b})"
        if choice == 3:
            return f"{x} {self.r.choice(['', 'NOT '])}BETWEEN {y} AND {z}"
        if choice == 4:
            return self.int_(scope, depth)
        x, y = self.text(scope, depth), self.text(scope, depth)
        if choice == 5:
            return f"{x} {self.cmp()} {y} COLLATE {self.r.choice(['NOCASE', 'NOCASE', 'RTRIM', 'rev', 'bylen'])}"
        if choice == 6:
            return f"{x} {self.r.choice(['', 'NOT '])}GLOB '{self.r.choice(['a*', '*b', '?b*', '[a-c]*', '[^a]*', 'Ab', '*[B-D]'])}'"
        return f"({a}, {self.int_(scope, 0)}) {self.r.choice(['', 'NOT '])}IN (SELECT q.c, q.t1_id FROM t2 q WHERE q.id < {self.r.randint(0, 60)})"

    def any(self, scope, depth=2) -> tuple[str, str]:
        if not self.strict and self.r.random() < 0.2:
            return self.mixed(scope, min(depth, 1)), "any"
        kind = self.r.choice([k for k in ("int", "real", "text") if self.of(scope, k)] or ["int"])
        return ({"int": self.int_, "real": self.real, "text": self.text}[kind](scope, depth), kind)

    # ---- queries ----
    def scope_of(self, table: str, alias: str) -> list[Col]:
        return [Col(f"{alias}.{c}", k) for c, k in TABLES[table]]

    def order_all(self, n: int) -> str:
        parts = []
        for i in range(1, n + 1):
            direction = self.r.choice(["", " ASC", " DESC"])
            nulls = self.r.choice(["", "", " NULLS FIRST", " NULLS LAST"])
            # (collations that leave no two texts equal: the order stays total)
            coll = self.r.choice(["", "", "", "", " COLLATE rev", " COLLATE bylen"])
            parts.append(f"{i}{coll}{direction}{nulls}")
        self.r.shuffle(parts)
        return " ORDER BY " + ", ".join(parts)

    def limit(self) -> str:
        return self.r.choice([f" LIMIT {self.r.randint(0, 12)}", f" LIMIT {self.r.randint(1, 8)} OFFSET {self.r.randint(0, 6)}"])

    def tail(self, n: int) -> tuple[str, bool]:
        """Either nothing (compare as a multiset) or a total order with a limit (compare as a list)."""
        if self.r.random() < 0.4:
            return self.order_all(n) + self.r.choice(["", self.limit()]), True
        return "", False

    def subqueries(self, outer: list[Col]):
        """Conditions with a subquery that reads `outer`."""
        def in_sub():
            t = self.r.choice(list(TABLES))
            inner = self.scope_of(t, "q")
            col = self.r.choice(self.of(inner, "int"))
            return f"{self.int_(outer, 1)} {self.r.choice(['', 'NOT '])}IN (SELECT {col.name} FROM {t} q WHERE {self.bool_(inner, 1)})"

        def exists():
            t = self.r.choice(list(TABLES))
            inner = self.scope_of(t, "q")
            link = f"{self.r.choice(self.of(inner, 'int')).name} = {self.r.choice(self.of(outer, 'int')).name}"
            return f"{self.r.choice(['', 'NOT '])}EXISTS (SELECT 1 FROM {t} q WHERE {link} AND {self.bool_(inner + outer, 1)})"

        def scalar():
            t = self.r.choice(list(TABLES))
            inner = self.scope_of(t, "q")
            agg = self.r.choice(["count(*)", f"max({self.r.choice(self.of(inner, 'int')).name})", f"sum({self.r.choice(self.of(inner, 'int')).name})"])
            link = f"{self.r.choice(self.of(inner, 'int')).name} = {self.r.choice(self.of(outer, 'int')).name}"
            return f"(SELECT {agg} FROM {t} q WHERE {link}) {self.cmp()} {self.r.randint(-2, 12)}"

        return [in_sub, exists, scalar]

    def q_filter(self) -> tuple[str, bool]:
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        items = [self.any(scope)[0] for _ in range(self.r.randint(1, 4))]
        if self.r.random() < 0.3:
            items = [c.name for c in scope]
        distinct = "DISTINCT " if self.r.random() < 0.15 else ""
        where = f" WHERE {self.bool_(scope, 2, self.subqueries(scope))}" if self.r.random() < 0.85 else ""
        tail, ordered = self.tail(len(items))
        return f"SELECT {distinct}{', '.join(items)} FROM {t} x{where}{tail}", ordered

    def q_point(self) -> tuple[str, bool]:
        """Shapes that go through the primary key or an index."""
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        col = self.r.choice(scope)
        v = lambda: lit(self.value(col.kind, null=0.05))  # noqa: E731
        conds = [
            f"{col.name} = {v()}",
            f"{col.name} IN ({v()}, {v()}, {v()})",
            f"{col.name} >= {v()} AND {col.name} < {v()}",
            f"{col.name} > {v()}",
            f"{col.name} <= {v()}",
            f"{col.name} BETWEEN {v()} AND {v()}",
        ]
        cond = self.r.choice(conds)
        if self.r.random() < 0.5:
            other = self.r.choice(scope)
            cond += f" AND {other.name} {self.cmp()} {lit(self.value(other.kind, null=0.05))}"
        if self.r.random() < 0.3:
            cond += f" AND {self.bool_(scope, 1)}"
        items = [c.name for c in scope]
        tail, ordered = self.tail(len(items))
        return f"SELECT {', '.join(items)} FROM {t} x WHERE {cond}{tail}", ordered

    def q_join(self) -> tuple[str, bool]:
        names = [self.r.choice(list(TABLES)) for _ in range(self.r.randint(2, 3))]
        aliases = ["x", "y", "z"][: len(names)]
        scope: list[Col] = []
        sql = ""
        for i, (t, a) in enumerate(zip(names, aliases)):
            mine = self.scope_of(t, a)
            if i == 0:
                sql = f"{t} {a}"
            else:
                kind = self.r.choice(["JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"])
                left = self.r.choice(self.of(scope, "int"))
                right = self.r.choice(self.of(mine, "int"))
                if self.r.random() < 0.3:
                    # columns of different types: compared by their affinities
                    left, right = self.r.choice(scope), self.r.choice(mine)
                on = f"{right.name} {self.r.choice(['=', '=', '=', '<', '>='])} {left.name}"
                if self.r.random() < 0.3 and self.of(scope, "text"):
                    on += f" AND {self.r.choice(self.of(mine, 'text')).name} = {self.r.choice(self.of(scope, 'text')).name}"
                if self.r.random() < 0.25:
                    on += f" AND {self.bool_(mine, 1)}"
                sql += f" {kind} {t} {a} ON {on}"
            scope += mine
        items = [self.any(scope, 1)[0] for _ in range(self.r.randint(1, 4))]
        where = f" WHERE {self.bool_(scope, 2)}" if self.r.random() < 0.7 else ""
        tail, ordered = self.tail(len(items))
        return f"SELECT {', '.join(items)} FROM {sql}{where}{tail}", ordered

    def aggregate(self, scope) -> str:
        choice = self.r.randint(0, 11)
        if choice == 11:
            return f"sumsq({self.r.choice(['', 'DISTINCT '])}{self.int_(scope, 1)})"
        if choice == 8:
            return f"{self.r.choice(['sum', 'count', 'total', 'max'])}({self.int_(scope, 1)}) FILTER (WHERE {self.bool_(scope, 1)})"
        if choice == 9:
            x = self.int_(scope, 1)
            return f"group_concat({x}, '{self.r.choice([',', '-', ''])}' ORDER BY {x}{self.r.choice(['', ' DESC'])})"
        if choice == 10:
            # (JSON writes a REAL with all its digits in Qsql: values of one kind there)
            strict, self.strict = self.strict, True
            x = self.any(scope, 1)[0]
            self.strict = strict
            return f"json_group_array({x} ORDER BY {x})"
        if choice == 0:
            return "count(*)"
        if choice == 1:
            return f"count({self.any(scope, 1)[0]})"
        if choice == 2:
            return f"count(DISTINCT {self.any(scope, 1)[0]})"
        if choice == 3:
            return f"sum({self.int_(scope, 1)})"
        if choice == 4:
            return f"sum({self.real(scope, 1)})"
        if choice == 5:
            return f"avg({self.int_(scope, 1)})"
        return f"{self.r.choice(['min', 'max'])}({self.any(scope, 1)[0]})"

    def q_group(self) -> tuple[str, bool]:
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        source = f"{t} x"
        if self.r.random() < 0.35:
            other = self.r.choice(list(TABLES))
            more = self.scope_of(other, "y")
            source += f" {self.r.choice(['JOIN', 'LEFT JOIN'])} {other} y ON {self.r.choice(self.of(more, 'int')).name} = {self.r.choice(self.of(scope, 'int')).name}"
            scope = scope + more
        keys = [self.any(scope, 1)[0] for _ in range(self.r.randint(0, 2))]
        aggs = [self.aggregate(scope) for _ in range(self.r.randint(1, 3))]
        items = keys + aggs
        where = f" WHERE {self.bool_(scope, 1)}" if self.r.random() < 0.5 else ""
        group = f" GROUP BY {', '.join(str(i + 1) if self.r.random() < 0.3 else k for i, k in enumerate(keys))}" if keys else ""
        having = f" HAVING {self.r.choice(['count(*)', f'count({self.any(scope, 1)[0]})', f'sum({self.int_(scope, 1)})'])} {self.cmp()} {self.r.randint(0, 6)}" if self.r.random() < 0.3 else ""
        tail, ordered = self.tail(len(items))
        return f"SELECT {', '.join(items)} FROM {source}{where}{group}{having}{tail}", ordered

    def q_set(self) -> tuple[str, bool]:
        kind = self.r.choice(["int", "text"])
        parts = []
        for _ in range(2):
            t = self.r.choice(list(TABLES))
            scope = self.scope_of(t, "x")
            expr = self.int_(scope, 1) if kind == "int" else self.text(scope, 1)
            parts.append(f"SELECT {expr}, {self.r.choice(self.of(scope, 'int')).name} FROM {t} x WHERE {self.bool_(scope, 1)}")
        op = self.r.choice(["UNION", "UNION ALL", "EXCEPT", "INTERSECT"])
        tail, ordered = self.tail(2)
        return f"{parts[0]} {op} {parts[1]}{tail}", ordered

    def q_mixed(self) -> tuple[str, bool]:
        """Values of different types side by side: compared across types in WHERE, joins and
        subqueries, ordered, grouped and set against each other."""
        r = self.r
        t = r.choice(["t4", "t4", r.choice(list(TABLES))])
        scope = self.scope_of(t, "x")
        choice = r.randint(0, 6)
        if choice == 0:
            other = r.choice(list(TABLES))
            more = self.scope_of(other, "y")
            a, b = r.choice(scope), r.choice(more)
            kind = r.choice(["JOIN", "JOIN", "LEFT JOIN"])
            on = f"{b.name} {r.choice(['=', '=', 'IS', '<', '>='])} {a.name}"
            if r.random() < 0.3:
                on = f"{b.name} IN ({a.name}, {self.mixed(scope, 0)})"
            where = f" WHERE {self.mixed_bool(scope + more, 1)}" if r.random() < 0.4 else ""
            items = [a.name, b.name, self.mixed(scope + more, 1)]
            tail, ordered = self.tail(len(items))
            return f"SELECT {', '.join(items)} FROM {t} x {kind} {other} y ON {on}{where}{tail}", ordered
        if choice == 1:
            other = r.choice(list(TABLES))
            inner = self.scope_of(other, "q")
            col = r.choice(inner).name
            return f"SELECT x.{KEYS[t][0]} FROM {t} x WHERE {self.mixed(scope, 0)} {r.choice(['', 'NOT '])}IN (SELECT {col} FROM {other} q WHERE {self.bool_(inner, 1)})", False
        if choice == 2:
            c = self.mixed(scope, 1)
            return f"SELECT {c}, count(*), min({self.mixed(scope, 0)}), max({self.mixed(scope, 0)}) FROM {t} x GROUP BY 1", False
        if choice == 3:
            items = [self.mixed(scope, 1) for _ in range(r.randint(1, 3))]
            distinct = "DISTINCT " if r.random() < 0.4 else ""
            tail, ordered = self.tail(len(items))
            return f"SELECT {distinct}{', '.join(items)} FROM {t} x WHERE {self.mixed_bool(scope, 1)}{tail}", ordered
        if choice == 4:
            other = r.choice(list(TABLES))
            more = self.scope_of(other, "x")
            op = r.choice(["UNION", "UNION ALL", "EXCEPT", "INTERSECT"])
            tail, ordered = self.tail(1)
            return f"SELECT {self.mixed(scope, 1)} FROM {t} x {op} SELECT {self.mixed(more, 1)} FROM {other} x{tail}", ordered
        if choice == 5:
            agg = r.choice(["sum", "total", "avg", "count", "min", "max", "group_concat"])
            # (the order of what is joined is the key's: rows read in no order of their own)
            order = f" ORDER BY {', '.join('x.' + k for k in KEYS[t])}" if agg == "group_concat" else ""
            return f"SELECT {agg}({self.mixed(scope, 1)}{order}) FROM {t} x WHERE {self.mixed_bool(scope, 1)}", False
        # a key or an index looked up by a value of another type
        col = r.choice(scope)
        v = lambda: lit(self.value(r.choice(["int", "real", "text", "any"]), 0.05))  # noqa: E731
        cond = r.choice([f"{col.name} = {v()}", f"{col.name} IN ({v()}, {v()}, {v()})", f"{col.name} > {v()}", f"{col.name} <= {v()}", f"{col.name} BETWEEN {v()} AND {v()}", f"{col.name} IS {v()}"])
        items = [c.name for c in scope]
        tail, ordered = self.tail(len(items))
        return f"SELECT {', '.join(items)} FROM {t} x WHERE {cond}{tail}", ordered

    def q_nested(self) -> tuple[str, bool]:
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        key = self.r.choice(self.of(scope, "int")).name
        inner = f"SELECT {key} AS g, count(*) AS n, max({self.int_(scope, 1)}) AS m FROM {t} x WHERE {self.bool_(scope, 1)} GROUP BY {key}"
        outer = [Col("d.g", "int"), Col("d.n", "int"), Col("d.m", "int")]
        choice = self.r.randint(0, 2)
        if choice == 0:
            tail, ordered = self.tail(3)
            return f"SELECT d.g, d.n, d.m FROM ({inner}) AS d WHERE {self.bool_(outer, 1)}{tail}", ordered
        if choice == 1:
            other = self.r.choice(list(TABLES))
            more = self.scope_of(other, "y")
            link = self.r.choice(self.of(more, "int")).name
            tail, ordered = self.tail(3)
            return f"WITH d AS ({inner}) SELECT d.g, d.n, {self.any(more, 1)[0]} FROM d JOIN {other} y ON {link} = d.g{tail}", ordered
        col = self.r.choice(self.of(scope, "int")).name
        return f"SELECT {key}, (SELECT count(*) FROM {t} q WHERE q.{col.split('.')[1]} < {col}) FROM {t} x WHERE {self.bool_(scope, 1)}", False

    def q_window(self) -> tuple[str, bool]:
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        source = f"{t} x"
        keys = ", ".join(f"x.{k}" for k in KEYS[t])
        grouped = self.r.random() < 0.2
        items = []
        named = []
        for _ in range(self.r.randint(1, 3)):
            part = f"PARTITION BY {', '.join(self.any(scope, 1)[0] for _ in range(self.r.randint(1, 2)))} " if self.r.random() < 0.6 else ""
            total = self.r.random() < 0.7  # the order tells every row apart
            order = [f"{self.any(scope, 1)[0]}{self.r.choice(['', ' DESC'])}{self.r.choice(['', '', ' NULLS FIRST', ' NULLS LAST'])}" for _ in range(self.r.randint(0, 2))]
            edge = lambda n: self.r.choice([f"{n} PRECEDING", f"{n} FOLLOWING", "CURRENT ROW"])  # noqa: E731
            frame = ""
            # (sqlite3 makes no instance of the program's window function for a frame empty
            # at first, and crashes when it asks it for its value: such frames are not given it)
            holds_row = True
            if self.r.random() < 0.6:
                unit = self.r.choice(["ROWS", "GROUPS", "RANGE"])
                if unit == "RANGE" and self.r.random() < 0.6:
                    # with a distance: one number to sort by
                    order, total = [f"{self.int_(scope, 1)}{self.r.choice(['', ' DESC'])}"], False
                    lo, hi = edge(self.r.randint(0, 4)), edge(self.r.randint(0, 4))
                elif unit == "RANGE":
                    lo, hi = self.r.choice(["UNBOUNDED PRECEDING", "CURRENT ROW"]), self.r.choice(["UNBOUNDED FOLLOWING", "CURRENT ROW"])
                else:
                    lo, hi = edge(self.r.randint(0, 4)), edge(self.r.randint(0, 4))
                    if self.r.random() < 0.3:
                        lo = "UNBOUNDED PRECEDING"
                    if self.r.random() < 0.3:
                        hi = "UNBOUNDED FOLLOWING"
                rank = lambda e: 0 if "PRECEDING" in e else 1 if "CURRENT" in e else 2  # noqa: E731
                if rank(lo) > rank(hi):
                    lo, hi = hi, lo
                if "UNBOUNDED FOLLOWING" in lo or "UNBOUNDED PRECEDING" in hi:
                    lo, hi = "UNBOUNDED PRECEDING", "UNBOUNDED FOLLOWING"
                exclude = self.r.choice(["", "", "", " EXCLUDE CURRENT ROW", " EXCLUDE GROUP", " EXCLUDE TIES", " EXCLUDE NO OTHERS"])
                frame = f" {unit} BETWEEN {lo} AND {hi}{exclude}"
                # (SQLite drops an EXCLUDE that a frame without the row makes no difference to)
                holds_row = (lo.endswith("PRECEDING") or lo == "CURRENT ROW") and (hi.endswith("FOLLOWING") or hi == "CURRENT ROW") and exclude in ("", " EXCLUDE NO OTHERS")
                if unit == "ROWS":
                    total = True
                if unit == "GROUPS" and not order:
                    total = True
            if total:
                order.append(keys)
            over = f"({part}{'ORDER BY ' + ', '.join(order) if order else ''}{frame})"
            if self.r.random() < 0.2:
                named.append(f"w{len(named)} AS {over}")
                over = f"w{len(named) - 1}"
            x = self.int_(scope, 1)
            fits = [f"sum({x})", f"count({self.any(scope, 1)[0]})", "count(*)", f"min({self.any(scope, 1)[0]})", f"max({self.any(scope, 1)[0]})", f"avg({x})", f"total({x})", "rank()", "dense_rank()", "percent_rank()", "cume_dist()", f"sum({x}) FILTER (WHERE {self.bool_(scope, 1)})"]
            if total:
                fits += ["row_number()", f"ntile({self.r.randint(1, 5)})", f"lag({x})", f"lag({x}, {self.r.randint(0, 3)}, {self.int_(scope, 0)})", f"lead({x}, {self.r.randint(0, 3)})", f"first_value({x})", f"last_value({x})", f"nth_value({x}, {self.r.randint(1, 3)})", f"group_concat({x}, '-')"]
            if holds_row:
                fits.append(f"sumsq({x})")
            items.append(f"{self.r.choice(fits)} OVER {over}")
        where = f" WHERE {self.bool_(scope, 1)}" if self.r.random() < 0.6 else ""
        window = f" WINDOW {', '.join(named)}" if named else ""
        if grouped:
            g = self.r.choice(scope).name
            return f"SELECT {g}, count(*), sum(count(*)) OVER (ORDER BY {g}), rank() OVER (ORDER BY count(*) DESC) FROM {source}{where} GROUP BY {g}", False
        items = [f"x.{k}" for k in KEYS[t]] + items
        tail, ordered = self.tail(len(items))
        return f"SELECT {', '.join(items)} FROM {source}{where}{window}{tail}", ordered

    def q_using(self) -> tuple[str, bool]:
        """Joins by name; the merged columns and `*`."""
        kind = self.r.choice(["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"])
        a, b, names = self.r.choice([("t1", "t2", ["id"]), ("t1", "t2", ["s"]), ("t1", "t2", ["id", "s"]), ("t2", "t1", ["s"])])
        link = f"{a} x {kind} {b} y USING ({', '.join(names)})"
        if names == ["id", "s"] and self.r.random() < 0.5:
            link = f"{a} x NATURAL {kind} {b} y"
        scope = self.scope_of(a, "x") + self.scope_of(b, "y")
        kinds = dict(TABLES[a])
        for n in names:
            scope.append(Col(n, kinds[n]))
        where = f" WHERE {self.bool_(scope, 1)}" if self.r.random() < 0.5 else ""
        items = self.r.choice(["*", "x.*, y.id", ", ".join(names) + ", x.id, y.s", "y.*, x.id"])
        if items.startswith("x.*") and kind in ("RIGHT JOIN", "FULL JOIN") and sqlite3.sqlite_version_info < (3, 55):
            # (`x.*` has x's own value of a joined column, NULL where x has no row: so SQLite
            # since 3.55 and Qsql; before, SQLite gave the joined value there)
            items = "y.*, x.id"
        return f"SELECT {items} FROM {link}{where}", False

    def q_recursive(self) -> tuple[str, bool]:
        choice = self.r.randint(0, 3)
        n = self.r.randint(0, 25)
        if choice == 0:
            t = self.r.choice(list(TABLES))
            scope = [Col("n.i", "int")] + self.scope_of(t, "x")
            items = [self.any(scope, 1)[0] for _ in range(2)]
            return f"WITH RECURSIVE n(i) AS (VALUES (0) UNION ALL SELECT i + {self.r.randint(1, 3)} FROM n WHERE i < {n}) SELECT n.i, {', '.join(items)} FROM n {self.r.choice(['LEFT JOIN', 'JOIN'])} {t} x ON {self.r.choice(self.of(scope[1:], 'int')).name} = n.i", False
        if choice == 1:
            # a walk over the rows of a table that may go in circles
            return f"WITH RECURSIVE r(id, depth) AS (SELECT id, 0 FROM t2 WHERE id < {n} UNION SELECT t2.t1_id, r.depth + 1 FROM r JOIN t2 ON t2.id = r.id WHERE r.depth < {self.r.randint(1, 6)}) SELECT id, min(depth), count(*) FROM r GROUP BY id", False
        if choice == 2:
            return f"WITH RECURSIVE f(a, b) AS (SELECT 0, 1 UNION ALL SELECT b, a + b FROM f LIMIT {n}) SELECT a, b FROM f ORDER BY a DESC, b LIMIT {self.r.randint(0, 9)}", True
        return f"WITH RECURSIVE c(x) AS (SELECT {self.r.randint(0, 5)} UNION SELECT (x * 3 + 1) % {self.r.randint(2, 40)} FROM c) SELECT x FROM c ORDER BY x", True

    def q_inline(self) -> tuple[str, bool]:
        """Queries in FROM and in WITH that only pick and filter: they are merged into the outer one."""
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        parts = [self.any(scope, 1) for _ in range(3)]
        inner = f"SELECT {', '.join(f'{e} AS c{i}' for i, (e, _) in enumerate(parts))} FROM {t} x WHERE {self.bool_(scope, 1)}"
        d = [Col(f"d.c{i}", k) for i, (_, k) in enumerate(parts)]
        other = self.r.choice(list(TABLES))
        more = self.scope_of(other, "y")
        lead, source = self.r.choice([("", f"({inner}) d"), (f"WITH d AS ({inner}) ", "d"), (f"WITH d(c0, c1, c2) AS MATERIALIZED ({inner}) ", "d")])
        ints = self.of(d, "int")
        if ints and self.r.random() < 0.6:
            on = f"{self.r.choice(ints).name} = {self.r.choice(self.of(more, 'int')).name}"
            kind = self.r.choice(["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"])
            source = f"{source} {kind} {other} y ON {on}" if self.r.random() < 0.5 else f"{other} y {kind} {source} ON {on}"
            d = d + more
        items = [self.any(d, 1)[0] for _ in range(self.r.randint(1, 3))] + ["d.c0"]
        tail, ordered = self.tail(len(items))
        return f"{lead}SELECT {', '.join(items)} FROM {source} WHERE {self.bool_(d, 1)}{tail}", ordered

    def q_json(self) -> tuple[str, bool]:
        t = self.r.choice(list(TABLES))
        scope = self.scope_of(t, "x")
        a, b = self.any(scope, 1)[0], self.int_(scope, 1)
        doc = f"json_object('a', {a}, 'b', json_array({b}, {self.any(scope, 0)[0]}, NULL), 'c', json_object('d', {self.int_(scope, 0)}))"
        item = self.r.choice([
            doc, f"{doc} -> '$.b'", f"{doc} ->> 'a'", f"json_extract({doc}, '$.b[0]', '$.c')", f"json_type({doc}, '$.a')", f"json_array_length({doc}, '$.b')",
            f"json_set({doc}, '$.b[#]', {b}, '$.z', {a})", f"json_remove({doc}, '$.b[0]')", f"json_patch({doc}, '{{\"a\":null,\"c\":{{\"e\":1}}}}')",
            f"(SELECT json_group_array(value) FROM json_each({doc}, '$.b'))", f"(SELECT group_concat(fullkey || '=' || coalesce(atom, type)) FROM json_tree({doc}))",
        ])
        if self.r.random() < 0.3:
            return f"SELECT {', '.join('x.' + k for k in KEYS[t])}, j.key, j.value, j.type, j.fullkey FROM {t} x, json_tree({doc}) j WHERE {self.bool_(scope, 1)}", False
        return f"SELECT {', '.join('x.' + k for k in KEYS[t])}, {item} FROM {t} x WHERE {self.bool_(scope, 1)}", False

    def query(self) -> tuple[str, bool]:
        q = self.r.choice([self.q_window, self.q_window, self.q_using, self.q_recursive, self.q_inline, self.q_inline, self.q_json, self.q_filter, self.q_filter, self.q_point, self.q_point, self.q_join, self.q_join, self.q_group, self.q_group, self.q_set, self.q_nested, self.q_mixed, self.q_mixed, self.q_mixed])
        # (JSON holds no BLOB in Qsql, where SQLite reads one as JSONB: values of one kind there)
        self.strict = q == self.q_json
        try:
            return q()
        finally:
            self.strict = False

    # ---- writes ----
    def row(self, table: str, state: dict) -> dict:
        row = {}
        for c, k in TABLES[table]:
            row[c] = self.value(k)
        if table == "t4":
            row["id"] = self.r.randint(1, 80)
            # (a text that is an integer is one in an INTEGER column, a number its text in a
            # TEXT column, in both)
            if self.r.random() < 0.1:
                row["i"] = str(self.r.randint(-5, 20))
            if self.r.random() < 0.1:
                row["t"] = self.value(self.r.choice(["int", "real"]))
        elif table == "t1":
            row["id"] = self.r.randint(1, 80)
            row["b"] = self.r.randint(-5, 20) if self.r.random() < 0.97 else None  # NOT NULL: sometimes violated
            state["u"] += 1
            row["u"] = state["u"] if self.r.random() < 0.9 else self.r.randint(1, max(1, state["u"]))  # unique: sometimes violated
        elif table == "t2":
            row["id"] = self.r.randint(1, 120)
            row["t1_id"] = self.r.randint(1, 80) if self.r.random() < 0.9 else None
        else:
            row["k"] = self.r.choice(WORDS)
            row["n"] = self.r.randint(0, 9)
        return row

    def stored(self, kind: str, scope) -> str:
        """An expression whose values a column of the kind stores in both systems."""
        if kind == "any":
            return self.mixed(scope, 1)
        # (an INTEGER column holds no REAL in Qsql: nothing that could overflow or divide into
        # one, which `strict` keeps away)
        self.strict = True
        try:
            return {"int": self.int_, "real": self.real, "text": self.text}[kind](scope, 1)
        finally:
            self.strict = False

    def write(self, state: dict) -> tuple[str, bool]:
        """A statement and whether its result (RETURNING) is compared."""
        t = self.r.choice(list(TABLES))
        scope = [Col(c, k) for c, k in TABLES[t]]
        cols = [c for c, _ in TABLES[t]]
        choice = self.r.random()
        returning = f" RETURNING {', '.join(cols)}" if self.r.random() < 0.2 else ""
        if choice < 0.5:
            rows = [self.row(t, state) for _ in range(self.r.choice([1, 1, 1, 2, 5]))]
            values = ", ".join("(" + ", ".join(lit(r[c]) for c in cols) + ")" for r in rows)
            mode = self.r.random()
            if mode < 0.55:
                return f"INSERT INTO {t} ({', '.join(cols)}) VALUES {values}{returning}", bool(returning)
            if mode < 0.7:
                return f"INSERT OR REPLACE INTO {t} ({', '.join(cols)}) VALUES {values}", False
            if mode < 0.8:
                # SQLite's OR IGNORE also skips a NULL in a NOT NULL column; Qsql rejects it
                for r in rows:
                    if r.get("b", 0) is None:
                        r["b"] = 0
                values = ", ".join("(" + ", ".join(lit(r[c]) for c in cols) + ")" for r in rows)
                return f"INSERT OR IGNORE INTO {t} ({', '.join(cols)}) VALUES {values}", False
            if mode < 0.9:
                return f"INSERT INTO {t} ({', '.join(cols)}) VALUES {values} ON CONFLICT DO NOTHING", False
            # (SQLite's excluded.c is the value as it was given, before the column converted it;
            # Qsql's is the value the column stores: an upsert is given values of the columns'
            # own types)
            if t == "t4":
                for r in rows:
                    if isinstance(r.get("i"), str):
                        r["i"] = int(r["i"])
                    if isinstance(r.get("t"), (int, float)):
                        r["t"] = str(r["t"])
            values = ", ".join("(" + ", ".join(lit(r[c]) for c in cols) + ")" for r in rows)
            keys = KEYS[t]
            free = [c for c in cols if c not in keys and c != "u"]
            target = self.r.choice(free)
            kind = dict(TABLES[t])[target]
            both = [Col(f"{t}.{c}", k) for c, k in TABLES[t]] + [Col(f"excluded.{c}", k) for c, k in TABLES[t]]
            expr = self.stored(kind, both)
            if target == "b":
                expr = f"coalesce({expr}, 0)"
            return f"INSERT INTO {t} ({', '.join(cols)}) VALUES {values} ON CONFLICT ({', '.join(keys)}) DO UPDATE SET {target} = {expr}", False
        if choice < 0.8:
            free = [c for c in cols if c not in KEYS[t] and c != "u"]
            sets = []
            for target in self.r.sample(free, self.r.randint(1, min(2, len(free)))):
                kind = dict(TABLES[t])[target]
                expr = self.stored(kind, scope)
                if target == "b":
                    expr = f"coalesce({expr}, 1)"
                sets.append(f"{target} = {expr}")
            if t == "t1" and self.r.random() < 0.15:
                # a unique column changes one row at a time
                return f"UPDATE t1 SET u = {self.r.randint(1, max(1, state['u']))} WHERE id = {self.r.randint(1, 80)}", False
            where = f" WHERE {self.bool_(scope, 1)}" if self.r.random() < 0.9 else ""
            return f"UPDATE {t} SET {', '.join(sets)}{where}{returning}", bool(returning)
        where = f" WHERE {self.bool_(scope, 1)}" if self.r.random() < 0.95 else ""
        return f"DELETE FROM {t}{where}{returning}", bool(returning)


def norm(v):
    if isinstance(v, bool):
        return int(v)
    if isinstance(v, float):
        # (the JSON of this interface has no infinity: null stands for it)
        return round(v, 9) + 0.0 if math.isfinite(v) else None
    # (Qsql's answers in JSON give a BLOB as {"$blob": base64})
    if isinstance(v, dict) and set(v) == {"$blob"}:
        return base64.b64decode(v["$blob"])
    return v


def sort_key(row):
    # (an integer before a real of the same value, so that a multiset has one order)
    return tuple((0, 0, 0) if v is None else (1, v, isinstance(v, float)) if isinstance(v, (int, float)) else (2, v, 0) if isinstance(v, str) else (3, v, 0) for v in row)


# A REAL as a text has the digits it is read back from in Qsql and in SQLite since 3.53
# ('-1.8446744073709552e+19'), and 15 at most in SQLite before ('-1.84467440737096e+19'):
# beside such a one, texts are the same when they are with their reals cut to 15 digits.
SHORT_REALS = sqlite3.sqlite_version_info < (3, 53)
REAL_TEXT = re.compile(r"-?\d+\.\d+(?:e[-+]?\d+)?")


def same_value(a, b) -> bool:
    if a is None or b is None:
        return a is None and b is None
    if SHORT_REALS and isinstance(a, str) and isinstance(b, str) and a != b:
        return REAL_TEXT.sub(lambda m: "%.15g" % float(m[0]), a) == REAL_TEXT.sub(lambda m: "%.15g" % float(m[0]), b)
    if isinstance(a, (str, bytes)) or isinstance(b, (str, bytes)):
        return a == b
    # an integer and a real are different answers even when they are equal numbers
    return isinstance(a, float) == isinstance(b, float) and abs(a - b) <= 1e-9 * max(1.0, abs(a), abs(b))


def same_rows(a, b, ordered: bool) -> bool:
    if len(a) != len(b):
        return False
    if not ordered:
        a, b = sorted(a, key=sort_key), sorted(b, key=sort_key)
    return all(len(x) == len(y) and all(same_value(p, q) for p, q in zip(x, y)) for x, y in zip(a, b))


# what keeps one of equal values, or orders them: there 1 and 1.0 may stand for each other
KEEPS_ONE = re.compile(r"\b(UNION|EXCEPT|INTERSECT|DISTINCT|GROUP BY|ORDER BY)\b")


def same_numbers(a, b, ordered: bool) -> bool:
    """The same rows where a REAL that is a whole number counts as that integer."""
    whole = lambda v: int(v) if isinstance(v, float) and v.is_integer() and -(2.0**63) <= v < 2.0**63 else v  # noqa: E731
    return same_rows([[whole(v) for v in r] for r in a], [[whole(v) for v in r] for r in b], ordered)


class Pair:
    """The same database twice: a Qsql file and SQLite in memory."""

    def __init__(self, path: str):
        import qsql

        self.qsql = qsql
        self.path = path
        self.db = qsql.Database.create(path, 4, [])
        self.lite = sqlite3.connect(":memory:", isolation_level=None)
        self.give()
        for name, f in COLLATIONS.items():
            self.lite.create_collation(name, f)
        self.lite.create_window_function("sumsq", 1, SumOfSquares)

    def give(self) -> None:
        """What the program gives SQL on Qsql's side, for every opening (it is not part of the file)."""
        for name, f in COLLATIONS.items():
            self.db.create_collation(name, f)
        self.db.create_aggregate("sumsq", 1, SumOfSquares, True)

    def reopen(self, budget: int | None) -> None:
        self.db = None  # closes: a checkpoint
        self.db = self.qsql.Database.open(self.path, memory_budget=budget)
        self.give()

    def run_qsql(self, sql: str):
        try:
            r = json.loads(self.db.sql(sql))[-1]
            return [[norm(v) for v in row] for row in r["rows"]], None
        except Exception as e:  # noqa: BLE001
            return None, str(e)

    def run_lite(self, sql: str):
        try:
            cur = self.lite.execute(sql)
            rows = [[norm(v) for v in row] for row in cur.fetchall()] if cur.description else None
            return rows, cur.rowcount, None
        except sqlite3.Error as e:
            return None, 0, str(e)


def run_seed(seed: int, statements: int = 400, report: Report | None = None, workdir: str | None = None) -> Report:
    report = report or Report()
    rng = random.Random(seed)
    gen = Gen(rng)
    state = {"u": 0}
    tmp = workdir or tempfile.mkdtemp(prefix="qsql-fuzz-")
    path = os.path.join(tmp, f"fuzz-{seed}.qsql")
    if os.path.exists(path):
        os.remove(path)
    pair = Pair(path)
    t0 = time.perf_counter()

    def mismatch(kind: str, sql: str, detail: str) -> None:
        if len(report.mismatches) < 40:
            report.mismatches.append(f"seed {seed}: {kind}: {sql}\n    {detail}")

    def both(sql: str, ordered: bool = False, compare: bool = True) -> None:
        report.statements += 1
        q_rows, q_err = pair.run_qsql(sql)
        l_rows, l_count, l_err = pair.run_lite(sql)
        if q_err or l_err:
            if q_err and l_err:
                report.both_failed += 1
            else:
                mismatch("one side failed", sql, f"qsql: {q_err}; sqlite: {l_err}")
            return
        if l_rows is None:  # a write without RETURNING: rows affected
            if compare and q_rows != [[l_count]] and l_count >= 0:
                mismatch("rows affected", sql, f"qsql {q_rows}, sqlite {l_count}")
            return
        if compare and not same_rows(q_rows, l_rows, ordered):
            if KEEPS_ONE.search(sql) and same_numbers(q_rows, l_rows, ordered):
                report.equal_numbers += 1
                return
            mismatch("different rows", sql, f"qsql {len(q_rows)} rows {q_rows[:6]}; sqlite {len(l_rows)} rows {l_rows[:6]}")

    def check_tables() -> None:
        report.table_checks += 1
        for t, cols in TABLES.items():
            both(f"SELECT {', '.join(c for c, _ in cols)} FROM {t} ORDER BY {', '.join(KEYS[t])}", ordered=True)

    for ddl in DDL:
        both(ddl, compare=False)
    indexes: dict[str, tuple[str, list[str]]] = {}
    in_txn = False
    done = 0
    while done < statements:
        roll = rng.random()
        if roll < 0.55:
            sql, ordered = gen.query()
            report.queries += 1
            both(sql, ordered)
            done += 1
        elif roll < 0.9:
            sql, compare = gen.write(state)
            report.writes += 1
            # RETURNING rows come back in no particular order
            both(sql, ordered=False, compare=compare or "RETURNING" not in sql)
            done += 1
            if rng.random() < 0.15:
                check_tables()
        elif roll < 0.94:
            if in_txn:
                both(rng.choice(["COMMIT", "COMMIT", "ROLLBACK"]), compare=False)
                in_txn = False
                check_tables()
            else:
                both("BEGIN", compare=False)
                in_txn = True
        elif roll < 0.97:
            if indexes and rng.random() < 0.4:
                name = rng.choice(sorted(indexes))
                del indexes[name]
                both(f"DROP INDEX {name}", compare=False)
            else:
                table, cols = rng.choice(INDEXABLE)
                name = f"ix_{table}_{'_'.join(cols)}"
                if name not in indexes:
                    indexes[name] = (table, cols)
                    both(f"CREATE INDEX {name} ON {table} ({', '.join(cols)})", compare=False)
        elif not in_txn:
            # the file is checkpointed and read again, sometimes through a small page pool
            if rng.random() < 0.5:
                pair.db.checkpoint()
            else:
                pair.reopen(rng.choice([None, 8 << 20]))
            report.reopens += 1
            check_tables()
    if in_txn:
        both("COMMIT", compare=False)
    check_tables()
    pair.db = None
    pair.lite.close()
    if workdir is None:
        try:
            os.remove(path)
            os.rmdir(tmp)
        except OSError:
            pass
    report.seeds += 1
    report.seconds += time.perf_counter() - t0
    return report


# ---- lookups by key and by index with values of every type ----

KEY_COLUMNS = [("i", "INTEGER"), ("r", "REAL"), ("n", "NUMERIC"), ("t", "TEXT"), ("tn", "TEXT COLLATE NOCASE"), ("b", "BLOB"), ("x", "")]
KEY_TABLES = {
    # the same rows three times: through indexes, through nothing, and with the key a text
    "ki": "CREATE TABLE ki (id INTEGER PRIMARY KEY, {})",
    "kp": "CREATE TABLE kp (id INTEGER PRIMARY KEY, {})",
    "kt": "CREATE TABLE kt (id INTEGER, {}, k TEXT PRIMARY KEY) WITHOUT ROWID",
}
KEY_INDEXES = ["CREATE INDEX ki_{0} ON ki ({0})".format(c) for c, _ in KEY_COLUMNS] + ["CREATE INDEX ki_ti ON ki (t, i)", "CREATE INDEX ki_xr ON ki (x, r)", "CREATE INDEX kt_x ON kt (x)", "CREATE INDEX kt_i ON kt (i)"]


def key_value(r: random.Random):
    """A value of any type: integers (some large), reals (some not whole, some beyond the
    integers), texts that are numbers or begin with one or are none, BLOBs, NULL."""
    return r.choice([
        lambda: r.randint(-3, 12),
        lambda: r.choice(BIG + [2**53 + 1, -(2**53) - 1]),
        lambda: r.randint(-6, 24) / 2.0,
        lambda: r.choice([1e300, -1e300, 9.3e18, -9.3e18, 0.1, 2.0**53]),
        lambda: r.choice(NUMERIC_TEXTS + ["4.5", "1e300", "-0.0", "  -2  ", "3"]),
        lambda: r.choice(WORDS),
        lambda: r.choice(BLOBS),
        lambda: None,
    ])()


def key_row(r: random.Random, kind: str):
    """A value a column of this type stores alike in both: numbers and texts that are numbers
    in a column of numbers, anything in a column without a type."""
    v = key_value(r)
    if kind in ("INTEGER",):
        return r.choice([r.randint(-3, 12), str(r.randint(-3, 12)), r.choice(BIG), None, float(r.randint(-3, 12))])
    if kind in ("REAL", "NUMERIC"):
        return r.choice([r.randint(-3, 12), r.randint(-6, 24) / 2.0, str(r.randint(-6, 24) / 2.0), None, 1e300])
    if kind.startswith("TEXT"):
        return v if isinstance(v, str) else None if v is None else r.choice(NUMERIC_TEXTS + WORDS)
    if kind == "BLOB":
        return r.choice(BLOBS + [None])
    return v


def run_keys(seeds: int, queries: int = 200, first_seed: int = 1, report: Report | None = None) -> Report:
    """Conditions on keys and indexes with values of every type, in a WHERE and in joins
    (through an index, by hash and row by row), against SQLite; and the same through
    parameters, which a kept plan takes anew each time."""
    import qsql

    report = report or Report()
    for seed in range(first_seed, first_seed + seeds):
        r = random.Random(seed)
        t0 = time.perf_counter()
        tmp = tempfile.mkdtemp(prefix="qsql-keys-")
        db = qsql.connect(os.path.join(tmp, "k.qsql"))
        lite = sqlite3.connect(":memory:", isolation_level=None)
        cols = ", ".join(f"{c} {ty}".rstrip() for c, ty in KEY_COLUMNS)
        for name, ddl in KEY_TABLES.items():
            for side in (db, lite):
                side.execute(ddl.format(cols))
        for ddl in KEY_INDEXES:
            for side in (db, lite):
                side.execute(ddl)
        names = [c for c, _ in KEY_COLUMNS]
        rows = []
        for i in range(1, r.randint(5, 40)):
            rows.append([i] + [key_row(r, ty) for _, ty in KEY_COLUMNS])
        for name in KEY_TABLES:
            for row in rows:
                values = row + ([f"k{row[0]}"] if name == "kt" else [])
                marks = ", ".join("?" for _ in values)
                db.execute(f"INSERT INTO {name} VALUES ({marks})", values)
                lite.execute(f"INSERT INTO {name} VALUES ({marks})", values)

        def compare(sql, params=()):
            report.statements += 1
            report.queries += 1
            try:
                q = sorted([[norm(v) for v in row] for row in db.execute(sql, list(params))], key=sort_key)
                q_err = None
            except Exception as e:  # noqa: BLE001
                q, q_err = None, str(e)
            try:
                lt = sorted([[norm(v) for v in row] for row in lite.execute(sql, params).fetchall()], key=sort_key)
                l_err = None
            except sqlite3.Error as e:
                lt, l_err = None, str(e)
            if q_err or l_err:
                if not (q_err and l_err) and len(report.mismatches) < 40:
                    report.mismatches.append(f"seed {seed}: one side failed: {sql} {params}\n    qsql: {q_err}; sqlite: {l_err}")
                report.both_failed += bool(q_err and l_err)
            elif q != lt and len(report.mismatches) < 40:
                report.mismatches.append(f"seed {seed}: different rows: {sql} {params}\n    qsql {q[:8]}; sqlite {lt[:8]}")

        for _ in range(queries):
            table = r.choice(list(KEY_TABLES))
            c = r.choice(names + ["id"] + (["k"] if table == "kt" else []))
            v = key_value(r)
            op = r.choice(["=", "=", "<", "<=", ">", ">=", "IS", "IN", "BETWEEN", "<>"])
            if op == "IN":
                vals = [key_value(r) for _ in range(r.randint(1, 4))]
                cond, params = f"{c} IN ({', '.join('?' for _ in vals)})", vals
            elif op == "BETWEEN":
                cond, params = f"{c} BETWEEN ? AND ?", [v, key_value(r)]
            else:
                cond, params = f"{c} {op} ?", [v]
            if r.random() < 0.3:
                other = r.choice(names)
                cond += f" AND {other} {r.choice(['=', '>', '<='])} ?"
                params.append(key_value(r))
            compare(f"SELECT id FROM {table} WHERE {cond}", params)
            # (the same as literals, which the binder converts at once)
            compare(f"SELECT id FROM {table} WHERE {cond.replace('?', '{}')}".format(*[lit(p) for p in params]))
            if r.random() < 0.5:
                a, b = r.choice(names), r.choice(names + ["id"])
                inner = r.choice(["ki", "kp", "kt"])
                jop = r.choice(["=", "=", "=", "<", ">=", "IS"])
                kind = r.choice(["JOIN", "JOIN", "LEFT JOIN"])
                compare(f"SELECT p.id, q.id FROM kp p {kind} {inner} q ON q.{b} {jop} p.{a} WHERE p.id < ?", [r.randint(3, 40)])
                compare(f"SELECT p.id FROM {table} p WHERE p.{a} IN (SELECT q.{b} FROM {inner} q WHERE q.id < {r.randint(3, 40)})")
        db.close()
        lite.close()
        report.seeds += 1
        report.seconds += time.perf_counter() - t0
    return report


# ---- joins of tables large enough that their order matters ----

JOIN_DDL = [
    "CREATE TABLE cust (id INTEGER PRIMARY KEY, name TEXT, city TEXT, tier INTEGER)",
    "CREATE TABLE ord (id INTEGER PRIMARY KEY, cust INTEGER, item INTEGER, qty INTEGER, created INTEGER, note TEXT)",
    "CREATE TABLE item (id INTEGER PRIMARY KEY, name TEXT, price REAL, maker TEXT)",
    "CREATE TABLE maker (name TEXT PRIMARY KEY, country TEXT) WITHOUT ROWID",
    "CREATE TABLE tag (item INTEGER, tag TEXT, PRIMARY KEY (item, tag)) WITHOUT ROWID",
]
JOIN_INDEXES = ["ord (cust)", "ord (created)", "ord (item, created)", "item (maker)", "cust (name)", "cust (city, tier)", "tag (tag)", "item (price DESC)"]
# which columns say that two rows belong together
JOIN_LINKS = [("ord", "cust", "cust", "id"), ("ord", "item", "item", "id"), ("item", "maker", "maker", "name"), ("tag", "item", "item", "id"), ("tag", "item", "ord", "item"), ("cust", "tier", "ord", "qty")]
JOIN_COLUMNS = {"cust": ["id", "name", "city", "tier"], "ord": ["id", "cust", "item", "qty", "created", "note"], "item": ["id", "name", "price", "maker"], "maker": ["name", "country"], "tag": ["item", "tag"]}
JOIN_KEYS = {"cust": ["id"], "ord": ["id"], "item": ["id"], "maker": ["name"], "tag": ["item", "tag"]}
CITY = ["臺北", "高雄", "臺中", "花蓮", None]
TAGS = ["red", "big", "new", "old", "sale"]

# answers with so many rows or more are not compared
JOIN_ROWS = 200_000


class Joins:
    """Random joins over those tables: the links between them, conditions that leave few rows
    of one of them or many, outer joins, groups, orders along a key with a LIMIT."""

    def __init__(self, r: random.Random):
        self.r = r
        self.n = {"cust": r.choice([40, 200, 500]), "ord": r.choice([100, 900, 2500]), "item": r.choice([15, 120, 400]), "maker": r.choice([4, 30])}

    def rows(self):
        r, n = self.r, self.n
        yield "maker", [(f"m{i}", r.choice(["TW", "JP", "US"])) for i in range(n["maker"])]
        yield "cust", [(i, f"c{i % max(1, n['cust'] - 5)}", r.choice(CITY), r.randint(1, 3)) for i in range(1, n["cust"] + 1)]
        yield "item", [(i, f"i{i}", r.randint(1, 60) / 2.0, r.choice([f"m{r.randrange(n['maker'] + 2)}", f"m{r.randrange(n['maker'])}", None])) for i in range(1, n["item"] + 1)]
        yield "ord", [(i, r.choice([r.randint(1, n["cust"]), r.randint(1, n["cust"] + 20), None]), r.randint(1, n["item"] + 5), r.randint(0, 4), r.randint(0, 500), r.choice(["ok", "late", None])) for i in range(1, n["ord"] + 1)]
        yield "tag", sorted({(r.randint(1, n["item"] + 3), r.choice(TAGS)) for _ in range(n["item"] * 2)})

    def condition(self, t: str, a: str) -> str:
        r, n = self.r, self.n
        return r.choice({
            "cust": [f"{a}.name = 'c{r.randint(1, n['cust'])}'", f"{a}.id = {r.randint(1, n['cust'])}", f"{a}.city = '{r.choice(CITY[:4])}'", f"{a}.tier = {r.randint(1, 4)}", f"{a}.id < {r.randint(1, 30)}", f"{a}.city IS NULL"],
            "ord": [f"{a}.id = {r.randint(1, n['ord'])}", f"{a}.created BETWEEN {r.randint(0, 480)} AND {r.randint(0, 500)}", f"{a}.qty > {r.randint(0, 4)}", f"{a}.note LIKE '%a%'", f"{a}.cust IN ({r.randint(1, 50)}, {r.randint(1, 50)})", f"{a}.item = {r.randint(1, 20)}"],
            "item": [f"{a}.price < {r.randint(1, 30)}", f"{a}.name = 'i{r.randint(1, n['item'])}'", f"{a}.maker = 'm{r.randint(0, 5)}'", f"{a}.id IN (SELECT item FROM tag WHERE tag = '{r.choice(TAGS)}')"],
            "maker": [f"{a}.country = '{r.choice(['TW', 'JP'])}'", f"{a}.name > 'm2'"],
            "tag": [f"{a}.tag = '{r.choice(TAGS)}'", f"{a}.item < {r.randint(1, 40)}"],
        }[t])

    def query(self) -> tuple[str, bool]:
        r = self.r
        items = [(r.choice(list(JOIN_COLUMNS)), "a")]
        outer = r.random() < 0.35
        text = None
        wheres = []
        for k in range(r.choice([1, 1, 1, 2, 2, 3])):
            found = [(a, c1, t2, c2) for t, a in items for (t1, c1, t2, c2) in JOIN_LINKS + [(y, z, w, x) for w, x, y, z in JOIN_LINKS] if t1 == t]
            a, c1, t2, c2 = r.choice(found)
            b = "bcd"[k]
            on = [f"{b}.{c2} = {a}.{c1}" if r.random() < 0.5 else f"{a}.{c1} = {b}.{c2}"]
            if r.random() < 0.25:
                on.append(self.condition(t2, b))
            if r.random() < 0.08:
                # a link that is no equality
                on[0] = f"{b}.{c2} < {a}.{c1}" if t2 in ("maker",) else on[0]
            kind = r.choice(["LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"]) if outer and r.random() < 0.6 else r.choice(["JOIN", "JOIN", ",", "CROSS JOIN"])
            source = t2 if r.random() < 0.9 else f"(SELECT * FROM {t2} WHERE {self.condition(t2, t2)})"
            first = items[0][0] if text is None else text
            if text is None:
                first = f"{first} a"
            if kind == ",":
                # (a comma may not come behind an outer join whose ON is still to be read; here it is)
                text, wheres = f"{first}, {source} {b}", wheres + on
            else:
                text = f"{first} {kind} {source} {b} ON {' AND '.join(on)}"
            items.append((t2, b))
        for t, a in items:
            if r.random() < 0.45:
                wheres.append(self.condition(t, a))
        where = f" WHERE {' AND '.join(wheres)}" if wheres else ""
        cols = [f"{a}.{c}" for t, a in items for c in JOIN_COLUMNS[t]]
        keys = [f"{a}.{c}" for t, a in items for c in JOIN_KEYS[t]]
        shape = r.random()
        if shape < 0.2:
            by = r.choice(cols)
            return f"SELECT {by}, count(*), count({r.choice(cols)}), sum({r.choice(keys)}) FROM {text}{where} GROUP BY {by}", False
        if shape < 0.3:
            return f"SELECT count(*), min({r.choice(cols)}), max({r.choice(cols)}) FROM {text}{where}", False
        if shape < 0.4:
            return f"SELECT DISTINCT {', '.join(r.sample(cols, 2))} FROM {text}{where}", False
        if shape < 0.45:
            by = r.choice(cols)
            return f"SELECT {by}, row_number() OVER (PARTITION BY {by} ORDER BY {', '.join(keys)}), {', '.join(keys)} FROM {text}{where}", False
        some = ", ".join(r.sample(cols, min(3, len(cols))) + keys)
        if shape < 0.8:
            # every row is told apart: a page of them is the same on both sides
            by = [c + r.choice(["", "", " DESC"]) for c in r.sample(cols, r.randint(1, 2))]
            by += [k + r.choice(["", " DESC"]) for k in keys]
            tail = r.choice(["", f" LIMIT {r.choice([1, 5, 20, 200])}", f" LIMIT {r.choice([5, 20])} OFFSET {r.choice([1, 10, 100])}"])
            return f"SELECT {some} FROM {text}{where} ORDER BY {', '.join(by)}{tail}", True
        return f"SELECT {some} FROM {text}{where}", False


def run_joins(seeds: int, queries: int = 60, first_seed: int = 1, report: Report | None = None) -> Report:
    """Joins over tables of hundreds and thousands of rows, with some indexes or none, against
    SQLite: as the tables are joined in another order than they are written in, looked up by
    a key or hashed, and read along a key for an ORDER BY with a LIMIT."""
    import qsql

    report = report or Report()
    for seed in range(first_seed, first_seed + seeds):
        r = random.Random(seed)
        t0 = time.perf_counter()
        tmp = tempfile.mkdtemp(prefix="qsql-joins-")
        db = qsql.connect(os.path.join(tmp, "j.qsql"), memory_budget=r.choice([None, "4MB"]))
        lite = sqlite3.connect(":memory:", isolation_level=None)
        # (some of the joins have hundreds of millions of rows: SQLite gives up on them)
        steps = [0]
        lite.set_progress_handler(lambda: steps.__setitem__(0, steps[0] + 1) or steps[0] > 300, 100_000)
        gen = Joins(r)
        ddl = JOIN_DDL + [f"CREATE INDEX x{i} ON {ix}" for i, ix in enumerate(JOIN_INDEXES) if r.random() < 0.6]
        for sql in ddl:
            db.execute(sql)
            lite.execute(sql)
        for name, rows in gen.rows():
            sql = f"INSERT INTO {name} VALUES ({', '.join('?' for _ in JOIN_COLUMNS[name])})"
            db.executemany(sql, rows)
            lite.executemany(sql, rows)
        if r.random() < 0.5:
            db.checkpoint()
        for _ in range(queries):
            sql, ordered = gen.query()
            report.statements += 1
            report.queries += 1
            steps[0] = 0
            try:
                lt, l_err = [[norm(v) for v in row] for row in lite.execute(sql).fetchmany(JOIN_ROWS)], None
            except sqlite3.Error as e:
                lt, l_err = None, str(e)
            if l_err == "interrupted" or (lt and len(lt) == JOIN_ROWS):
                report.too_long += 1
                continue
            try:
                q, q_err = [[norm(v) for v in row] for row in db.execute(sql)], None
            except Exception as e:  # noqa: BLE001
                q, q_err = None, str(e)
            if q_err or l_err:
                report.both_failed += bool(q_err and l_err)
                if not (q_err and l_err) and len(report.mismatches) < 40:
                    report.mismatches.append(f"seed {seed}: one side failed: {sql}\n    qsql: {q_err}; sqlite: {l_err}")
            elif not same_rows(q, lt, ordered) and len(report.mismatches) < 40:
                report.mismatches.append(f"seed {seed}: different rows: {sql}\n    qsql {len(q)} rows {q[:4]}; sqlite {len(lt)} rows {lt[:4]}")
        db.close()
        lite.close()
        report.seeds += 1
        report.seconds += time.perf_counter() - t0
        if len(report.mismatches) >= 40:
            break
    return report


def run(seeds: int, statements: int, first_seed: int = 1) -> Report:
    report = Report()
    for seed in range(first_seed, first_seed + seeds):
        run_seed(seed, statements, report)
        if len(report.mismatches) >= 40:
            break
    return report
