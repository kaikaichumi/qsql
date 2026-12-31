"""The scalar functions and operators of Qsql's SQL against SQLite's: random calls, one value
each, with arguments of every type (texts that are numbers and texts that are not, BLOBs,
large integers) in the place of those of the kind a function takes, now and then.

A call both answer must give the same value of the same type, and a call SQLite answers has to
be answered: what Qsql refuses on purpose is a JSON value made of a BLOB (SQLite reads one as
JSONB), JSON5 and numbers in JSON beyond a REAL, and huge widths of printf()
(`OWN_REFUSALS`).

Left out, because the answers differ and are meant to: `upper('é')` (SQLite knows only A to Z),
JSON with a name twice in one object (Qsql keeps the last) or with numbers written in another
way than the function would (`1e3`, `-2.50`), and a step over the year 1 or 9999.
JSON Qsql writes has its characters as they are (`\\u00e9` is é) and all digits of a float.
Some of these still come up, where an argument is replaced by a value of another kind.

Qsql answers as SQLite 3.55 does. What that version changed (the digits of a REAL as a text,
`weekday -1`, `end of month`, hour 24, `%j`, the word `inf`, `log()` in a base below 1) is
drawn only beside an SQLite that has it, and what an older one answers otherwise of the rest
is named by `OLDER`: so a run beside 3.55 compares everything, and one beside an older SQLite
what the two have in common.

`known()` names the kind of a mismatch that is one of those (`KNOWN`), so that a run reports
what is new apart from what is meant. A BLOB that is no UTF-8 is a text with its bytes
replaced in Qsql, where SQLite gives bytes Python cannot read as a text.
"""

from __future__ import annotations

import collections
import json
import os
import random
import re
import sqlite3
import tempfile
from dataclasses import dataclass, field

INTS = [0, 1, -1, 2, 3, 5, 7, 10, 42, 100, -17, 255, 1000, 2**31, 2**53 + 1, 2**63 - 1, -(2**63)]
REALS = [0.0, 0.5, -0.5, 1.0, 1.5, 2.5, -2.5, 3.14159, 1e10, 1e17, 1e-5, 123456.789, 0.1, -1e100, 2451545.0, 1e-300]
# Qsql answers as SQLite 3.55 does, and SQLite before it answers some calls otherwise. What
# 3.55 changed is drawn only where the SQLite beside it is one (`NEWER`); of the calls drawn
# for every version, `OLDER` names the kinds an older SQLite answers otherwise. A REAL as a
# text is one of them: since 3.53 it has the digits it is read back from,
# '0.33333333333333331', before that 15 at most, '0.333333333333333'.
SQLITE = sqlite3.sqlite_version_info
NEWER = SQLITE >= (3, 55)
if NEWER:
    REALS += [1e15, 1e16, 1 / 3, 0.1 + 0.2, -0.004, 0.49999999999999994, 9007199254740993.0]
TEXTS = ["", "a", "abc", "ABC", "Hello World", "  pad ", "xxabcxx", "中文字", "é", "a,b,c", "1", "12", "3.5", "1e3", "it's", "naïve", "%", "_", "a\nb", "0x1F", "\U0001f600z", " 5 ", "5x", "-0", "1e400", "9223372036854775808", "-9223372036854775808", ".5", "1.5e", "+7", "5.", 'q"uo\\te\t']
if NEWER:
    TEXTS += ["inf", "-Inf", "3500000000000000.2500001"]
