"""SQL text as SQLite writes it: tokens, statements, the parts of a CREATE TABLE, literals.

Used by the SQLite importer (which reads the schema's text from `sqlite_master`) and by the
command-line program (which has to know where a statement ends). Nothing here runs SQL.
"""

from __future__ import annotations

import math
import re
from dataclasses import dataclass, field
from typing import Any, Iterator, Optional

# ---- tokens ----


@dataclass(frozen=True)
class Token:
    kind: str  # space, comment, string, name (quoted), word, number, blob, param, op, end
    text: str
    start: int
    end: int

    @property
    def upper(self) -> str:
        return self.text.upper() if self.kind == "word" else ""


_NUMBER = re.compile(r"0[xX][0-9a-fA-F]+|(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?")
_WORD = re.compile(r"[A-Za-z_\u0080-\U0010ffff][A-Za-z0-9_$\u0080-\U0010ffff]*")
_PARAM = re.compile(r"\?\d*|[:@$][A-Za-z0-9_\u0080-\U0010ffff]+")
_OPS = ("||", "<<", ">>", "<=", ">=", "==", "!=", "<>", "->>", "->", "::")


def tokens(sql: str) -> list[Token]:
    """Every token of `sql`, spaces and comments included. Text that does not end (a string
    or comment left open) becomes one token up to the end, so nothing is ever lost."""
    out: list[Token] = []
    i, n = 0, len(sql)
    while i < n:
        c = sql[i]
        if c.isspace():
            j = i + 1
            while j < n and sql[j].isspace():
                j += 1
            out.append(Token("space", sql[i:j], i, j))
        elif sql.startswith("--", i):
            j = sql.find("\n", i)
            j = n if j < 0 else j
            out.append(Token("comment", sql[i:j], i, j))
        elif sql.startswith("/*", i):
            j = sql.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(Token("comment", sql[i:j], i, j))
        elif c in "'\"`":
            j = _closing(sql, i, c)
            out.append(Token("string" if c == "'" else "name", sql[i:j], i, j))
        elif c == "[":
            j = sql.find("]", i + 1)
            j = n if j < 0 else j + 1
            out.append(Token("name", sql[i:j], i, j))
        elif c in "xX" and i + 1 < n and sql[i + 1] == "'":
            j = _closing(sql, i + 1, "'")
            out.append(Token("blob", sql[i:j], i, j))
        elif c.isdigit() or (c == "." and i + 1 < n and sql[i + 1].isdigit()):
            m = _NUMBER.match(sql, i)
            out.append(Token("number", m.group(), i, m.end()))
        elif _WORD.match(sql, i):
            m = _WORD.match(sql, i)
            out.append(Token("word", m.group(), i, m.end()))
        elif c in "?:@$" and _PARAM.match(sql, i) and not sql.startswith("::", i):
            m = _PARAM.match(sql, i)
            out.append(Token("param", m.group(), i, m.end()))
        else:
            op = next((o for o in _OPS if sql.startswith(o, i)), c)
            out.append(Token("op", op, i, i + len(op)))
        i = out[-1].end
    return out


def _closing(sql: str, i: int, quote: str) -> int:
    """The end of the quoted text that starts at `i`: a doubled quote is part of it."""
    j = i + 1
    while True:
        k = sql.find(quote, j)
        if k < 0:
            return len(sql)
        if sql.startswith(quote * 2, k):
            j = k + 2
            continue
        return k + 1


def significant(toks: list[Token]) -> list[Token]:
    return [t for t in toks if t.kind not in ("space", "comment")]


def unquote(text: str) -> str:
    """The name a (possibly quoted) identifier token stands for."""
    if len(text) >= 2 and text[0] in "\"'`" and text[-1] == text[0]:
        q = text[0]
        return text[1:-1].replace(q * 2, q)
    if len(text) >= 2 and text[0] == "[" and text[-1] == "]":
        return text[1:-1]
    return text


def quote(name: str) -> str:
    """A name as Qsql reads it back exactly: always in double quotes."""
    return '"' + name.replace('"', '""') + '"'


def same_name(a: str, b: str) -> bool:
    """Names compare as SQLite and Qsql compare them: ASCII letters without case."""
    return _ascii_lower(a) == _ascii_lower(b)


def _ascii_lower(s: str) -> str:
    return s.translate(_LOWER)


_LOWER = {c: c + 32 for c in range(ord("A"), ord("Z") + 1)}


