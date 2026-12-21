"""Random schemas and random writes, on SQLite and on Qsql: constraints, conflicts, triggers,
references, generated columns, partial and expression indexes, savepoints, ALTER TABLE,
temporary tables, views, DROP, and what sqlite_master and the PRAGMAs say of it all.

    python -X utf8 writefuzz.py FIRST_SEED SEEDS [STATEMENTS] [--show N]
    qsql-at writefuzz --first-seed 1 --seeds 200 --statements 40

Every statement goes to both. They have to agree on whether it fails (a constraint with the
same words), on the rows it returns, on `changes()`, `total_changes()` and
`last_insert_rowid()`, and afterwards on every row of every table; the Qsql side is closed and
opened again now and then, and `check()` has to pass (SQLite's temporary tables and views
are dropped then, as Qsql's are gone). With foreign keys on, no statement or COMMIT that Qsql
carries out may leave a row that refers to nothing (`PRAGMA foreign_key_check`), whatever
SQLite did. Now and then the two have to say the same of what there is: every row of
sqlite_master and sqlite_temp_master (the text of every CREATE as ALTER TABLE left it, too),
and the PRAGMAs that describe a table, its indexes and its references.

Where the two differ on purpose the generator stays away, or the case ends there:

* An UPDATE that moves rows onto keys of rows it moves away too is one change in Qsql and
  works; SQLite goes row by row and refuses some of them.
* A BEFORE trigger that changes the row it runs for: SQLite says that is undefined.
* A key column that is no INTEGER PRIMARY KEY takes no NULL in Qsql.
* A table whose key is no INTEGER has no row numbers: an INSERT there leaves
  `last_insert_rowid()` as it was.
* Which of several constraints an error names, when a row breaks more than one.
* A value that does not fit its column's type: Qsql refuses to store it (as SQLite's STRICT
  tables do), so a column of numbers is given numbers and texts that are numbers, and only a
  column without a type is given anything. Conditions compare across types, take texts as
  conditions and compute with texts: there the two have to agree.
* The order in which the rows of one statement are changed: what triggers wrote is compared
  as a set, and a case ends at an UPDATE OR ... of several rows whose end depends on it.
"""
import argparse
import os
import random
import sqlite3
import sys
import tempfile
import time
from dataclasses import dataclass, field

import qsql

WORDS = ["a", "A", "b", "B", "ab", "Ab", "x", "", "zz", "Zz"]
ACTIONS = ["", "", " ON DELETE CASCADE", " ON DELETE SET NULL", " ON DELETE RESTRICT", " ON DELETE SET DEFAULT", " ON DELETE CASCADE ON UPDATE CASCADE", " ON UPDATE CASCADE", " ON UPDATE SET NULL", " ON DELETE NO ACTION", " ON UPDATE SET DEFAULT", " ON DELETE SET DEFAULT ON UPDATE SET DEFAULT"]
TYPES = {"i": "INTEGER", "t": "TEXT", "n": "TEXT COLLATE NOCASE", "r": "REAL", "x": "", "m": "NUMERIC"}
# what a column without a type is given, besides numbers and the WORDS
ANY = ["'5'", "' 5'", "'5.0'", "'1e1'", "'7x'", "x'35'", "x''", "x'6162'", "2.5", "-1", "9223372036854775807"]
WRITES = ("INSERT", "UPDATE", "DELETE", "REPLACE")
CONSTRAINTS = ("UNIQUE", "NOT NULL", "CHECK", "FOREIGN KEY")


class Column:
    def __init__(self, name, kind):
        self.name = name
        # i (INTEGER), t (TEXT), n (TEXT COLLATE NOCASE), r (REAL), x (no type), m (NUMERIC)
        self.kind = kind
        self.not_null = self.generated = self.key = self.unique = False
        self.default = None


class Table:
    def __init__(self, name):
        self.name = name
        self.columns = []
        # the names of the columns of the primary key
        self.pk = []
        self.sql = ""
        # (the parts, the WHERE) of each index made on it
        self.indexes = []
        self.rowid = True
        # whether an INSERT gives its rows numbers that last_insert_rowid() then says
        self.numbered = False
        self.temp = False

    def plain(self):
        return [c for c in self.columns if not c.generated]

    def auto_key(self, c):
        """Whether c is the table's key of one INTEGER column, which numbers the rows."""
        return c.key and len(self.pk) == 1 and c.kind == "i"