BLOBS = [b"", b"\x00", b"abc", b"\xff\x00\x10", "中".encode(), b"12", b"-1.5"]
DATES = ["2024-01-31", "2024-02-29", "2023-12-31 23:59:59", "2024-03-10T08:30", "2024-06-15 12:00:00.123", "2000-01-01 00:00:00Z", "2024-01-01 10:00:00+08:00", "12:34", "12:34:56", "12:34:56.789", "0801-01-01", "9989-12-31", "2024-13-01", "2024-1-1", "hello", "1969-12-31", "2024-12-30", "2021-01-03", "1900-03-01"]
MODS = ["+1 day", "-1 day", "+1 month", "-1 month", "+13 months", "+1 year", "-4 years", "+1.5 days", "90 minutes", "-30 seconds", "+2 hours", "+0.5 hours", "start of month", "start of year", "start of day", "weekday 0", "weekday 1", "weekday 6", "utc", "localtime", "ceiling", "floor", "+01:30", "-00:00:30", "+0001-02-03", "-0000-01-00 12:00", "sideways", "START OF MONTH", "+1 DAY", "subsec", "auto"]
JSONS = ['{"a":1,"b":[1,2,{"c":"x"}],"d":null,"e":1.5,"f":true,"g":{"h":[]}}', "[1,2.0,\"3\",null,false,[4,5]]", "null", "true", "3", "-2.5", '"str"', '"q\\"uoéte"', "{}", "[]", "[1,2", "nope", '{"a":{"a":{"a":1}}}', '{"x y":1,"z.w":2}', "  [ 1 , 2 ]  ", "0.1"]
PATHS = ["$", "$.a", "$.b", "$.b[0]", "$.b[2].c", "$.b[#-1]", "$.b[#]", "$[0]", "$[5]", "$[#-1]", "$.g.h", "$.g.h[0]", "$.zz", "$.zz.y", "$.\"x y\"", "$.\"z.w\"", "a", "b", "$.a.a", "$[1]", "$.e", "$.f", "$.d"]
FORMATS = ["%d", "%5d", "%-5d|", "%05d", "%+d", "%,d", "% d", "%x", "%X", "%#x", "%o", "%s", "%10s", "%-10s|", "%.2s", "%f", "%.2f", "%8.3f", "%-8.1f|", "%e", "%.3e", "%g", "%.3g", "%G", "%%", "%c", "%q", "%Q", "%w", "%5c", "%.0f", "%+.1f", "%,.2f", "%010.2f", "%i", "%u", "a%db%sc", "%!.15g", "%*d", "%z"]
if NEWER:
    DATES += ["2024-01-31 24:00:00", "24:00", "2024-02-30", "2024-01-15 24:00:01"]
    MODS += ["weekday -1", "weekday -0", "weekday -6", "end of month", "end of year", "end of day", "+24:00", "+01:30:15.5", "-12:00", "+10:00Z", "subsec", "+0000-01-00 24:00"]
    FORMATS += ["%j", "%J", "%8j|", "%.3J", "%#06x", "%#o", "%#05o", "%r", "%06r", "%.5r", "%#.2f", "%#.0f", "%!.17g", "%!.20g", "%!.3f", ""]
STRFTIME = ["%Y-%m-%d", "%H:%M:%S", "%f", "%j", "%J", "%s", "%w", "%u", "%W", "%U", "%V", "%G", "%g", "%e", "%k", "%l", "%I", "%p", "%P", "%R", "%T", "%F", "%D", "%%", "%Y%m%dT%H%M%S", "%d of %m", "%q", "x"]


@dataclass
class Report:
    calls: int = 0
    both_failed: int = 0
    refused: collections.Counter = field(default_factory=collections.Counter)
    refusals: dict = field(default_factory=dict)
    mismatches: list = field(default_factory=list)


def literal(v) -> str:
    if v is None:
        return "NULL"
    if isinstance(v, bytes):
        return f"x'{v.hex()}'"
    if isinstance(v, str):
        return "'" + v.replace("'", "''") + "'"
    if v == -(2**63):
        return "(-9223372036854775807 - 1)"
    return repr(v)