def requote(sql: str) -> str:
    """`sql` with SQLite's other ways of quoting a name ([name], `name`) written in double
    quotes, which is the only way Qsql has. Everything else stays as it was written."""
    parts = []
    last = 0
    for t in tokens(sql):
        if t.kind == "name" and t.text[0] in "[`":
            parts.append(sql[last : t.start])
            parts.append(quote(unquote(t.text)))
            last = t.end
    parts.append(sql[last:])
    return "".join(parts)


# ---- statements ----


def split_statements(text: str) -> list[tuple[str, int]]:
    """The statements of `text` with the line each begins on. A statement ends at a `;`
    outside strings, comments and the body of a CREATE TRIGGER; what follows the last `;`
    is a statement too when it holds more than spaces and comments."""
    out = []
    for start, end in _statement_spans(text):
        sig = significant(tokens(text[start:end]))
        if not sig or all(t.text == ";" for t in sig):
            continue
        out.append((text[start:end].strip(), text.count("\n", 0, start + sig[0].start) + 1))
    return out


def is_complete(text: str) -> bool:
    """Whether `text` ends with a whole statement (as sqlite3_complete says): its last
    significant token is a `;` that ends a statement."""
    for start, end in reversed(_statement_spans(text)):
        sig = significant(tokens(text[start:end]))
        if sig:
            return sig[-1].text == ";" and _ends(sig)
    return False


def _ends(sig: list[Token]) -> bool:
    """Whether the `;` at the end of these tokens ends their statement."""
    if not _is_trigger(sig):
        return True
    # a trigger ends with END; right after a statement of its body
    return len(sig) >= 3 and sig[-2].upper == "END" and sig[-3].text == ";"


def _is_trigger(sig: list[Token]) -> bool:
    words = [t.upper for t in sig[:4]]
    return len(words) >= 2 and words[0] == "CREATE" and ("TRIGGER" in words[1:3] or (words[1] in ("TEMP", "TEMPORARY") and "TRIGGER" in words[2:4]))


def _statement_spans(text: str) -> list[tuple[int, int]]:
    spans = []
    start = 0
    sig: list[Token] = []
    for t in tokens(text):
        if t.kind in ("space", "comment"):
            continue
        sig.append(t)
        if t.text == ";" and _ends(sig):
            spans.append((start, t.end))
            start = t.end
            sig = []
    if start < len(text):
        spans.append((start, len(text)))
    return spans


# ---- CREATE TABLE ----

_COLUMN_STARTS = {"CONSTRAINT", "PRIMARY", "NOT", "NULL", "UNIQUE", "CHECK", "DEFAULT", "COLLATE", "REFERENCES", "GENERATED", "AS"}
_TABLE_STARTS = {"CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"}


@dataclass
class Clause:
    """One constraint of a column or a table, as written."""

    kind: str  # primary key, not null, unique, check, default, collate, references, generated, foreign key
    text: str  # the whole clause, CONSTRAINT name included
    inner: str = ""  # CHECK's or GENERATED's expression, DEFAULT's value, COLLATE's name
    name: Optional[str] = None  # of CONSTRAINT name
    on_conflict: Optional[str] = None
    stored: bool = False  # a generated column: STORED (else VIRTUAL)
    autoincrement: bool = False
    columns: list = field(default_factory=list)  # of a table's PRIMARY KEY (...) or UNIQUE (...)


@dataclass
class ColumnText:
    name: str
    type: str
    clauses: list[Clause] = field(default_factory=list)

    def clause(self, kind: str) -> Optional[Clause]:
        return next((c for c in self.clauses if c.kind == kind), None)


@dataclass
class TableText:
    name: str
    columns: list[ColumnText]
    constraints: list[Clause]
    without_rowid: bool = False
    strict: bool = False

    def column(self, name: str) -> Optional[ColumnText]:
        return next((c for c in self.columns if same_name(c.name, name)), None)


def parse_create_table(sql: str) -> Optional[TableText]:
    """The columns and constraints of a `CREATE TABLE name (...)` statement, or None for
    anything else (CREATE TABLE ... AS SELECT is never in sqlite_master)."""
    sig = significant(tokens(sql))
    words = [t.upper for t in sig]
    try:
        i = words.index("TABLE")
    except ValueError:
        return None
    i += 1
    if words[i : i + 3] == ["IF", "NOT", "EXISTS"]:
        i += 3
    name, i = _qualified_name(sig, i)
    if i >= len(sig) or sig[i].text != "(":
        return None
    close = _matching(sig, i)
    parts = _split_commas(sig, i + 1, close)
    columns, constraints = [], []
    for part in parts:
        if not part:
            continue
        if part[0].upper in _TABLE_STARTS:
            constraints.extend(_clauses(sql, part, table=True))
        else:
            columns.append(_column(sql, part))
    options = {t.upper for t in sig[close + 1 :]}
    return TableText(name, columns, constraints, without_rowid="ROWID" in options and "WITHOUT" in options, strict="STRICT" in options)