class Gen:
    def __init__(self, rng):
        self.r = rng
        self.tables = []
        self.n = 0
        self.triggers, self.trigger_text = [], ""
        # the table each trigger is on, the indexes and the views: (name, table)
        self.trigger_on, self.index_names, self.views = {}, [], []
        self.literal = False  # values of the column's own type only

    def name(self, p):
        self.n += 1
        return f"{p}{self.n}"

    def value(self, c, null=0.15):
        r = self.r
        if r.random() < null:
            return "NULL"
        if c.kind == "i":
            return str(r.randrange(-2, 9)) if self.literal or r.random() < 0.95 else f"'{r.randrange(9)}'"
        if c.kind == "r":
            return r.choice(["0.5", "1.5", "2.0", "-3.25", "4", "7"])
        if c.kind == "m":
            return r.choice(["0.5", "1.5", "2.0", "4", "7", "'3'", "'2.5'", "-2"])
        if c.kind == "x":
            return r.choice(ANY + [str(r.randrange(-2, 9)), repr(r.choice(WORDS))])
        return repr(r.choice(WORDS)) if self.literal or r.random() < 0.95 else str(r.randrange(9))

    def other(self):
        """A literal of any type, to compare a column with across types."""
        return self.r.choice(ANY + ["3", "'3'", "'a'", "NULL", "'abc'", "0.5"])

    def number(self, cols, depth=0):
        r = self.r
        nums = [c for c in cols if c.kind == "i"]
        if not nums or r.random() < 0.2:
            return str(r.randrange(5))
        c = r.choice(nums)
        if depth or r.random() < 0.5:
            return c.name
        return f"({c.name} {r.choice('+-*')} {self.number(cols, 1)})"

    def condition(self, cols, qualify=""):
        r = self.r
        c = r.choice(cols)
        n = qualify + c.name
        k = r.random()
        # across types: a column beside a value or a column of another type, a value as a
        # condition, a number of a text (beside NEW and OLD SQLite converts nothing)
        if k < 0.15:
            d = r.choice(cols)
            return r.choice([f"{n} {r.choice(['=', '<', '>=', '<>'])} {self.other()}", f"{n} = {qualify}{d.name}", f"{n} < {qualify}{d.name}", f"{n}", f"NOT {n}", f"{n} IN ({self.other()}, {self.other()})", f"({n} + 0) = {self.other()}", f"{n} || '' = {qualify}{d.name}"])
        k = r.random()
        if k < 0.1:
            return f"{n} IS {r.choice(['', 'NOT '])}NULL"
        if k < 0.2 and c.kind in "tn":
            return f"{n} LIKE {r.choice(['a%', '%b', '%'])!r}"
        if k < 0.3:
            return f"{n} IN ({', '.join(self.value(c, 0.05) for _ in range(3))})"
        if k < 0.4:
            return f"{n} BETWEEN {self.value(c, 0)} AND {self.value(c, 0)}"
        if k < 0.5 and len(cols) > 1:
            return f"({self.condition(cols, qualify)} {r.choice(['AND', 'OR'])} {self.condition(cols, qualify)})"
        return f"{n} {r.choice(['=', '=', '=', '<', '<=', '>', '>=', '<>'])} {self.value(c, 0.03)}"

    def fails(self, p=0.25):
        return f" ON CONFLICT {self.r.choice(['ABORT', 'FAIL', 'IGNORE', 'REPLACE', 'ROLLBACK'])}" if self.r.random() < p else ""

    def references(self, kind, temp):
        """A REFERENCES clause to a key or UNIQUE column of a table made before, now and then
        (of the same schema: SQLite looks for it there)."""
        r = self.r
        parents = [(p, q) for p in self.tables if p.temp == temp for q in p.columns if q.kind == kind and (q.unique or (q.key and len(p.pk) == 1))]
        if not parents or r.random() >= 0.6:
            return ""
        p, q = r.choice(parents)
        d = f" REFERENCES {p.name}" + ("" if q.key and r.random() < 0.5 else f" ({q.name})") + r.choice(ACTIONS)
        if r.random() < 0.2:
            d += " DEFERRABLE INITIALLY DEFERRED"
        return d

    def column(self, i, kind, key, temp=False):
        """The i-th column of a new table whose key is of the kind `key`, and its definition."""
        r = self.r
        c = Column("cdefgh"[i], kind)
        refers = self.references(kind, temp)
        d = f"{c.name} {TYPES[kind]}"
        if i == 0 and key in ("int", "auto"):
            d += " PRIMARY KEY" + (" AUTOINCREMENT" if key == "auto" else self.fails(0.1))
            c.key = True
        elif (i == 0 and key.startswith("text")) or (i < 2 and key.startswith("two")):
            d += " NOT NULL"
            c.not_null = c.key = True
            if key.startswith("text"):
                d += " PRIMARY KEY"
        else:
            if r.random() < 0.2:
                d += " NOT NULL" + self.fails()
                c.not_null = True
            # (a SET DEFAULT has a default to set, often one that is a key of the parent)
            if r.random() < (0.8 if "SET DEFAULT" in refers else 0.3):
                c.default = self.value(c, 0.1)
                d += f" DEFAULT {c.default}" if r.random() < 0.7 else f" DEFAULT ({c.default})"
            if r.random() < 0.2:
                d += " UNIQUE" + self.fails()
                c.unique = True
            if r.random() < 0.15 and kind == "i":
                d += f" CHECK ({c.name} < 8)"
            d += refers
        return c, d

    def generated(self, t):
        """A generated column of a number or a text made of the columns before it."""
        r = self.r
        n = len(t.columns)
        cols = list(t.columns)
        kind = r.choice("it")
        g = Column("cdefgh"[n] if n < 6 else "z", kind)
        if kind == "i":
            body = self.number(cols)
        else:
            texts = [c for c in cols if c.kind in "tn"]
            body = f"{r.choice(texts).name} || 'q'" if texts else "'k'"
        g.generated = True
        return g, f"{g.name} {'INTEGER' if kind == 'i' else 'TEXT'} GENERATED ALWAYS AS ({body}) {r.choice(['STORED', 'VIRTUAL', ''])}".rstrip()

    def table(self, temp=False):
        r = self.r
        t = Table(self.name("t"))
        t.temp = temp
        defs, tail = [], []
        key = r.choice(["int", "int", "auto", "none", "text", "two", "two_without", "text_without"])
        kinds = [r.choice("iiitnrxm") for _ in range(r.randrange(2, 6))]
        if key in ("int", "auto"):
            kinds[0] = "i"
        if key.startswith("text"):
            kinds[0] = "t"
        for i, k in enumerate(kinds):
            c, d = self.column(i, k, key, temp)
            t.columns.append(c)
            defs.append(d)
        if key.startswith("two"):
            t.columns[0].key = t.columns[1].key = True
            tail.append("PRIMARY KEY (c, d)")
            t.pk = ["c", "d"]
        elif key != "none":
            t.pk = ["c"]
        if r.random() < 0.3:
            g, d = self.generated(t)
            defs.append(d)
            t.columns.append(g)
        if r.random() < 0.2 and len(t.columns) > 2:
            a, b = r.sample([c.name for c in t.columns], 2)
            tail.append(f"UNIQUE ({a}, {b})" + self.fails())
        if r.random() < 0.2:
            tail.append(f"CHECK ({self.number(t.columns)} <> 7)")
        t.rowid = not key.endswith("without")
        t.numbered = key in ("int", "auto", "none")
        t.sql = f"CREATE {'TEMP ' if temp else ''}TABLE {t.name} ({', '.join(defs + tail)})" + ("" if t.rowid else " WITHOUT ROWID")
        self.tables.append(t)
        return t.sql

    def index(self):
        r = self.r
        t = r.choice(self.tables)
        parts = []
        for c in r.sample(t.columns, min(len(t.columns), r.choice([1, 1, 2]))):
            k = r.random()
            if k < 0.15 and c.kind == "i":
                parts.append(f"{c.name} + 1")
            elif k < 0.3 and c.kind in "tn":
                parts.append(f"lower({c.name})")
            elif k < 0.4 and c.kind == "t" and not c.key and not c.unique:
                parts.append(f"{c.name} COLLATE NOCASE")
            else:
                parts.append(c.name + r.choice(["", "", " DESC"]))
        where = f" WHERE {self.condition(t.columns)}" if r.random() < 0.35 else ""
        name = self.name("x")
        unique = r.random() < 0.3
        t.indexes.append((parts, where))
        self.index_names.append((name, t))
        return f"CREATE {'UNIQUE ' if unique else ''}INDEX {name} ON {t.name} ({', '.join(parts)}){where}"

    def by_order(self, sql, pair):
        """Whether what a statement does may depend on which of several rows came first: SQLite
        takes them by row number or along an index, Qsql by primary key."""
        # a conflict or a reference resolves itself by changing other rows
        resolves = any(" ON CONFLICT " in t.sql or " ON DELETE " in t.sql or " ON UPDATE " in t.sql for t in self.tables)
        verb = sql.split()[0]
        triggers_update = any(f" UPDATE {t.name} SET " in self.trigger_text for t in self.tables)
        if verb not in ("UPDATE", "DELETE"):
            return verb in ("INSERT", "REPLACE") and triggers_update and (resolves or " OR " in sql or verb == "REPLACE")
        table = sql.split(" SET ")[0].split()[-1] if verb == "UPDATE" else sql.split()[2]
        where = sql.split(" RETURNING ")[0].split(" WHERE ", 1)
        try:
            hit = pair.lite.execute(f"SELECT count(*) FROM {table}" + (f" WHERE {where[1]}" if len(where) > 1 else "")).fetchone()[0]
        except Exception:
            return False
        several = hit > 1 and (" OR " in sql.split(" SET ")[0] or bool(self.triggers) or resolves)
        return several or (triggers_update and resolves)

    def trigger(self):
        r = self.r
        t = r.choice(self.tables)
        event = r.choice(["INSERT", "UPDATE", "DELETE"])
        timing = r.choice(["BEFORE", "AFTER"])
        of = f" OF {r.choice(t.plain()).name}" if event == "UPDATE" and r.random() < 0.4 else ""
        sides = {"INSERT": ["NEW"], "DELETE": ["OLD"], "UPDATE": ["NEW", "OLD"]}[event]
        # (the number a row gets is not settled before it is inserted)
        visible = [c for c in t.columns if not (timing == "BEFORE" and event == "INSERT" and t.auto_key(c))]
        visible = [c for c in visible if not c.generated] or t.plain()[:1]
        when = f" WHEN {self.condition(visible, r.choice(sides) + '.')}" if r.random() < 0.4 else ""
        body = []
        for _ in range(r.choice([1, 1, 2])):
            k = r.random()
            c = r.choice(visible)
            side = r.choice(sides)
            if k < 0.6:
                body.append(f"INSERT INTO log (what, a, b) VALUES ('{timing[0]}{event[0]}{t.name}', {side}.{c.name}, {r.choice(sides)}.{r.choice(visible).name})")
            elif k < 0.75:
                body.append(f"SELECT RAISE({r.choice(['IGNORE', 'IGNORE', 'ABORT, ' + repr('no ' + t.name), 'FAIL, ' + repr('stop'), 'ROLLBACK, ' + repr('back')])}) WHERE {self.condition(visible, side + '.')}")
            else:
                body.append(self.trigger_write(t, c, side))
        name = self.name("g")
        self.triggers.append(name)
        self.trigger_on[name] = t
        sql = f"CREATE TRIGGER {name} {timing} {event}{of} ON {t.name}{when} BEGIN {'; '.join(body)}; END"
        self.trigger_text += sql
        return sql

    def trigger_write(self, t, c, side):
        """A statement of a trigger on t that deletes or updates rows of another table by c."""
        r = self.r
        # (a trigger of the file writes to tables of the file: SQLite looks for them there)
        others = [o for o in self.tables if o is not t and not any(c.generated for c in o.columns) and (t.temp or not o.temp)]
        if not others:
            return "SELECT 1"
        o = r.choice(others)
        same = [q for q in o.plain() if q.kind == c.kind]
        if not same:
            return "DELETE FROM log WHERE what = 'none'"
        if r.random() < 0.5:
            return f"DELETE FROM {o.name} WHERE {r.choice(same).name} = {side}.{c.name}"
        # (several rows with one unique value: which of them stays depends on the order)
        q = r.choice([q for q in same if not q.unique and not q.key] or same)
        return f"UPDATE {o.name} SET {q.name} = {side}.{c.name} WHERE {self.condition(o.columns)}"

    def insert(self):
        r = self.r
        t = r.choice(self.tables)
        cols = [c for c in t.plain() if c.not_null or r.random() < 0.85] or t.plain()[:1]
        # (a key that is no number has to be given)
        cols = [c for c in t.plain() if c in cols or (c.key and not t.auto_key(c))]
        rows = r.choice([1, 1, 1, 2, 3])
        named = r.random() < 0.8 or cols != t.plain()

        def value(c):
            return self.value(c, 0.4 if t.auto_key(c) else 0 if c.key else 0.05 if c.not_null else 0.15)

        values = ", ".join("(" + ", ".join(value(c) for c in cols) + ")" for _ in range(rows))
        verb = r.choice(["INSERT"] * 6 + ["INSERT OR IGNORE", "INSERT OR REPLACE", "REPLACE", "INSERT OR FAIL", "INSERT OR ROLLBACK", "INSERT OR ABORT"])
        sql = f"{verb} INTO {t.name}{' (' + ', '.join(c.name for c in cols) + ')' if named else ''} VALUES {values}"
        if verb == "INSERT" and r.random() < 0.35:
            sql += self.upsert(t)
        if r.random() < 0.25:
            sql += " RETURNING " + r.choice(["*", t.plain()[0].name, ", ".join(c.name for c in t.columns)])
        return sql

    def upsert(self, t):
        """One ON CONFLICT clause or two."""
        r = self.r
        sql = ""
        targets = [(list(t.pk), "")] if t.pk else []
        targets += [([c.name], "") for c in t.columns if c.unique]
        for _ in range(r.choice([1, 1, 2]) if targets else 1):
            k = r.random()
            target = f" ({', '.join(r.choice(targets)[0])})" if targets and k < 0.85 else ""
            free = [c for c in t.plain() if not c.key]
            if not target or r.random() < 0.3 or not free:
                sql += f" ON CONFLICT{target} DO NOTHING"
                if not target:
                    break
            else:
                c = r.choice(free)
                sets = f"{c.name} = {r.choice([f'excluded.{c.name}', self.value(c)])}"
                sql += f" ON CONFLICT{target} DO UPDATE SET {sets}"
                if r.random() < 0.3:
                    sql += f" WHERE {self.condition(t.plain(), t.name + '.')}"
        return sql

    def one(self, t):
        """A condition that at most one row meets, now and then."""
        key = [c for c in t.columns if c.key]
        if not key or self.r.random() < 0.6:
            return ""
        return " AND ".join(f"{c.name} = {self.value(c, 0)}" for c in key)

    def update(self):
        r = self.r
        t = r.choice(self.tables)
        # (moving a key or a unique value of several rows: see the top)
        sets = []
        # (SQLite does not count a number an AUTOINCREMENT key got by an UPDATE)
        free = [c for c in t.plain() if not (c.key and "AUTOINCREMENT" in t.sql)]
        for c in r.sample(free, min(len(free), r.choice([1, 1, 2]))):
            v = self.value(c, 0 if c.key or c.not_null else 0.15)
            if c.kind == "i" and r.random() < 0.3:
                v = self.number(t.columns)
            sets.append(f"{c.name} = {v}")
        if not sets:
            return self.delete()
        verb = r.choice(["UPDATE"] * 6 + ["UPDATE OR IGNORE", "UPDATE OR REPLACE", "UPDATE OR FAIL"])
        where = f" WHERE {self.one(t) or self.condition(t.columns)}" if r.random() < 0.85 else ""
        tail = " RETURNING " + r.choice(["*", t.plain()[0].name]) if r.random() < 0.2 else ""
        return f"{verb} {t.name} SET {', '.join(sets)}{where}{tail}"

    def delete(self):
        r = self.r
        t = r.choice(self.tables)
        where = f" WHERE {self.one(t) or self.condition(t.columns)}" if r.random() < 0.95 else ""
        return f"DELETE FROM {t.name}{where}" + (" RETURNING *" if r.random() < 0.2 else "")

    def select(self):
        r = self.r
        if self.views and r.random() < 0.15:
            return f"SELECT * FROM {r.choice(self.views)[0]}"
        t = r.choice(self.tables)
        where = self.condition(t.columns)
        # along an index of the table
        if t.indexes and r.random() < 0.7:
            parts, filt = r.choice(t.indexes)
            p = parts[0].replace(" DESC", "")
            c = next((c for c in t.columns if c.name in p.replace("lower(", "").replace(")", "").split()), None)
            if c:
                value = self.value(c, 0)
                if "+" in p:
                    # (an expression has no type: nothing is converted for it)
                    value = value.strip("'")
                elif value[0] != "'" and c.kind in "tn":
                    value = repr(value)
                where = f"{p} {r.choice(['=', '=', '<', '>=', 'IS NOT'])} {value}"
                if filt and r.random() < 0.7:
                    where += " AND " + filt[7:]
                if r.random() < 0.3:
                    return f"SELECT {p} FROM {t.name} WHERE {where} ORDER BY {p}{r.choice(['', ' DESC'])}"
        return f"SELECT * FROM {t.name} WHERE {where}"

    def view(self):
        """A view of some columns of a table (a temporary one of a temporary table)."""
        r = self.r
        t = r.choice(self.tables)
        cols = r.sample(t.columns, min(len(t.columns), r.choice([1, 2, 3])))
        name = self.name("v")
        self.views.append((name, t))
        where = f" WHERE {self.condition(t.columns)}" if r.random() < 0.5 else ""
        qualified = r.random() < 0.3
        items = ", ".join(f"{t.name}.{c.name}" if qualified else c.name for c in cols)
        return f"CREATE {'TEMP ' if t.temp else ''}VIEW {name} AS SELECT {items} FROM {t.name}{where}"

    def drop(self):
        """A DROP of a table, an index, a trigger or a view, and what undoes its change of the
        model if both refuse it."""
        r = self.r
        k = r.random()
        # (one table of the file stays)
        droppable = [t for t in self.tables if t.temp or sum(not o.temp for o in self.tables) > 1]
        if k < 0.3 and len(self.tables) > 1 and droppable:
            t = r.choice(droppable)
            at = self.tables.index(t)
            gone = (list(self.index_names), dict(self.trigger_on), list(self.triggers))
            self.tables.remove(t)
            self.index_names = [x for x in self.index_names if x[1] is not t]
            self.trigger_on = {g: o for g, o in self.trigger_on.items() if o is not t}
            self.triggers = [g for g in self.triggers if g in self.trigger_on]

            def undo():
                self.tables.insert(at, t)
                self.index_names, self.trigger_on, self.triggers = gone

            return f"DROP TABLE {t.name}", undo
        lists = [(self.index_names, "INDEX"), (list(self.trigger_on.items()), "TRIGGER"), (self.views, "VIEW")]
        lists = [(items, word) for items, word in lists if items]
        if not lists:
            return "SELECT 1", None
        items, word = r.choice(lists)
        name, t = r.choice(items)
        if word == "INDEX":
            self.index_names.remove((name, t))
            return f"DROP INDEX {name}", lambda: self.index_names.append((name, t))
        if word == "VIEW":
            self.views.remove((name, t))
            return f"DROP VIEW {name}", lambda: self.views.append((name, t))
        del self.trigger_on[name]
        self.triggers.remove(name)

        def back():
            self.trigger_on[name] = t
            self.triggers.append(name)

        return f"DROP TRIGGER {name}", back

    def forget_temporary(self):
        """What is temporary is gone: the tables, their indexes and triggers, the views."""
        self.views = [(v, t) for v, t in self.views if not t.temp]
        self.tables = [t for t in self.tables if not t.temp]
        self.index_names = [(x, t) for x, t in self.index_names if not t.temp]
        self.trigger_on = {g: t for g, t in self.trigger_on.items() if not t.temp}
        self.triggers = [g for g in self.triggers if g in self.trigger_on]

    def alter(self):
        """An ALTER TABLE, and what undoes its change of the model if both refuse it."""
        r = self.r
        t = r.choice(self.tables)
        k = r.random()
        if k < 0.4 and len(t.columns) < 9:
            c = Column(self.name("n"), r.choice("itr"))
            d = f"{c.name} {TYPES[c.kind]}"
            if r.random() < 0.5:
                d += f" DEFAULT {self.value(c, 0)}"
                if r.random() < 0.4:
                    d += " NOT NULL"
                    c.not_null = True
            t.columns.append(c)
            return f"ALTER TABLE {t.name} ADD COLUMN {d}", lambda: t.columns.remove(c)
        c = r.choice(t.columns)
        if k < 0.7:
            old, new = c.name, self.name("m")
            c.name = new
            t.pk = [new if p == old else p for p in t.pk]
            before = list(t.indexes)
            t.indexes.clear()

            def undo():
                c.name = old
                t.pk = [old if p == new else p for p in t.pk]
                t.indexes.extend(before)

            return f"ALTER TABLE {t.name} RENAME COLUMN {old} TO {new}", undo
        if k < 0.85:
            old, t.name = t.name, self.name("t")

            def back():
                t.name = old

            return f"ALTER TABLE {old} RENAME TO {t.name}", back
        at = t.columns.index(c)
        t.columns.remove(c)
        return f"ALTER TABLE {t.name} DROP COLUMN {c.name}", lambda: t.columns.insert(at, c)