class Calls:
    def __init__(self, rng: random.Random):
        self.r = rng

    def int_(self):
        return self.r.choice(INTS) if self.r.random() < 0.6 else self.r.randint(-20, 200)

    def small(self):
        return self.r.randint(-6, 8)

    def real(self):
        return self.r.choice(REALS) if self.r.random() < 0.6 else round(self.r.uniform(-1000, 1000), self.r.randint(0, 6))

    def num(self):
        return self.int_() if self.r.random() < 0.5 else self.real()

    def text(self):
        return self.r.choice(TEXTS)

    def any(self):
        return self.r.choice([self.int_, self.real, self.text, self.text, lambda: None, lambda: self.r.choice(BLOBS)])()

    def date(self):
        return self.r.choice(DATES) if self.r.random() < 0.85 else self.r.choice([2451545.0, 2460000.25, 1704067200.0])

    def args(self, *makers):
        # now and then a NULL, or something of another kind
        return [None if self.r.random() < 0.04 else self.any() if self.r.random() < 0.15 else m() for m in makers]

    def some(self, maker, lo, hi):
        return [maker] * self.r.randint(lo, hi)

    def call(self) -> tuple[str, list]:
        r = self.r
        path, doc = (lambda: r.choice(PATHS)), (lambda: r.choice(JSONS))
        mods = lambda: r.choice(MODS)  # noqa: E731
        table = [
            ("abs", [self.num]), ("sign", [self.num]), ("round", [self.num]), ("round", [self.real, self.small]), ("ceil", [self.num]), ("floor", [self.num]),
            ("log", [lambda: r.choice([2, 10, 0, 1, -2])]),
            ("length", [self.any]), ("octet_length", [self.any]), ("upper", [lambda: r.choice(["abc", "Zz9", "中a", 5, 1.5, None])]), ("lower", [self.any]), ("hex", [self.any]), ("quote", [lambda: r.choice([self.text(), self.int_(), 0.5, 1e100, None, b"\x01"])]), ("typeof", [self.any]),
            ("unicode", [self.text]), ("char", self.some(lambda: r.choice([65, 97, 20013, 0x1F600, 10]), 1, 3)), ("trim", [self.text]), ("ltrim", [self.text]), ("rtrim", [self.text]),
            ("trim", [self.text, lambda: r.choice(["x", " ", "ab", "中", ""])]), ("ltrim", [self.text, lambda: r.choice(["x", "H", ""])]), ("rtrim", [self.text, lambda: r.choice(["x", "字", "d"])]),
            ("substr", [self.text, self.small]), ("substr", [self.text, self.small, self.small]), ("substring", [lambda: r.choice([12345, 2.75, b"abcde", "中文字a"]), self.small, self.small]),
            ("replace", [self.text, lambda: r.choice(["a", "x", "", "中", "l"]), self.text]), ("instr", [self.text, lambda: r.choice(["a", "b", "", "文", "World"])]), ("instr", [self.any, self.any]),
            ("coalesce", self.some(self.any, 2, 4)), ("ifnull", [self.any, self.any]), ("nullif", [self.any, self.any]), ("iif", [lambda: r.choice([0, 1, 2, None, 0.0]), self.any, self.any]),
            ("min", self.some(self.any, 2, 4)), ("max", self.some(self.any, 2, 4)), ("concat", self.some(self.any, 1, 4)), ("concat_ws", [lambda: r.choice([",", "", "--"])] + self.some(lambda: r.choice(["a", 1, 2.5, None, "中"]), 1, 4)),
            ("like", [lambda: r.choice(["a%", "%b%", "ABC", "_bc", "%中%", "%", "É"]), self.text]), ("glob", [lambda: r.choice(["a*", "*b*", "[A-Z]*", "?bc", "[^a]*", "*中*", "[]x]*"]), self.text]), ("unhex", [lambda: r.choice(["616263", "6", "zz", "", "E4B8AD", "61 62"])]),
            ("printf", [lambda: r.choice(FORMATS)] + self.some(self.any, 0, 3)), ("format", [lambda: r.choice(FORMATS), self.num, self.num]),
            ("printf", [lambda: r.choice(FORMATS), self.real]), ("printf", [lambda: r.choice(FORMATS), self.int_]), ("printf", [lambda: r.choice(FORMATS), self.text]),
            ("date", [self.date] + self.some(mods, 0, 3)), ("time", [self.date] + self.some(mods, 0, 2)), ("datetime", [self.date] + self.some(mods, 0, 3)), ("julianday", [self.date] + self.some(mods, 0, 2)), ("unixepoch", [self.date] + self.some(mods, 0, 2)),
            ("datetime", [self.int_, lambda: r.choice(["unixepoch", "julianday", "auto"])]), ("strftime", [lambda: r.choice(STRFTIME), self.date] + self.some(mods, 0, 2)), ("timediff", [self.date, self.date]),
            ("json", [doc]), ("json_valid", [doc]), ("json_type", [doc]), ("json_type", [doc, path]), ("json_extract", [doc] + self.some(path, 1, 3)), ("json_array_length", [doc]), ("json_array_length", [doc, path]),
            ("json_array", self.some(self.any, 0, 4)), ("json_object", [lambda: r.choice(["a", "中"]), self.any, lambda: r.choice(["b", "'\""]), self.any]), ("json_quote", [self.any]),
            ("json_set", [doc, path, self.any]), ("json_insert", [doc, path, self.any]), ("json_replace", [doc, path, self.any, path, self.any]), ("json_remove", [doc] + self.some(path, 1, 2)), ("json_patch", [doc, doc]),
        ]
        if NEWER:
            table += [("log", [lambda: r.choice([0.5, 2, 10, 0, 1, -2, 0.25]), self.any]), ("substr", [lambda: r.choice(BLOBS), self.small]), ("substr", [self.text, lambda: r.choice([-100, -(2**62), -1e100])])] * 2
        name, makers = r.choice(table)
        return name, self.args(*makers)

    def expression(self) -> tuple[str, str]:
        r = self.r
        kind = r.randint(0, 11)
        if kind < 7:
            name, args = self.call()
            return name, f"{name}({', '.join(literal(a) for a in args)})"
        if kind == 7:
            t = r.choice(["INTEGER", "REAL", "TEXT", "NUMERIC", "BLOB", "INT", "VARCHAR(10)", "DOUBLE"])
            return f"cast {t}", f"CAST({literal(self.any())} AS {t})"
        a, b, c = self.any(), self.any(), self.any()
        if kind == 8:
            # a condition of any value, and the conditions between values of any types
            form = r.choice(["NOT {a}", "{a} AND {b}", "{a} OR {b}", "CASE WHEN {a} THEN 1 ELSE 0 END", "{a} BETWEEN {b} AND {c}", "{a} IN ({b}, {c})", "{a} NOT IN ({b})", "{a} IN ({b})", "CASE {a} WHEN {b} THEN 'x' WHEN {c} THEN 'y' ELSE 'z' END", "{a} IS NOT {b}", "{a} IS TRUE"])
            return "condition", form.format(a=literal(a), b=literal(b), c=literal(c))
        if kind == 9:
            return "unary", r.choice(["-{a}", "~{a}", "+{a}", "- -{a}"]).format(a=literal(a))
        op = r.choice(["||", "+", "-", "*", "/", "%", "&", "|", "<<", ">>", "=", "<", "<=", ">", "<>", "IS", "->", "->>"])
        a, b = (r.choice(JSONS), r.choice(PATHS + [0, 1, -1])) if op in ("->", "->>") else (a, b)
        return op, f"{literal(a)} {op} {literal(b)}"