def _qualified_name(sig: list[Token], i: int) -> tuple[str, int]:
    name = unquote(sig[i].text)
    i += 1
    if i + 1 < len(sig) and sig[i].text == ".":
        name = unquote(sig[i + 1].text)
        i += 2
    return name, i


def _matching(sig: list[Token], i: int) -> int:
    depth = 0
    for j in range(i, len(sig)):
        if sig[j].text == "(":
            depth += 1
        elif sig[j].text == ")":
            depth -= 1
            if depth == 0:
                return j
    return len(sig)


def _split_commas(sig: list[Token], start: int, end: int) -> list[list[Token]]:
    parts: list[list[Token]] = [[]]
    depth = 0
    for t in sig[start:end]:
        if t.text == "(":
            depth += 1
        elif t.text == ")":
            depth -= 1
        if t.text == "," and depth == 0:
            parts.append([])
        else:
            parts[-1].append(t)
    return parts


def _column(sql: str, part: list[Token]) -> ColumnText:
    name = unquote(part[0].text)
    i = 1
    while i < len(part) and part[i].upper not in _COLUMN_STARTS:
        i = _matching(part, i) + 1 if part[i].text == "(" else i + 1
    type_text = sql[part[1].start : part[i - 1].end] if i > 1 else ""
    return ColumnText(name, type_text, _clauses(sql, part[i:], table=False))


def _clauses(sql: str, part: list[Token], table: bool) -> list[Clause]:
    """The constraints in `part`, each with the text it was written with."""
    out: list[Clause] = []
    i = 0
    name = None
    name_start = None
    while i < len(part):
        t = part[i]
        start = name_start if name_start is not None else t.start
        w = t.upper
        if w == "CONSTRAINT" and i + 1 < len(part):
            name, name_start = unquote(part[i + 1].text), t.start
            i += 2
            continue
        clause = Clause(kind="", text="", name=name)
        if w == "PRIMARY":
            clause.kind = "primary key"
            i += 2
            if table and i < len(part) and part[i].text == "(":
                clause.columns = _names(part, i)
                i = _matching(part, i) + 1
            while i < len(part) and part[i].upper in ("ASC", "DESC"):
                i += 1
            i = _conflict(part, i, clause)
            if i < len(part) and part[i].upper == "AUTOINCREMENT":
                clause.autoincrement = True
                i += 1
        elif w == "NOT" and i + 1 < len(part) and part[i + 1].upper == "NULL":
            clause.kind = "not null"
            i = _conflict(part, i + 2, clause)
        elif w == "NULL":
            clause.kind = "null"
            i = _conflict(part, i + 1, clause)
        elif w == "UNIQUE":
            clause.kind = "unique"
            i += 1
            if table and i < len(part) and part[i].text == "(":
                clause.columns = _names(part, i)
                i = _matching(part, i) + 1
            i = _conflict(part, i, clause)
        elif w == "CHECK":
            clause.kind = "check"
            close = _matching(part, i + 1)
            clause.inner = sql[part[i + 1].end : part[close].start].strip()
            i = close + 1
        elif w == "DEFAULT":
            clause.kind = "default"
            j = i + 1
            if j < len(part) and part[j].text == "(":
                j = _matching(part, j) + 1
            else:
                while j < len(part) and part[j].text in ("+", "-"):
                    j += 1
                j += 1
            clause.inner = sql[part[i + 1].start : part[j - 1].end] if j - 1 < len(part) else ""
            i = j
        elif w == "COLLATE":
            clause.kind = "collate"
            clause.inner = unquote(part[i + 1].text) if i + 1 < len(part) else ""
            i += 2
        elif w in ("REFERENCES", "FOREIGN"):
            clause.kind = "references" if w == "REFERENCES" else "foreign key"
            i = _reference_end(part, i)
        elif w in ("GENERATED", "AS"):
            clause.kind = "generated"
            j = i
            while j < len(part) and part[j].text != "(":
                j += 1
            close = _matching(part, j)
            clause.inner = sql[part[j].end : part[close].start].strip() if close < len(part) else ""
            i = close + 1
            if i < len(part) and part[i].upper in ("STORED", "VIRTUAL"):
                clause.stored = part[i].upper == "STORED"
                i += 1
        else:
            # something this parser does not know: keep it whole, as written
            clause.kind = "other"
            i += 1
        end = part[min(i, len(part)) - 1].end
        clause.text = sql[start:end]
        out.append(clause)
        name = None
        name_start = None
    return out