def constraint(message):
    """The kind of constraint an error names, if it names one."""
    return next((word for word in CONSTRAINTS if f"{word} constraint failed" in message), None)


def norm(v):
    return round(v, 9) if isinstance(v, float) else v


def rows_key(rows):
    # (in the order of types: NULL, numbers, texts, BLOBs)
    rank = lambda v: 0 if v is None else 2 if isinstance(v, str) else 3 if isinstance(v, bytes) else 1  # noqa: E731
    return sorted(([norm(v) for v in r] for r in rows), key=lambda r: [(rank(v), v if v is not None else 0) for v in r])


def same_order(a, b):
    """Rows in the same order, where texts that differ in case only are equal: they are to
    some of the orders."""
    order = [[[str(norm(v)).lower() for v in r] for r in rows] for rows in (a, b)]
    return order[0] == order[1] and rows_key(a) == rows_key(b)


class Pair:
    def __init__(self, path):
        self.path = path
        self.lite = sqlite3.connect(":memory:", isolation_level=None)
        self.q = qsql.connect(path)

    def both(self, sql):
        """(error or None, rows) of SQLite and of Qsql."""
        out = []
        for side in (lambda: self.lite.execute(sql).fetchall(), lambda: self.q.execute(sql).rows):
            try:
                out.append((None, [tuple(r) for r in side()]))
            except Exception as e:
                out.append((str(e).replace("invalid input: sql: ", "").replace("invalid input: ", ""), []))
        return out

    def counts(self):
        """(changes(), total_changes(), last_insert_rowid()) of SQLite and of Qsql."""
        sql = "SELECT changes(), total_changes(), last_insert_rowid()"
        return self.lite.execute(sql).fetchone(), tuple(self.q.execute(sql).rows[0])

    def dump(self, tables):
        """The first table whose rows differ, and both sets of them; None if none does."""
        for t in [*(t.name for t in tables), "log"]:
            sql = f"SELECT * FROM {t}"
            a, b = self.lite.execute(sql).fetchall(), self.q.execute(sql).rows
            if t == "log":
                a, b = [r[:3] for r in a], [r[:3] for r in b]
            if rows_key(a) != rows_key(b):
                return f"{t}: {rows_key(a)} | {rows_key(b)}"
        return None

    def described(self, gen):
        """The first thing sqlite_master, sqlite_temp_master or a PRAGMA says otherwise on the
        two; None if they agree."""
        r = gen.r
        # (SQLite's temporary sqlite_sequence stays as long as its connection, which is not
        # closed here when Qsql's is)
        asked = [f"SELECT type, name, tbl_name, sql FROM {m} WHERE name <> 'sqlite_sequence'" for m in ("sqlite_temp_master",)]
        asked.insert(0, "SELECT type, name, tbl_name, sql FROM sqlite_master")
        t = r.choice(gen.tables)
        asked += [f"PRAGMA {p}({t.name})" for p in ("table_info", "table_xinfo", "index_list", "foreign_key_list")]
        if gen.index_names:
            asked.append(f"PRAGMA index_xinfo({r.choice(gen.index_names)[0]})")
        for sql in asked:
            (a, ra), (b, rb) = self.both(sql)
            if (a is None) != (b is None) or rows_key(ra) != rows_key(rb):
                return f"{sql}: {a or rows_key(ra)} | {b or rows_key(rb)}"
        return None

    def in_transaction(self):
        return self.lite.in_transaction, self.q.in_transaction

    def idle(self):
        return self.in_transaction() == (False, False)

    def dangling(self):
        """Whether SQLite holds a row that refers to nothing (its own check says so)."""
        return self.lite.execute("PRAGMA foreign_key_check").fetchone() is not None

    def broken(self):
        """The rows of Qsql that refer to nothing, as its own check says, by table, table
        referred to and reference; None if it cannot say."""
        try:
            rows = self.q.execute("PRAGMA foreign_key_check").rows
        except Exception:
            return None
        out = {}
        for table, _, parent, fkid in rows:
            out[(table, parent, fkid)] = out.get((table, parent, fkid), 0) + 1
        return out

    def reopen(self, settings):
        """Close the Qsql side and open it again with the connection's settings."""
        self.q.close()
        self.q = qsql.connect(self.path)
        for s in settings:
            self.q.execute(s)