def same(a, b) -> bool:
    if type(a) is bool:
        a = int(a)
    if type(a) is not type(b):
        return False
    if isinstance(a, float):
        return a == b or abs(a - b) <= 1e-14 * max(abs(a), abs(b)) or (a != a and b != b)
    return a == b


TIME_FUNCTIONS = ("date", "time", "datetime", "julianday", "unixepoch", "strftime", "timediff")
PRINTF = ("printf", "format")


def _same_json(a: str, b: str) -> bool:
    """Whether two texts are the same JSON; a number of more digits than a REAL has may have
    become the REAL beside the nearest one (SQLite reads the first 19 digits)."""

    def alike(x, y) -> bool:
        if isinstance(x, float) and isinstance(y, float):
            return x == y or abs(x - y) <= 4e-16 * max(abs(x), abs(y))
        if type(x) is not type(y):
            return False
        if isinstance(x, list):
            return len(x) == len(y) and all(alike(i, j) for i, j in zip(x, y))
        if isinstance(x, dict):
            return list(x) == list(y) and all(alike(x[k], y[k]) for k in x)
        return x == y

    try:
        return alike(json.loads(a), json.loads(b))
    except ValueError:
        return False


def _first_date(name: str, sql: str):
    """The date a call of a date function starts from, as written: a text (a BLOB as its
    text) or a number."""
    args = sql.split("(", 1)[1]
    if name == "strftime":
        # (after the format: a text, or whatever was drawn in its place, 100 or NULL)
        m = re.match(r"(?:'(?:[^']|'')*'|x'[0-9a-f]*'|[^,']+), ", args)
        args = args[m.end():] if m else ""
    m = re.match(r"'((?:[^']|'')*)'|x'([0-9a-f]*)'|\(?(-?[\d.]+(?:e[-+]?\d+)?)", args)
    if not m:
        return None
    if m.group(2) is not None:
        return bytes.fromhex(m.group(2)).decode("utf-8", "replace")
    return m.group(1) if m.group(1) is not None else m.group(3)


