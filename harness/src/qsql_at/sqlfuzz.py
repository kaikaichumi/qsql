"""Differential test of Qsql's relational SQL (milestone E7) against SQLite.

One seed builds the same three tables in a Qsql file and in an in-memory SQLite database,
then interleaves random writes (inserts, upserts, updates, deletes, transactions that commit
or roll back, indexes created and dropped) with random queries (filters, joins, grouping,
subqueries, set operations, ordering with limits). Every statement runs on both sides; the
results must be the same rows (as a list when the query fixes a total order, as a multiset
otherwise), a statement that fails on one side must fail on the other, and after every batch
of writes the tables must hold the same rows. Along the way the Qsql file is checkpointed and
reopened, sometimes under a memory budget, so answers come from the delta, from the leaves
and through the page pool.

The generator stays inside what both systems define alike: comparisons between values of one
kind, no division by zero, small integers, reals that are multiples of 0.5 (sums are exact in
any order), ASCII lower-case text (binary collation), explicit primary keys, and updates of
unique columns one row at a time (SQLite checks uniqueness row by row, Qsql at the end of the
statement).
"""

from __future__ import annotations

import json
import os
import random
import sqlite3
import tempfile
import time
from dataclasses import dataclass, field

WORDS = ["a", "ab", "abc", "b", "ba", "c", "cab", "d", "da", "e"]

TABLES = {
    "t1": [("id", "int"), ("a", "int"), ("b", "int"), ("s", "text"), ("r", "real"), ("u", "int")],
    "t2": [("id", "int"), ("t1_id", "int"), ("c", "int"), ("s", "text")],
    "t3": [("k", "text"), ("n", "int"), ("v", "real"), ("w", "text")],
}
DDL = [
    "CREATE TABLE t1 (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER NOT NULL, s TEXT, r REAL, u INTEGER)",
    "CREATE TABLE t2 (id INTEGER PRIMARY KEY, t1_id INTEGER, c INTEGER, s TEXT)",
    "CREATE TABLE t3 (k TEXT, n INTEGER, v REAL, w TEXT, PRIMARY KEY (k, n))",
    "CREATE UNIQUE INDEX t1_u ON t1 (u)",
]
KEYS = {"t1": ["id"], "t2": ["id"], "t3": ["k", "n"]}
INDEXABLE = [("t1", ["a"]), ("t1", ["s", "b"]), ("t1", ["b", "a"]), ("t2", ["t1_id"]), ("t2", ["c", "s"]), ("t2", ["s"]), ("t3", ["w"]), ("t3", ["n", "v"]), ("t3", ["v"])]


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
    reopens: int = 0
    table_checks: int = 0
    mismatches: list[str] = field(default_factory=list)
    seconds: float = 0.0


def lit(v) -> str:
    if v is None:
        return "NULL"
    if isinstance(v, str):
        return "'" + v + "'"
    return repr(v)


class Gen:
    def __init__(self, rng: random.Random):
        self.r = rng

    # ---- values ----
    def value(self, kind: str, null: float = 0.15):
        if self.r.random() < null:
            return None
        if kind == "int":
            return self.r.randint(-5, 20)
        if kind == "real":
            return self.r.randint(-10, 40) / 2.0
        return self.r.choice(WORDS)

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
        choice = self.r.randint(0, 8)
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
        choice = self.r.randint(0, 5)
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
        if depth > 0 and choice < 0.3:
            x, y = self.bool_(scope, depth - 1, subqueries), self.bool_(scope, depth - 1, subqueries)
            return self.r.choice([f"({x} AND {y})", f"({x} OR {y})", f"(NOT {x})"])
        kinds = [k for k in ("int", "real", "text") if self.of(scope, k)] or ["int"]
        kind = self.r.choice(kinds)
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

    def any(self, scope, depth=2) -> tuple[str, str]:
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
            parts.append(f"{i}{direction}{nulls}")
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
                kind = self.r.choice(["JOIN", "JOIN", "LEFT JOIN"])
                left = self.r.choice(self.of(scope, "int"))
                right = self.r.choice(self.of(mine, "int"))
                on = f"{right.name} = {left.name}"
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
        choice = self.r.randint(0, 7)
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

    def query(self) -> tuple[str, bool]:
        return self.r.choice([self.q_filter, self.q_filter, self.q_point, self.q_point, self.q_join, self.q_join, self.q_group, self.q_group, self.q_set, self.q_nested])()

    # ---- writes ----
    def row(self, table: str, state: dict) -> dict:
        row = {}
        for c, k in TABLES[table]:
            row[c] = self.value(k)
        if table == "t1":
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
            keys = KEYS[t]
            free = [c for c in cols if c not in keys and c != "u"]
            target = self.r.choice(free)
            kind = dict(TABLES[t])[target]
            both = [Col(f"{t}.{c}", k) for c, k in TABLES[t]] + [Col(f"excluded.{c}", k) for c, k in TABLES[t]]
            expr = {"int": self.int_, "real": self.real, "text": self.text}[kind](both, 1)
            if target == "b":
                expr = f"coalesce({expr}, 0)"
            return f"INSERT INTO {t} ({', '.join(cols)}) VALUES {values} ON CONFLICT ({', '.join(keys)}) DO UPDATE SET {target} = {expr}", False
        if choice < 0.8:
            free = [c for c in cols if c not in KEYS[t] and c != "u"]
            sets = []
            for target in self.r.sample(free, self.r.randint(1, min(2, len(free)))):
                kind = dict(TABLES[t])[target]
                expr = {"int": self.int_, "real": self.real, "text": self.text}[kind](scope, 1)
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
        return round(v, 9) + 0.0
    return v


def sort_key(row):
    return tuple((0, 0) if v is None else (1, v) if isinstance(v, (int, float)) else (2, v) for v in row)


def same_value(a, b) -> bool:
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, str) or isinstance(b, str):
        return a == b
    # an integer and a real are different answers even when they are equal numbers
    return isinstance(a, float) == isinstance(b, float) and abs(a - b) <= 1e-9 * max(1.0, abs(a), abs(b))


def same_rows(a, b, ordered: bool) -> bool:
    if len(a) != len(b):
        return False
    if not ordered:
        a, b = sorted(a, key=sort_key), sorted(b, key=sort_key)
    return all(len(x) == len(y) and all(same_value(p, q) for p, q in zip(x, y)) for x, y in zip(a, b))


class Pair:
    """The same database twice: a Qsql file and SQLite in memory."""

    def __init__(self, path: str):
        import qsql

        self.qsql = qsql
        self.path = path
        self.db = qsql.Database.create(path, 4, [])
        self.lite = sqlite3.connect(":memory:", isolation_level=None)
        self.lite.execute("PRAGMA case_sensitive_like = ON")

    def reopen(self, budget: int | None) -> None:
        self.db = None  # closes: a checkpoint
        self.db = self.qsql.Database.open(self.path, memory_budget=budget)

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


def run(seeds: int, statements: int, first_seed: int = 1) -> Report:
    report = Report()
    for seed in range(first_seed, first_seed + seeds):
        run_seed(seed, statements, report)
        if len(report.mismatches) >= 40:
            break
    return report