class Stop(Exception):
    """The case ends: `what` differed, or (None) the two may go different ways from here on
    for one of the reasons at the top."""

    def __init__(self, what=None):
        super().__init__(what)
        self.what = what


class Case:
    """One random database on both sides, and the statements run on it."""

    def __init__(self, seed, folder):
        self.rng = random.Random(seed)
        self.gen = Gen(self.rng)
        self.pair = Pair(os.path.join(folder, f"w{seed}.qsql"))
        self.script = []
        self.settings = []
        # what Qsql's check found when no transaction was open last
        self.broken = {}

    def close(self):
        self.pair.lite.close()
        self.pair.q.close()
        os.remove(self.pair.path)

    def shown(self, what):
        """What differed, and the statements that led to it."""
        script = self.script[-40:] if len(self.script) > 60 else self.script
        return what + "\n    " + ";\n    ".join(script) + ";"

    def setup(self):
        rng = self.rng
        self.settings = [f"PRAGMA foreign_keys = {rng.choice(['ON', 'ON', 'OFF'])}", f"PRAGMA recursive_triggers = {rng.choice(['OFF', 'OFF', 'ON'])}"]
        setup = [*self.settings, "CREATE TABLE log (what TEXT, a, b)"]
        # (the first of the file: a table stays when the temporary ones go)
        setup += [self.gen.table(i > 0 and rng.random() < 0.25) for i in range(rng.choice([1, 2, 2, 3]))]
        for sql in setup:
            self.script.append(sql)
            (a, _), (b, _) = self.pair.both(sql)
            if (a is None) != (b is None):
                raise Stop(f"setup: {a!r} | {b!r}")
            if a is not None:
                raise Stop

    def step(self):
        g, p = self.gen, self.pair
        undo = None
        k = self.rng.random()
        if k < 0.38:
            sql = g.insert()
        elif k < 0.51:
            sql = g.update()
        elif k < 0.58:
            sql = g.delete()
        elif k < 0.70:
            sql = g.select()
        elif k < 0.75:
            sql = g.index()
        elif k < 0.79:
            sql = g.trigger()
        elif k < 0.81:
            sql = g.view()
        elif k < 0.84 and p.idle():
            sql, undo = g.alter()
        elif k < 0.87:
            sql, undo = g.drop()
        elif k < 0.93:
            sql = self.rng.choice(["BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT s", "SAVEPOINT s", "ROLLBACK TO s", "RELEASE s"])
        elif k < 0.97:
            if d := p.described(g):
                raise Stop("what there is: " + d)
            return
        else:
            if p.idle():
                self.reopen()
            return
        self.statement(sql, undo)

    def reopen(self):
        p = self.pair
        p.reopen(self.settings)
        self.script.append("-- Qsql closed and opened again")
        self.gen.forget_temporary()
        # (the temporary tables and views of SQLite go too, as they would with its connection;
        # what is there is asked, as a transaction taken back may have kept some the model dropped)
        temporary = p.lite.execute("SELECT type, name FROM sqlite_temp_master WHERE type IN ('view', 'table') AND name NOT LIKE 'sqlite%' ORDER BY type DESC").fetchall()
        if temporary:
            p.lite.execute("PRAGMA foreign_keys = OFF")
            for kind, name in temporary:
                sql = f"DROP {kind.upper()} temp.{name}"
                self.script.append(f"{sql} -- on SQLite")
                p.lite.execute(sql)
            p.lite.execute(self.settings[0])
        if d := p.dump(self.gen.tables):
            raise Stop("after opening again: " + d)
        p.q.execute("SELECT check()")

    def statement(self, sql, undo):
        p = self.pair
        before = p.counts()
        self.script.append(sql)
        by_order = self.gen.by_order(sql, p)
        (a, ra), (b, rb) = p.both(sql)
        self.whole(b)
        if by_order and (self.parted(a, b) or ("RETURNING" in sql and rows_key(ra) != rows_key(rb))):
            raise Stop
        if a is None and b is None:
            self.both_answered(sql, ra, rb, before)
        elif (a is None) != (b is None):
            self.one_refused(sql, a, b)
        elif not self.both_refused(sql, a, b, before, undo):
            return
        if p.in_transaction()[0] != p.in_transaction()[1]:
            raise Stop(f"in a transaction: {p.in_transaction()}")
        if d := p.dump(self.gen.tables):
            raise Stop("rows after it: " + d)

    def whole(self, b):
        """After a statement Qsql carried out and that left no transaction open: with foreign
        keys on, no row refers to nothing that did not before."""
        p = self.pair
        if "foreign_keys = ON" not in self.settings[0] or p.in_transaction()[1]:
            return
        now = p.broken()
        if now is None:
            return
        if b is None and any(n > self.broken.get(k, 0) for k, n in now.items()):
            raise Stop(f"rows that refer to nothing after it: {now} (before: {self.broken})")
        self.broken = now

    def parted(self, a, b):
        """Whether the two went different ways on a statement, in any respect."""
        p = self.pair
        lite, q = p.counts()
        if a != b or lite != q:
            return True
        return p.in_transaction()[0] != p.in_transaction()[1] or p.dump(self.gen.tables) is not None

    def both_answered(self, sql, ra, rb, before):
        verb = sql.split()[0]
        # (Qsql says how many rows a write changed where SQLite returns nothing)
        if verb == "SELECT" or "RETURNING" in sql:
            same = same_order(ra, rb) if sql.startswith("SELECT") and "ORDER BY" in sql else rows_key(ra) == rows_key(rb)
            if not same:
                raise Stop(f"rows: {ra} | {rb}")
        if verb not in WRITES:
            return
        after = self.pair.counts()
        moved = [(now[0], now[1] - then[1]) for then, now in zip(before, after)]
        numbered = any(f" INTO {t.name} " in sql and t.numbered for t in self.gen.tables)
        if sql.startswith(("INSERT", "REPLACE")) and after[0][0] and "DO UPDATE" not in sql and numbered:
            moved = [(*m, now[2]) for m, now in zip(moved, after)]
        if moved[0] != moved[1]:
            raise Stop(f"counts: {moved[0]} | {moved[1]}")

    def one_refused(self, sql, a, b):
        """One of the two refused the statement: a difference, unless for a reason it may."""
        p = self.pair
        if a is None and b == "FOREIGN KEY constraint failed" and p.dangling():
            raise Stop  # SQLite let a row in that refers to nothing
        if b is None and a == "FOREIGN KEY constraint failed" and not p.dangling():
            raise Stop  # it still counts a row that a statement took back
        if b is None and sql.startswith("UPDATE") and constraint(a) == "UNIQUE":
            raise Stop  # rows that took each other's keys
        if a is None and "after drop column: table" in b:
            raise Stop  # SQLite drops a column a trigger writes to; the trigger fails later
        if b is None and "after drop column: no such column" in a:
            raise Stop  # a CHECK of the dropped column alone went with it
        if b is None and sql.startswith("ALTER TABLE") and a.startswith(("error in view ", "error in trigger ")) and "no such column: " in a and any(t.temp and f" {t.name} " in sql for t in self.gen.tables):
            raise Stop  # SQLite renames a column of a temporary table in a temporary view or trigger and then cannot read it
        raise Stop(f"outcome: {a!r} | {b!r}")

    def both_refused(self, sql, a, b, before, undo):
        """Both refused the statement: whether the rows are to be compared after it."""
        if undo:
            undo()
        if self.pair.counts()[0][1] != before[0][1] and any("AUTOINCREMENT" in t.sql and f" INTO {t.name} " in sql for t in self.gen.tables):
            raise Stop  # (after OR FAIL SQLite does not note the numbers it gave)
        if a == "datatype mismatch" and constraint(b) == "NOT NULL":
            raise Stop  # (SQLite's word for an INTEGER PRIMARY KEY that becomes NULL)
        if sql.startswith("UPDATE") and constraint(a) and constraint(b):
            return False  # (the first of several rows, or of several constraints)
        if constraint(a) != constraint(b) or (not constraint(a) and sql.split()[0] in WRITES and a != b):
            raise Stop(f"error: {a!r} | {b!r}")
        return True