def _day_number(name: str, sql: str) -> float | None:
    """The day number a call starts from, if it starts from a number that is one."""
    d = _first_date(name, sql)
    # (a text with spaces around a number is that number)
    d = d.strip() if isinstance(d, str) else d
    # (the word inf is a number since SQLite 3.55, and one that counts no day)
    if d is None or not re.fullmatch(r"[-+]?[\d.]+(e[-+]?\d+)?|[-+]?[iI][nN][fF]", d) or "'unixepoch'" in sql or "'auto'" in sql:
        return None
    return float(d)


def _no_day(name: str, sql: str) -> bool:
    """Whether a call starts from a number that counts no day (SQLite has 5373484.5 of them)."""
    day = _day_number(name, sql)
    return day is not None and not 0 <= day < 5373484.5


def _before_year_one(name: str, sql: str) -> bool:
    day = _day_number(name, sql)
    # (the first day of the year 1; SQLite, where a step goes before the year -4713, starts
    # again from 2000-01-01 at a 'utc' after it)
    return day is not None and day < 1721425.5


def _but_fraction(q, s) -> bool:
    """Whether two times are the same but for the fraction of a second the first one has."""
    if isinstance(q, str) and isinstance(s, str):
        return re.sub(r"\.\d{3}", "", q) == s
    return isinstance(q, float) and isinstance(s, (int, float)) and int(q) == int(s)


def _concat_ws_empty(sql: str, q, s) -> bool:
    if not isinstance(q, str) or not isinstance(s, str):
        return False
    m = re.match(r"SELECT concat_ws\((?:'((?:[^']|'')*)'|(-?[\d.]+(?:e[+-]?\d+)?),)", sql)
    if not m or not (m.group(1) or m.group(2)) or (m.group(2) and "e" in m.group(2)):
        # a separator this does not read (1e-300, which is written 1.0e-300, or a BLOB):
        # Qsql's answer is SQLite's and more
        return re.search(r", (?:x)?''[,)]", sql) is not None and len(q) > len(s)
    sep = m.group(1).replace("''", "'") if m.group(1) is not None else m.group(2)
    return [x for x in q.split(sep) if x] == [x for x in s.split(sep) if x]


# (kind, whether Qsql answers otherwise on purpose, the test on (function, call, Qsql, SQLite))
KNOWN = [
    ("upper() and lower() of letters beyond A to Z", True, lambda n, sql, q, s: n in ("upper", "lower") and not sql.isascii()),
    ("JSON of the same value with its numbers written another way (1e3)", True, lambda n, sql, q, s: n.startswith("json") and isinstance(q, str) and isinstance(s, str) and _same_json(q, s)),
    ("a date before the year 1", True, lambda n, sql, q, s: n in TIME_FUNCTIONS and _before_year_one(n, sql)),
    # (JSON is Qsql's own type: a BLOB is no JSON to it, where SQLite reads one as JSONB; a
    # number beyond a REAL is none either; and -0 is the REAL it is read as)
    ("JSON of a BLOB, which SQLite reads as JSONB", True, lambda n, sql, q, s: n.startswith("json") and re.search(r"\(x'", sql) is not None),
    ("JSON with a number beyond a REAL (1e400)", True, lambda n, sql, q, s: n.startswith("json") and re.search(r"\d[eE]\d{3}", sql) is not None),
    ("JSON's -0, a REAL in Qsql", True, lambda n, sql, q, s: n.startswith("json") and "'-0'" in sql and (q in ("real", "-0.0", -0.0) and s in ("integer", "-0", 0) or isinstance(q, str) and isinstance(s, str) and q.replace("-0.0", "-0") == s)),
    # (a BLOB that is no UTF-8 is a text with replaced bytes in Qsql; SQLite's text of it cannot be
    # read by Python)
    ("a BLOB that is not UTF-8 as a text", True, lambda n, sql, q, s: isinstance(q, str) and "\ufffd" in q and isinstance(s, str) and s.startswith("error: Could not decode")),
    # (Qsql answers NULL once a step has no time to start from; where a 'utc' or a 'localtime'
    # comes after it, SQLite goes on from 2000-01-01)
    ("'utc' or 'localtime' after a step from a number that counts no day: SQLite goes on from 2000-01-01", True, lambda n, sql, q, s: n in TIME_FUNCTIONS and q is None and ("'utc'" in sql or "'localtime'" in sql) and _no_day(n, sql)),
]