def _names(part: list[Token], i: int) -> list:
    """The column names of a list in parentheses at `i` (each the first token of its item)."""
    return [unquote(item[0].text) for item in _split_commas(part, i + 1, _matching(part, i)) if item]


def _conflict(part: list[Token], i: int, clause: Clause) -> int:
    if i + 1 < len(part) and part[i].upper == "ON" and part[i + 1].upper == "CONFLICT":
        clause.on_conflict = part[i + 2].upper if i + 2 < len(part) else ""
        return i + 3
    return i


def _reference_end(part: list[Token], i: int) -> int:
    """The end of a REFERENCES (or FOREIGN KEY ... REFERENCES) clause with its actions."""
    if part[i].upper == "FOREIGN":
        i += 2  # FOREIGN KEY
        if i < len(part) and part[i].text == "(":
            i = _matching(part, i) + 1
    i += 2  # REFERENCES table
    if i < len(part) and part[i].text == ".":
        i += 2
    if i < len(part) and part[i].text == "(":
        i = _matching(part, i) + 1
    while i < len(part):
        w = part[i].upper
        if w == "ON" and i + 1 < len(part) and part[i + 1].upper in ("DELETE", "UPDATE"):
            i += 2
            if i < len(part) and part[i].upper in ("SET", "NO"):
                i += 2
            else:
                i += 1
        elif w == "MATCH":
            i += 2
        elif w == "NOT" and i + 1 < len(part) and part[i + 1].upper == "DEFERRABLE":
            i += 2
        elif w == "DEFERRABLE":
            i += 1
        elif w == "INITIALLY":
            i += 2
        else:
            break
    return i


# ---- CREATE VIRTUAL TABLE ----


def parse_virtual_table(sql: str) -> Optional[tuple[str, list[str]]]:
    """The module of a CREATE VIRTUAL TABLE and its arguments as written, or None."""
    sig = significant(tokens(sql))
    words = [t.upper for t in sig]
    if "USING" not in words:
        return None
    i = words.index("USING")
    module = sig[i + 1].text.lower() if i + 1 < len(sig) else ""
    args: list[str] = []
    if i + 2 < len(sig) and sig[i + 2].text == "(":
        close = _matching(sig, i + 2)
        for part in _split_commas(sig, i + 3, close):
            if part:
                args.append(sql[part[0].start : part[-1].end].strip())
    return module, args


def virtual_options(args: list[str]) -> tuple[list[str], dict[str, str]]:
    """Arguments of an FTS table split into its columns and its options (key=value)."""
    columns, options = [], {}
    for a in args:
        sig = significant(tokens(a))
        if len(sig) >= 2 and sig[1].text == "=":
            options[sig[0].text.lower()] = unquote(a[sig[2].start :].strip()) if len(sig) > 2 else ""
        elif sig:
            columns.append(unquote(sig[0].text))
    return columns, options


# ---- values as SQL ----


def literal(value: Any) -> str:
    """A value as a Qsql literal that gives the same value back."""
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "TRUE" if value else "FALSE"
    if isinstance(value, int):
        # the smallest integer has no literal of its own: its digits read as a REAL
        return "(-9223372036854775807 - 1)" if value == -(2**63) else str(value)
    if isinstance(value, float):
        if math.isinf(value):
            return "1e999" if value > 0 else "-1e999"
        if math.isnan(value):
            return "NULL"
        text = repr(value)
        return text if any(c in text for c in ".en") else text + ".0"
    if isinstance(value, str):
        return "'" + value.replace("'", "''") + "'"
    if isinstance(value, (bytes, bytearray, memoryview)):
        return "x'" + bytes(value).hex() + "'"
    if isinstance(value, (list, tuple)) and all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in value):
        return "[" + ", ".join(repr(float(v)) for v in value) + "]"
    import json

    return "'" + json.dumps(value, ensure_ascii=False, separators=(",", ":")).replace("'", "''") + "'"


def width(text: str) -> int:
    """Columns `text` takes in a terminal: two for a wide (East Asian) character, none for a
    combining one."""
    import unicodedata

    w = 0
    for ch in text:
        if unicodedata.combining(ch) or ch in "​‍️":
            continue
        w += 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
    return w


def pad(text: str, columns: int, right: bool = False) -> str:
    """`text` with spaces up to `columns` terminal columns."""
    gap = " " * (columns - width(text))
    return gap + text if right else text + gap


def words_of(sql: str) -> Iterator[str]:
    """The upper-case words of `sql`, outside strings and comments."""
    for t in tokens(sql):
        if t.kind == "word":
            yield t.text.upper()