def case(seed, statements, folder):
    """One random database. Returns (statements run, None or what differed and the script)."""
    c = Case(seed, folder)
    try:
        c.setup()
        for _ in range(statements):
            c.step()
    except Stop as stop:
        return len(c.script), None if stop.what is None else c.shown(stop.what)
    finally:
        c.close()
    return len(c.script), None


@dataclass
class Report:
    databases: int = 0
    statements: int = 0
    differing: int = 0
    # the first few of them, with the statements that led there
    shown: list[str] = field(default_factory=list)
    seconds: float = 0.0


def run(first, seeds, statements=60, show=5, echo=None):
    """The databases of the seeds first, first + 1, ...: a Report; `echo` is given each
    difference shown as it is found."""
    report = Report()
    t0 = time.perf_counter()
    with tempfile.TemporaryDirectory() as folder:
        for seed in range(first, first + seeds):
            try:
                n, what = case(seed, statements, folder)
            except Exception as e:
                n, what = 0, f"the case itself failed: {type(e).__name__}: {e}"
            report.databases += 1
            report.statements += n
            if what:
                report.differing += 1
                if report.differing <= show:
                    report.shown.append(f"seed {seed}: {what}")
                    if echo:
                        echo(report.shown[-1] + "\n")
    report.seconds = time.perf_counter() - t0
    return report


def main(argv=None):
    ap = argparse.ArgumentParser(description="random writes on SQLite and Qsql")
    ap.add_argument("first", type=int)
    ap.add_argument("seeds", type=int)
    ap.add_argument("statements", type=int, nargs="?", default=60)
    ap.add_argument("--show", type=int, default=5)
    a = ap.parse_args(argv)
    r = run(a.first, a.seeds, a.statements, a.show, echo=print)
    print(f"{r.databases} databases, {r.statements} statements, {r.differing} that differ")
    return r.differing


if __name__ == "__main__":
    sys.exit(1 if main() else 0)