# The same for what an SQLite before 3.55 answers otherwise, of the calls drawn for every
# version: (kind, the first version that answers as Qsql does, the test).
OLDER = [
    # (a format without a conversion gave NULL where it had no character to write)
    ("printf() of a format that writes nothing: NULL before 3.55", (3, 55), lambda n, sql, q, s: n in PRINTF and q == "" and s is None),
    ("substr() of a BLOB of no bytes: NULL before 3.55", (3, 55), lambda n, sql, q, s: n in ("substr", "substring") and q == b"" and s is None),
    ("substr(X, Y) with Y far before the start: nothing before 3.55", (3, 55), lambda n, sql, q, s: n == "substr" and isinstance(q, (str, bytes)) and s in ("", b"") and re.search(r", \(?'?-(\d{16,}|\d+(\.\d+)?e\+?\d{2,})[^,]*\)$", sql) is not None),
    # (1900 was no leap year, and the C library is asked about another year: 3.55 writes the day that is)
    ("a 29 February there was none of, from 'localtime' or 'utc': 1 March since 3.55", (3, 55), lambda n, sql, q, s: n in TIME_FUNCTIONS and ("'localtime'" in sql.lower() or "'utc'" in sql.lower()) and isinstance(q, str) and isinstance(s, str) and "-02-29" in s and "-03-01" in q),
    ("'utc' after 'subsec' keeps the fraction: not before 3.55", (3, 55), lambda n, sql, q, s: n in TIME_FUNCTIONS and "'subsec'" in sql.lower() and "'utc'" in sql.lower() and _but_fraction(q, s)),
    ("concat_ws() with an empty text or BLOB: left out before 3.53", (3, 53), lambda n, sql, q, s: n == "concat_ws" and _concat_ws_empty(sql, q, s)),
    ("quote() of a real that 15 digits do not give back: 20 digits before 3.53", (3, 53), lambda n, sql, q, s: n == "quote" and isinstance(q, str) and isinstance(s, str) and _same_json(q, s)),
]


# What Qsql refuses on purpose where SQLite answers: JSON made of a BLOB (SQLite reads one as
# JSONB), JSON5 and numbers beyond a REAL in JSON, and widths of printf() beyond 10,000,000.
OWN_REFUSALS = ("JSON cannot hold a BLOB", "JSON is expected, got BLOB", "malformed JSON", "string or blob too big")


def own_refusal(error: str) -> bool:
    return any(w in error for w in OWN_REFUSALS)


def known(mismatch) -> tuple[str, bool] | None:
    """The kind of a mismatch (function, call, Qsql's value, SQLite's) and whether it is meant,
    if it is one of `KNOWN`."""
    name, sql, q, s = mismatch
    older = [(kind, True, test) for kind, since, test in OLDER if SQLITE < since]
    for kind, meant, test in KNOWN + older:
        try:
            if test(name, sql, q, s):
                return kind, meant
        except (ValueError, IndexError, TypeError, StopIteration):
            continue
    return None


def run(calls: int, seed: int = 1) -> Report:
    import qsql

    report = Report()
    make = Calls(random.Random(seed))
    with tempfile.TemporaryDirectory(prefix="qsql-func-") as tmp:
        db = qsql.connect(os.path.join(tmp, "f.qsql"))
        lite = sqlite3.connect(":memory:")
        for _ in range(calls):
            name, text = make.expression()
            sql = f"SELECT {text}"
            report.calls += 1
            q = q_err = s = s_err = None
            try:
                q = list(db.execute(sql))[0][0]
            except Exception as e:  # noqa: BLE001
                q_err = str(e)
            except BaseException as e:  # a panic of the engine
                if type(e).__name__ != "PanicException":
                    raise
                report.mismatches.append((name, sql, f"PANIC {e}", None))
                continue
            try:
                s = lite.execute(sql).fetchone()[0]
            except (sqlite3.Error, UnicodeDecodeError, OverflowError) as e:
                s_err = str(e)
            if q_err and s_err:
                report.both_failed += 1
            elif q_err and own_refusal(q_err):
                report.refused[name] += 1
                report.refusals.setdefault((name, q_err[-70:]), (sql, s))
            elif q_err:
                report.mismatches.append((name, sql, f"error: {q_err}", s))
            elif s_err and q is None and "NULL" in sql:
                report.both_failed += 1  # a NULL beside a bad path or document
            elif s_err:
                report.mismatches.append((name, sql, q, f"error: {s_err}"))
            elif not same(q, s):
                report.mismatches.append((name, sql, q, s))
        db.close()
        lite.close()
    return report
