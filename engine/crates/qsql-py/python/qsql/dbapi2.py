"""Python's sqlite3 interface over Qsql.

    from qsql import dbapi2 as sqlite3

A program written for the standard library's `sqlite3` module runs on Qsql with that one line
changed: `connect()`, `Connection`, `Cursor`, `Row`, the exceptions, adapters and converters,
and transactions as sqlite3 opens them (an INSERT, UPDATE, DELETE or REPLACE begins one,
`commit()` ends it, closing without a commit takes it back). A transaction belongs to its
connection, as in SQLite, whatever thread uses it.

What differs from sqlite3, and why, is in docs/sqlite3.md: the file is Qsql's (SQLite files
are not read), one process has a file open at a time, a few sqlite3 methods cannot be offered.
"""

from __future__ import annotations

import collections.abc as _abc
import contextlib as _contextlib
import datetime as _datetime
import functools as _functools
import itertools as _itertools
import math as _math
import operator as _operator
import os as _os
import re as _re
import sys as _sys
import threading as _threading
import time as _time
import urllib.parse as _urlparse
import warnings as _warnings

from . import _errors
from . import _Shared, _budget, _open, _open_lock, MEMORY as _MEMORY
from ._errors import (
    DatabaseError,
    DataError,
    Error,
    IntegrityError,
    InterfaceError,
    InternalError,
    NotSupportedError,
    OperationalError,
    ProgrammingError,
    Warning,
)
from ._native import Database as _Database, Session as _Session, parameters as _parameters, writes as _writes

# ---- what the module says about itself (PEP 249, and sqlite3's own names) ----

apilevel = "2.0"
paramstyle = "qmark"
# connections and cursors may be shared between threads (with check_same_thread=False)
threadsafety = 3
# The version of SQLite whose SQL Qsql is compared with. Libraries look at it to decide what
# they may send (SQLAlchemy: RETURNING from 3.35); there is no SQLite library here.
sqlite_version = "3.55.0"
sqlite_version_info = (3, 55, 0)
PARSE_DECLTYPES = 1
PARSE_COLNAMES = 2
LEGACY_TRANSACTION_CONTROL = -1
# sqlite3's authorizer answers, for code that names them
SQLITE_OK = 0
SQLITE_DENY = 1
SQLITE_IGNORE = 2

Date = _datetime.date
Time = _datetime.time
Timestamp = _datetime.datetime
Binary = memoryview


def DateFromTicks(ticks):  # noqa: N802 - PEP 249's name
    return Date(*_time.localtime(ticks)[:3])


def TimeFromTicks(ticks):  # noqa: N802
    return Time(*_time.localtime(ticks)[3:6])


def TimestampFromTicks(ticks):  # noqa: N802
    return Timestamp(*_time.localtime(ticks)[:6])


# ---- adapters and converters ----


class PrepareProtocol:
    """The protocol adapters are registered for, as in sqlite3."""

    def __init__(self, *args, **kwargs):
        raise TypeError("cannot create 'PrepareProtocol' instances")


# (type, protocol) -> adapter, and NAME -> converter, as sqlite3 keeps them
adapters: dict = {}
converters: dict = {}
_PLAIN = frozenset((int, float, str, bytes, type(None)))
# (create_collation's parameter is named `callable`, as sqlite3's is)
_callable = callable
# set once an adapter is registered for one of the plain types: they are adapted from then on
_plain_adapted = False
_tracebacks = False


def register_adapter(type, adapter, /):  # noqa: A002 - sqlite3's parameter name
    """Bind values of `type` as what `adapter(value)` returns."""
    global _plain_adapted
    if type in _PLAIN:
        _plain_adapted = True
    adapters[(type, PrepareProtocol)] = adapter


def register_converter(typename, converter, /):
    """Give the values of columns named `name [typename]` (with PARSE_COLNAMES) to
    `converter(bytes)`. The name is matched in any case."""
    converters[typename.upper()] = converter


_MISSING = object()


def adapt(obj, proto=PrepareProtocol, alt=_MISSING, /):
    """What `obj` is bound as: its registered adapter's answer, or its `__conform__`'s."""
    adapter = adapters.get((type(obj), proto))
    if adapter is not None:
        return adapter(obj)
    adapt_ = getattr(proto, "__adapt__", None)
    if adapt_ is not None:
        out = adapt_(obj)
        if out is not None:
            return out
    conform = getattr(obj, "__conform__", None)
    if conform is not None:
        out = conform(proto)
        if out is not None:
            return out
    if alt is not _MISSING:
        return alt
    raise ProgrammingError("can't adapt")


def enable_callback_tracebacks(flag, /):
    """Print the tracebacks of exceptions raised in functions the database calls back."""
    global _tracebacks
    _tracebacks = bool(flag)


def _reported(f, *args):
    """f(*args), its exception printed first when tracebacks are on."""
    try:
        return f(*args)
    except BaseException:
        if _tracebacks:
            _sys.excepthook(*_sys.exc_info())
        raise


def _result(out):
    """What a function a program gave returns, as sqlite3 takes it: None, int, float, str, or
    the bytes of a buffer."""
    if out is None or type(out) in _PLAIN:
        return out
    if isinstance(out, (int, float, str)):
        return (int if isinstance(out, int) else float if isinstance(out, float) else str)(out)
    return bytes(memoryview(out))


class _Group:
    """The instance of an aggregate's class for one group, as the engine calls it: a method
    the class has not got is not there (sqlite3's "method not defined"), results come as a
    function's do, and failures are printed when tracebacks are on."""

    __slots__ = ("_instance",)

    def __init__(self, cls):
        self._instance = _reported(cls)

    def __getattr__(self, name):
        method = getattr(self._instance, name)
        if name in ("value", "finalize"):
            return lambda: _result(_reported(method))
        return lambda *args: _reported(method, *args)


def _register_defaults():
    # the adapters and converters sqlite3 registers, deprecated as there since Python 3.12
    msg = "The default {what} is deprecated as of Python 3.12; see the sqlite3 documentation for suggested replacement recipes"

    def adapt_date(val):
        _warnings.warn(msg.format(what="date adapter"), DeprecationWarning, stacklevel=2)
        return val.isoformat()

    def adapt_datetime(val):
        _warnings.warn(msg.format(what="datetime adapter"), DeprecationWarning, stacklevel=2)
        return val.isoformat(" ")

    def convert_date(val):
        _warnings.warn(msg.format(what="date converter"), DeprecationWarning, stacklevel=2)
        return _datetime.date(*map(int, val.split(b"-")))

    def convert_timestamp(val):
        _warnings.warn(msg.format(what="timestamp converter"), DeprecationWarning, stacklevel=2)
        datepart, timepart = val.split(b" ")
        year, month, day = map(int, datepart.split(b"-"))
        timepart_full = timepart.split(b".")
        hours, minutes, seconds = map(int, timepart_full[0].split(b":"))
        microseconds = int("{:0<6.6}".format(timepart_full[1].decode())) if len(timepart_full) == 2 else 0
        return _datetime.datetime(year, month, day, hours, minutes, seconds, microseconds)

    adapters[(_datetime.date, PrepareProtocol)] = adapt_date
    adapters[(_datetime.datetime, PrepareProtocol)] = adapt_datetime
    converters["DATE"] = convert_date
    converters["TIMESTAMP"] = convert_timestamp


_register_defaults()


def _bind_value(v, where):
    """One parameter as the engine takes it, adapted as sqlite3 adapts it."""
    v = adapt(v, PrepareProtocol, v)
    t = type(v)
    if t in _PLAIN:
        return v
    if isinstance(v, int):
        return int(v)  # bool and int subclasses, as sqlite3 binds them
    if isinstance(v, float):
        return float(v)
    if isinstance(v, str):
        return str(v)
    if isinstance(v, (list, tuple)):
        return v  # a vector, which SQLite has not got
    try:
        return bytes(memoryview(v))  # bytearray, memoryview and other buffers: a BLOB
    except TypeError:
        pass
    raise ProgrammingError(f"Error binding parameter {where}: type '{t.__name__}' is not supported")


# ---- the text of a statement ----

# what a SQL text consists of, as far as this module needs to know
_TOKEN = _re.compile(
    r"""(?P<s>'(?:[^']|'')*'?)
      | (?P<q>"(?:[^"]|"")*"?|`[^`]*`?|\[[^\]]*\]?)
      | (?P<c>--[^\n]*|/\*.*?(?:\*/|\Z))
      | (?P<w>[A-Za-z_][A-Za-z0-9_$]*)
      | (?P<p>\?\d*|\$\d+|[:@$][A-Za-z_][A-Za-z0-9_]*)
      | (?P<x>;)
      | (?P<sp>\s+)
      | (?P<o>::|.)""",
    _re.S | _re.X,
)
_DML = frozenset(("INSERT", "UPDATE", "DELETE", "REPLACE"))
# statements that return no rows in SQLite; Qsql answers some of them with a row (`ok`, the
# number of a commit, the bytes VACUUM freed), which sqlite3's cursor does not show
_ROWLESS = frozenset(
    ("CREATE", "DROP", "ALTER", "BEGIN", "COMMIT", "END", "ROLLBACK", "SAVEPOINT", "RELEASE", "VACUUM", "CHECKPOINT", "ANALYZE", "REINDEX", "ATTACH", "DETACH", "PUT", "GRANT", "REVOKE", "SET", "REFRESH")
    + tuple(_DML)
)
_QUERIES = frozenset(("SELECT", "VALUES", "EXPLAIN", "WHY"))


def _terminated(token: str) -> bool:
    """Whether a string or quoted name token has its closing quote."""
    if len(token) < 2:
        return False
    open_, close = token[0], {"[": "]"}.get(token[0], token[0])
    if token[-1] != close:
        return False
    return open_ in "`[" or close not in token[1:-1].replace(close * 2, "")


class _Text:
    """What this module needs to know of a SQL text: its first word, whether it holds more
    than one statement, and whether it ends a statement (sqlite3's complete_statement).

    `dml` is sqlite3's own test (Python 3.12): the first word, after spaces and comments, is
    INSERT, UPDATE, DELETE or REPLACE. Such a statement begins a transaction and has a
    rowcount; one that begins with WITH does neither, in sqlite3 and here.
    """

    __slots__ = ("kind", "one", "complete", "empty", "dml")

    def __init__(self, sql: str):
        self.kind = ""
        words = 0
        trigger = None  # in CREATE TRIGGER: BEGIN ... END nest (CASE too), and hold semicolons
        depth = 0
        ended = False  # a statement has ended at a top-level semicolon
        more = False  # something follows it
        last = None  # the last token that is not space or a comment
        unterminated = False
        for m in _TOKEN.finditer(sql):
            kind = m.lastgroup
            if kind in ("sp", "c"):
                # (a comment that the text ends in the middle of: one that has no */, and
                # since SQLite 3.54 one from -- that no end of line closes)
                if kind == "c" and (not m.group().endswith("*/") if m.group().startswith("/*") else m.end() == len(sql)):
                    unterminated = True
                continue
            if ended:
                more = True
            last = kind
            if kind in ("s", "q"):
                unterminated = unterminated or not _terminated(m.group())
            elif kind == "w":
                word = m.group().upper()
                words += 1
                if words == 1:
                    self.kind = word
                if trigger is None and words <= 3:
                    trigger = word == "TRIGGER" and self.kind == "CREATE" or None
                if trigger:
                    if word in ("BEGIN", "CASE"):
                        depth += 1
                    elif word == "END":
                        depth -= 1
            elif kind == "x" and depth <= 0 and words:
                ended = True
        self.one = not more
        self.empty = words == 0
        self.dml = self.kind in _DML
        self.complete = last == "x" and depth <= 0 and not unterminated


_texts: dict = {}


def _text(sql: str) -> _Text:
    t = _texts.get(sql)
    if t is None:
        t = _Text(sql)
        if len(_texts) >= 512:
            _texts.clear()
        _texts[sql] = t
    return t


_params_of: dict = {}


def _params(sql: str):
    """(names, count) of the parameters of `sql` (see `qsql._native.parameters`)."""
    p = _params_of.get(sql)
    if p is None:
        try:
            p = _parameters(sql)
        except _errors.Error as e:
            raise _sqlite_error(e) from None
        if len(_params_of) >= 512:
            _params_of.clear()
        _params_of[sql] = p
    return p


_writing: dict = {}


def _writes_(sql: str) -> bool:
    w = _writing.get(sql)
    if w is None:
        try:
            w = _writes(sql)
        except _errors.Error as e:
            raise _sqlite_error(e) from None
        if len(_writing) >= 512:
            _writing.clear()
        _writing[sql] = w
    return w


def complete_statement(statement):
    """Whether `statement` ends with a complete SQL statement (a semicolon outside strings,
    comments and the body of a trigger, and no comment left open after it), as sqlite3's
    with SQLite 3.55: `select 1; -- x` is complete once its line has ended."""
    if not isinstance(statement, str):
        raise TypeError(f"complete_statement() argument 'statement' must be str, not {type(statement).__name__}")
    return _Text(statement).complete


def _bind(sql: str, parameters):
    """The values of `parameters` in the order the statement takes them."""
    names, count = _params(sql)
    if isinstance(parameters, dict):
        if count and len(names) != count:
            raise ProgrammingError("Binding 1 has no name, but you supplied a dictionary (which has only names).")
        values = []
        for name in names:
            try:
                v = parameters[name]
            except KeyError:
                raise ProgrammingError(f"You did not supply a value for binding parameter :{name}.") from None
            values.append(_bind_value(v, f":{name}"))
        return values
    if isinstance(parameters, (tuple, list)) or (not isinstance(parameters, _abc.Mapping) and hasattr(type(parameters), "__getitem__") and hasattr(type(parameters), "__len__")):
        if len(parameters) != count:
            raise ProgrammingError(f"Incorrect number of bindings supplied. The current statement uses {count}, and there are {len(parameters)} supplied.")
        if names and count:
            # a warning in Python 3.12 and 3.13, an error from 3.14 on, as in sqlite3
            message = f"Binding 1 (':{names[0]}') is a named parameter, but you supplied a sequence which requires nameless (qmark) placeholders."
            if _sys.version_info >= (3, 14):
                raise ProgrammingError(message)
            if _sys.version_info >= (3, 12):
                _warnings.warn(message + " Starting with Python 3.14 an sqlite3.ProgrammingError will be raised.", DeprecationWarning, stacklevel=4)
        if _plain_adapted:
            return [_bind_value(v, i) for i, v in enumerate(parameters, 1)]
        if all(type(v) in _PLAIN for v in parameters):
            return list(parameters)
        return [v if type(v) in _PLAIN else _bind_value(v, i) for i, v in enumerate(parameters, 1)]
    raise ProgrammingError("parameters are of unsupported type")


def _literal(v, traced: bool = False) -> str:
    """A value as a SQL literal, as SQLite's quote() writes it for `iterdump`, or (`traced`)
    as SQLite writes a parameter into the text a trace callback gets."""
    if v is None:
        return "NULL"
    if isinstance(v, (bool, int)):
        return str(int(v))
    if isinstance(v, float):
        if _math.isnan(v):
            return "NULL"
        if _math.isinf(v):
            return "1e999" if v > 0 else "-1e999"
        if not traced:
            return repr(v)
        # SQLite's "%!.15g": fifteen digits, and a point always
        text = "%.15g" % v
        if "." not in text and "n" not in text:
            mantissa, e, exponent = text.partition("e")
            text = mantissa + ".0" + e + exponent
        return text
    if isinstance(v, str):
        return "'" + v.replace("'", "''") + "'"
    if isinstance(v, (bytes, bytearray, memoryview)):
        return ("x'" + bytes(v).hex() if traced else "X'" + bytes(v).hex().upper()) + "'"
    if isinstance(v, (list, tuple)):
        return "[" + ", ".join(repr(float(x)) for x in v) + "]"
    return "'" + str(v).replace("'", "''") + "'"


def _expanded(sql: str, values: list) -> str:
    """The statement with its parameters written in, as sqlite3 hands it to a trace callback."""
    if not values:
        return sql
    names, _ = _params(sql)
    out, at, n = [], 0, 0
    for m in _TOKEN.finditer(sql):
        if m.lastgroup != "p":
            continue
        token = m.group()
        if token[0] in ":@$" and not token[1:].isdigit():
            i = names.index(token[1:]) if token[1:] in names else None
        elif len(token) > 1:
            i = int(token[1:]) - 1
        else:
            i, n = n, n + 1
        if i is not None and 0 <= i < len(values):
            out.append(sql[at : m.start()])
            out.append(_literal(values[i], traced=True))
            at = m.end()
    out.append(sql[at:])
    return "".join(out)


# ---- errors ----


_CONSTRAINTS = (
    ("NOT NULL constraint failed", (1299, "SQLITE_CONSTRAINT_NOTNULL")),
    ("CHECK constraint failed", (275, "SQLITE_CONSTRAINT_CHECK")),
    ("FOREIGN KEY constraint failed", (787, "SQLITE_CONSTRAINT_FOREIGNKEY")),
    ("cannot store ", (3091, "SQLITE_CONSTRAINT_DATATYPE")),
)


def _constraint(message: str, con) -> tuple:
    """The code sqlite3 gives a violated constraint, from its message (the engine words them
    as SQLite does). Whether the columns of a UNIQUE failure are the table's primary key is
    asked of `con`, where there is one. What a trigger's RAISE says is its own, and gets the
    code of constraints in general."""
    for words, code in _CONSTRAINTS:
        if message.startswith(words):
            return code
    unique = "UNIQUE constraint failed: "
    if not message.startswith(unique):
        return 19, "SQLITE_CONSTRAINT"
    columns = [c.rpartition(".") for c in message[len(unique) :].split(", ")]
    table = columns[0][0]
    if table and con is not None and all(c[0] == table for c in columns):
        try:
            key = [r[0] for r in con._db.run("SELECT name FROM pragma_table_info(?) WHERE pk > 0 ORDER BY pk", [table], con._session)[-1][1]]
        except _errors.Error:
            key = None
        names = [c[2] for c in columns]
        if key == names:
            return 1555, "SQLITE_CONSTRAINT_PRIMARYKEY"
        if key == [] and names == ["rowid"]:
            return 2579, "SQLITE_CONSTRAINT_ROWID"
    return 2067, "SQLITE_CONSTRAINT_UNIQUE"


def _sqlite_error(e: _errors.Error, kind: str = "", con=None) -> BaseException:
    """An exception of the engine as the class sqlite3 raises in that case, with its words
    where a program might look for them ("database is locked"). `kind` is the first word of
    the statement that failed, `con` the connection it ran on."""
    message = str(e)
    for prefix in ("invalid input: ", "sql: "):
        if message.startswith(prefix):
            message = message[len(prefix) :]
    if isinstance(e, (IntegrityError, ProgrammingError, NotSupportedError, DataError, InternalError, InterfaceError)):
        out, code = e, _constraint(message, con) if isinstance(e, IntegrityError) else None
    elif isinstance(e, _errors.BusyError):
        out, code = OperationalError(f"database is locked ({message})"), (5, "SQLITE_BUSY")
    elif isinstance(e, _errors.TransactionError):
        if "already active" in message:
            message = "cannot start a transaction within a transaction"
        else:
            message = f"cannot {'rollback' if kind == 'ROLLBACK' else 'commit'} - no transaction is active"
        out, code = OperationalError(message), (1, "SQLITE_ERROR")
    elif isinstance(e, _errors.CorruptError):
        out, code = DatabaseError(f"database disk image is malformed ({message})"), (11, "SQLITE_CORRUPT")
    elif isinstance(e, _errors.StorageError):
        out, code = OperationalError(f"disk I/O error ({message})"), (10, "SQLITE_IOERR")
    elif message.startswith("not a qsql"):
        out, code = DatabaseError(f"file is not a database ({message})"), (26, "SQLITE_NOTADB")
    elif message.startswith("attempt to write a readonly database"):
        out, code = OperationalError(message), (8, "SQLITE_READONLY")
    else:
        out, code = OperationalError(message), (1, "SQLITE_ERROR")
    if code is not None and not hasattr(out, "sqlite_errorcode"):
        out.sqlite_errorcode, out.sqlite_errorname = code
    return out


def _readonly() -> OperationalError:
    out = OperationalError("attempt to write a readonly database")
    out.sqlite_errorcode, out.sqlite_errorname = 8, "SQLITE_READONLY"
    return out


# ---- rows ----

_ASCII_LOWER = str.maketrans("ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz")


def _fold(name: str) -> str:
    """A column name as rows match it: ASCII letters in any case, as sqlite3 compares."""
    return name.lower() if name.isascii() else name.translate(_ASCII_LOWER)


class Row:
    """A row that is also read by column name, as sqlite3.Row: `row["name"]` (in any case),
    `row[0]`, `keys()`, `len()`, `==`, `hash()`, `dict(row)`. Make it the connection's or a
    cursor's `row_factory`."""

    __slots__ = ("_names", "_index", "_values")

    def __init__(self, cursor, data, /):
        if not isinstance(cursor, Cursor):
            raise TypeError(f"Row() argument 1 must be qsql.dbapi2.Cursor, not {type(cursor).__name__}")
        if not isinstance(data, tuple):
            raise TypeError(f"Row() argument 2 must be tuple, not {type(data).__name__}")
        index = cursor._index
        if index is None:
            # made once per statement, by the first row that needs it
            index = cursor._index = {}
            for i, name in enumerate(cursor._names):
                index.setdefault(_fold(name), i)
        self._names = cursor._names
        self._index = index
        self._values = data

    def keys(self) -> list:
        return list(self._names)

    def __getitem__(self, key):
        if isinstance(key, str):
            i = self._index.get(_fold(key))
            if i is None:
                raise IndexError("No item with that key")
            return self._values[i]
        return self._values[key]

    def __len__(self) -> int:
        return len(self._values)

    def __iter__(self):
        return iter(self._values)

    def __eq__(self, other):
        if not isinstance(other, Row):
            return NotImplemented
        return self._names == other._names and self._values == other._values

    def __ne__(self, other):
        if not isinstance(other, Row):
            return NotImplemented
        return not self == other

    def __hash__(self):
        return hash(self._names) ^ hash(self._values)


_abc.Sequence.register(Row)


class Blob:
    """sqlite3's incremental BLOB I/O; Qsql has none (`Connection.blobopen` says so)."""

    def __init__(self, *args, **kwargs):
        raise TypeError("cannot create 'Blob' instances")


# ---- cursors ----


def _as_bytes(v) -> bytes:
    """A value as the bytes a converter is given (sqlite3 gives it the value's text)."""
    if isinstance(v, bytes):
        return v
    if isinstance(v, str):
        return v.encode()
    return str(v).encode()


class Cursor:
    """A cursor of a `Connection`, as sqlite3's: `execute()` and the fetch methods,
    `description`, `rowcount`, `lastrowid`, `arraysize`, `row_factory`, iteration.

    A query's rows are all read when it runs (SQLite reads them as they are fetched), so
    a cursor holds them in memory until they are fetched.
    """

    def __init__(self, connection, /):
        if not isinstance(connection, Connection):
            raise TypeError(f"Cursor() argument 1 must be qsql.dbapi2.Connection, not {type(connection).__name__}")
        self._connection = connection
        self._arraysize = 1
        self.row_factory = connection.row_factory
        self._rows: list = []
        self._at = 0
        self._description = None
        self._rowcount = -1
        self._lastrowid = None
        self._closed = False
        self._names: tuple = ()
        # column name (see `_fold`) -> its first position, for Row; made when a Row needs it
        self._index = None
        self._convert = None

    # ---- what the last statement did ----

    @property
    def connection(self):
        return self._connection

    @property
    def description(self):
        return self._description

    @property
    def rowcount(self) -> int:
        return self._rowcount

    @property
    def lastrowid(self):
        return self._lastrowid

    def _check(self) -> "Connection":
        con = self._connection
        con._check()
        if self._closed:
            raise ProgrammingError("Cannot operate on a closed cursor.")
        return con

    # ---- running statements ----

    def execute(self, sql, parameters=(), /):
        con = self._check()
        if not isinstance(sql, str):
            raise TypeError(f"execute() argument 1 must be str, not {type(sql).__name__}")
        text = _text(sql)
        if not text.one:
            raise ProgrammingError("You can only execute one statement at a time.")
        values = _bind(sql, parameters)
        with con._lock:
            with con._before(sql, text):
                results = con._run(sql, values, text.kind)
        self._take(results[-1] if results else None, text)
        self._lastrowid = con._session.last_insert_rowid
        return self

    def executemany(self, sql, seq_of_parameters, /):
        con = self._check()
        if not isinstance(sql, str):
            raise TypeError(f"executemany() argument 1 must be str, not {type(sql).__name__}")
        text = _text(sql)
        if not text.one:
            raise ProgrammingError("You can only execute one statement at a time.")
        if text.kind in _QUERIES:
            raise ProgrammingError("executemany() can only execute DML statements.")
        rows = iter(seq_of_parameters)
        self._reset()
        # the rows all of them changed, for what sqlite3 takes for DML (see `_Text`)
        changed = 0 if text.dml else -1
        with con._lock:
            if text.dml and not con._read_only:
                # (also for no row at all)
                with con._before(sql, text):
                    if con._trace is None and not _plain_adapted and "returning" not in sql.lower() and con._db.in_transaction_as(con._owner):
                        self._rowcount = con._run_many(sql, rows, text.kind)
                        return self
            for parameters in rows:
                values = _bind(sql, parameters)
                with con._before(sql, text):
                    results = con._run(sql, values, text.kind)
                if results:
                    columns, _rows, changes = results[-1][:3]
                    # a statement that returns rows of its own (a query, RETURNING)
                    if (columns != ["rows_affected"]) if changes is not None else (text.kind not in _ROWLESS and bool(columns)):
                        raise ProgrammingError("executemany() can only execute DML statements.")
                    if text.dml:
                        changed += changes or 0
        self._rowcount = changed
        return self

    def executescript(self, sql_script, /):
        con = self._check()
        if not isinstance(sql_script, str):
            raise TypeError(f"executescript() argument 1 must be str, not {type(sql_script).__name__}")
        self._reset()
        if con._read_only and _writes_(sql_script):
            raise _readonly()
        with con._lock:
            # a pending transaction is committed first, as sqlite3 does
            if con._autocommit == LEGACY_TRANSACTION_CONTROL and con.in_transaction:
                con.commit()
            con._run(sql_script, [])
        return self

    def _reset(self):
        self._rows, self._at, self._description, self._rowcount = [], 0, None, -1
        self._names, self._index, self._convert = (), None, None

    def _take(self, result, text: _Text):
        """Keep what a statement returned."""
        self._reset()
        if result is None:
            return
        columns, rows, changes, _last, decltypes = result
        if changes is not None:
            self._rowcount = changes if text.dml else -1
            shown = columns != ["rows_affected"]
        else:
            shown = text.kind not in _ROWLESS
        if not shown:
            return
        con = self._connection
        names = columns
        if con._detect_types:
            by_name = con._detect_types & PARSE_COLNAMES
            names, convert = [], []
            for i, name in enumerate(columns):
                found = None
                if by_name and "[" in name:
                    kind = name[name.index("[") + 1 :].split("]", 1)[0]
                    name = name[: name.index("[")].rstrip()
                    found = converters.get(kind.upper())
                if found is None and decltypes and decltypes[i]:
                    # the first word of the declared type, `NUMBER(10)` as `NUMBER`
                    words = _re.split(r"[\s(]", decltypes[i], maxsplit=1)
                    found = converters.get(words[0].upper())
                names.append(name)
                convert.append(found)
            if any(convert):
                self._convert = convert
        self._names = tuple(names)
        self._description = tuple((name, None, None, None, None, None, None) for name in names)
        self._rows = rows

    # ---- fetching ----

    def _made(self, rows: list) -> list:
        """Rows as the connection's converters, text factory and this row factory make them."""
        convert = self._convert
        text_factory = self._connection.text_factory
        factory = self.row_factory
        if convert is None and text_factory is str and factory is None:
            return rows
        out = []
        for row in rows:
            if convert is not None:
                row = tuple(v if c is None or v is None else c(_as_bytes(v)) for v, c in zip(row, convert))
            if text_factory is not str:
                row = tuple(text_factory(v.encode()) if type(v) is str else v for v in row)
            out.append(row if factory is None else factory(self, row))
        return out

    def fetchone(self):
        self._check()
        if self._at >= len(self._rows):
            return None
        row = self._rows[self._at]
        self._at += 1
        return self._made([row])[0]

    @property
    def arraysize(self) -> int:
        return self._arraysize

    @arraysize.setter
    def arraysize(self, n):
        if _sys.version_info >= (3, 13) and n < 0:
            raise ValueError("value must be positive")
        self._arraysize = n

    def fetchmany(self, size=None):
        self._check()
        n = self.arraysize if size is None else size
        # sqlite3 gives every row for a size of 0 or less, and from Python 3.13 none for 0
        # and an error below
        if _sys.version_info >= (3, 13) and n < 0:
            raise ValueError("value must be positive")
        everything = n < 0 or (n == 0 and _sys.version_info < (3, 13))
        rows = self._rows[self._at :] if everything else self._rows[self._at : self._at + n]
        self._at += len(rows)
        return self._made(rows)

    def fetchall(self):
        self._check()
        rows = self._rows[self._at :]
        self._at = len(self._rows)
        return self._made(rows)

    def __iter__(self):
        return self

    def __next__(self):
        row = self.fetchone()
        if row is None:
            raise StopIteration
        return row

    def close(self):
        """No more statements on this cursor; the rows it held are let go. What the last
        statement said of itself stays (`rowcount`, `description`), as with sqlite3:
        SQLAlchemy reads `rowcount` after it has closed the cursor."""
        self._connection._check()
        self._rows, self._at = [], 0
        self._closed = True

    def setinputsizes(self, sizes, /):
        pass

    def setoutputsize(self, size, column=None, /):
        pass


# ---- connections ----

_owners = _itertools.count(1)
_ISOLATION = ("", "DEFERRED", "IMMEDIATE", "EXCLUSIVE")


def _where(database, uri: bool):
    """(file or None, read_only, must_exist, shared memory name) of what `connect` was given."""
    if isinstance(database, bytes):
        database = _os.fsdecode(database)
    elif not isinstance(database, str):
        database = _os.fspath(database)
    if database in (_MEMORY, ""):
        return None, False, False, None
    if not (uri and database.startswith("file:")):
        return database, False, False, None
    parts = _urlparse.urlsplit(database)
    if parts.netloc not in ("", "localhost"):
        raise OperationalError(f"invalid uri authority: {parts.netloc}")
    path = _urlparse.unquote(parts.path)
    if _os.name == "nt" and _re.match(r"^/[A-Za-z]:", path):
        path = path[1:]
    query = dict(_urlparse.parse_qsl(parts.query, keep_blank_values=True))
    mode = query.get("mode", "rwc")
    if mode not in ("ro", "rw", "rwc", "memory"):
        raise OperationalError(f"no such access mode: {mode}")
    if query.get("immutable") in ("1", "true", "yes", "on"):
        mode = "ro"
    if mode == "memory" or path == _MEMORY:
        return None, False, False, (path or None) if query.get("cache") == "shared" else None
    return path, mode == "ro", mode in ("ro", "rw"), None


class _Begun:
    """The transaction that was begun for a statement. sqlite3 reads a statement before it
    begins one: of a statement that cannot be read ("no such table") no transaction stays,
    which would keep the others from writing."""

    def __init__(self, connection: "Connection"):
        self.connection = connection
        self.changes = connection._session.total_changes

    def __enter__(self):
        return self

    def __exit__(self, kind, e, _where):
        con = self.connection
        if getattr(e, "sqlite_errorcode", None) == 1 and con._session.total_changes == self.changes and con._db.in_transaction_as(con._owner):
            with _contextlib.suppress(_errors.Error):
                con._db.rollback_as(con._owner)
        return False


_AS_IT_WAS = _contextlib.nullcontext()


class Connection:
    """A connection to a Qsql database, as sqlite3's.

    database: a file, `":memory:"` (or `""`) for a new database in memory, or with
        `uri=True` a `file:` URI: `mode=ro` (read only), `rw` (the file must exist), `rwc`
        (the default), `memory` (with `cache=shared`, one per name in this process).
    timeout: seconds a write waits for another connection's transaction, and an opening for
        another process that has the file, before "database is locked".
    The keyword arguments after sqlite3's are Qsql's own (see `qsql.connect`):
    `memory_budget`, `analyzer`, `background`, `keep_free_pages`.

    Connections in this process to one file share the open database: its options (memory
    budget, timeout) are those of the first, and so are the functions of `create_function`.
    """

    Warning = Warning
    Error = Error
    InterfaceError = InterfaceError
    DatabaseError = DatabaseError
    DataError = DataError
    OperationalError = OperationalError
    IntegrityError = IntegrityError
    InternalError = InternalError
    ProgrammingError = ProgrammingError
    NotSupportedError = NotSupportedError

    def __init__(
        self,
        database,
        timeout=5.0,
        detect_types=0,
        isolation_level="",
        check_same_thread=True,
        factory=None,
        cached_statements=128,
        uri=False,
        *,
        autocommit=LEGACY_TRANSACTION_CONTROL,
        memory_budget=None,
        analyzer="zh_tw",
        background=True,
        keep_free_pages=False,
    ):
        self._shared = None
        self._db = None
        self._key = None
        self._owner = next(_owners)
        self._thread = _threading.get_ident()
        self._check_same_thread = bool(check_same_thread)
        self._lock = _threading.RLock()
        self._many = None  # what an `executemany` that runs now has gathered
        self._isolation_level = self._isolation(isolation_level)
        if autocommit not in (True, False, LEGACY_TRANSACTION_CONTROL) or type(autocommit) not in (bool, int):
            raise ValueError("autocommit must be True, False, or sqlite3.LEGACY_TRANSACTION_CONTROL")
        self._autocommit = autocommit
        self._detect_types = int(detect_types)
        self._session = _Session(self._owner, False, bool(self._detect_types & PARSE_DECLTYPES))
        self.row_factory = None
        self.text_factory = str
        self._trace = None
        self._read_only = False
        file, read_only, must_exist, shared_name = _where(database, uri)
        options = {"memory_budget": _budget(memory_budget), "background": background, "keep_free_pages": keep_free_pages}
        self._timeout = float(timeout)
        self._open(file, read_only, must_exist, shared_name, options, analyzer)

    def _open(self, file, read_only, must_exist, shared_name, options, analyzer):
        if file is None:
            self._path = _MEMORY
            if shared_name is None:
                self._attach(None, _Shared(self._memory(options, analyzer), options))
                return
            key = ("memory", shared_name)
            with _open_lock:
                shared = _open.get(key)
                if shared is None:
                    shared = _open[key] = _Shared(self._memory(options, analyzer), options)
                self._attach(key, shared)
            return
        path = _os.path.realpath(file)
        self._path = path
        key = _os.path.normcase(path)
        deadline = _time.monotonic() + self._timeout
        while True:
            with _open_lock:
                shared = _open.get(key)
                if shared is not None:
                    if shared.read_only and not read_only:
                        raise _sqlite_error(_errors.BusyError(f"{file} is open read-only in this process"))
                    self._read_only = read_only
                    self._attach(key, shared)
                    return
                try:
                    db = self._file(path, read_only, must_exist, options, analyzer)
                except _errors.BusyError:
                    # another process has the file: wait for it as for a lock
                    if _time.monotonic() >= deadline:
                        raise _sqlite_error(_errors.BusyError(f"{file} is open in another process")) from None
                else:
                    self._read_only = read_only
                    self._attach(key, _open.setdefault(key, _Shared(db, options, read_only)))
                    return
            _time.sleep(0.05)

    def _memory(self, options, analyzer):
        try:
            return _Database.create(_MEMORY, 0, [], analyzer, "tenant", memory_budget=options["memory_budget"], manual_embedding=not options["background"], busy_timeout=self._timeout, memory=True)
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def _file(self, path, read_only, must_exist, options, analyzer):
        """Open or make the database file; a BusyError goes to the caller, which waits."""
        size = _os.path.getsize(path) if _os.path.isfile(path) else None
        # a directory, a file that must be there and is not, a directory that is not there
        if size is None and (_os.path.exists(path) or read_only or must_exist or not _os.path.isdir(_os.path.dirname(path) or ".")):
            raise OperationalError("unable to open database file")
        try:
            if size:
                return _Database.open(path, memory_budget=options["memory_budget"], manual_embedding=not options["background"], busy_timeout=self._timeout, keep_free_pages=options["keep_free_pages"], read_only=read_only)
            if size == 0:
                if read_only:
                    raise OperationalError("unable to open database file: the file is empty")
                # an empty file, as tempfile.mkstemp() leaves one: SQLite takes it for an
                # empty database, and so does this
                try:
                    _os.remove(path)
                except OSError:
                    raise OperationalError("unable to open database file") from None
            return _Database.create(path, 0, [], analyzer, "tenant", memory_budget=options["memory_budget"], manual_embedding=not options["background"], busy_timeout=self._timeout, keep_free_pages=options["keep_free_pages"])
        except _errors.BusyError:
            raise
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def _attach(self, key, shared):
        shared.users += 1
        self._key, self._shared, self._db = key, shared, shared.db

    def _detach(self):
        """Give up the open database; it is closed when no connection has it any more."""
        shared, self._shared, self._db = self._shared, None, None
        if shared is None:
            return
        with _open_lock:
            shared.users -= 1
            if shared.users <= 0 and self._key is not None and _open.get(self._key) is shared:
                del _open[self._key]

    def _check(self):
        if self._db is None:
            raise ProgrammingError("Cannot operate on a closed database.")
        if self._check_same_thread and _threading.get_ident() != self._thread:
            raise ProgrammingError(
                f"SQLite objects created in a thread can only be used in that same thread. The object was created in thread id {self._thread} and this is thread id {_threading.get_ident()}."
            )

    # ---- statements ----

    def _run_many(self, sql: str, rows, kind: str) -> int:
        """Run a statement once for each of `rows`, some hundred at a time; returns the rows
        changed. Where `rows` is a generator that looks into the database itself, it sees
        what was run for the rows it gave so far (`_settle`)."""
        self._settle()
        names, count = _params(sql)
        many = self._db.many(sql, _functools.partial(_bind, sql), self._session, None if names else count)
        before, self._many = self._many, many
        try:
            return many.extend(rows)
        except _errors.Error as e:
            raise _sqlite_error(e, kind, self) from None
        finally:
            self._many = before

    def _settle(self):
        """Run what `executemany` has gathered so far."""
        if self._many is not None:
            try:
                self._many.flush()
            except _errors.Error as e:
                raise _sqlite_error(e) from None

    def _run(self, sql: str, values: list, kind: str = ""):
        if self._many is not None:
            self._settle()
        if self._trace is not None:
            self._traced(_expanded(sql, values))
        try:
            return self._db.run(sql, values, self._session)
        except _errors.Error as e:
            raise _sqlite_error(e, kind, self) from None

    def _before(self, sql: str, text: _Text):
        """What sqlite3 does before a statement: refuse a write to a read-only database, and
        begin a transaction before an INSERT, UPDATE, DELETE or REPLACE. The statement runs
        inside what this returns."""
        if self._read_only and _writes_(sql):
            raise _readonly()
        if self._autocommit == LEGACY_TRANSACTION_CONTROL:
            if text.dml and self._isolation_level is not None and not self._db.in_transaction_as(self._owner):
                self._begin("BEGIN " + self._isolation_level)
                return _Begun(self)
        elif self._autocommit is False and not self._db.in_transaction_as(self._owner) and _writes_(sql) and text.kind not in ("COMMIT", "END", "ROLLBACK"):
            self._begin("BEGIN")
            return _Begun(self)
        return _AS_IT_WAS

    def _begin(self, traced: str):
        if self._trace is not None:
            self._traced(traced)
        try:
            self._db.begin_as(self._owner)
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def _traced(self, sql: str):
        try:
            self._trace(sql)
        except Exception:
            if _tracebacks:
                _sys.excepthook(*_sys.exc_info())

    def cursor(self, factory=Cursor):
        self._check()
        cursor = factory(self)
        if not isinstance(cursor, Cursor):
            raise TypeError(f"factory must return a cursor, not {type(cursor).__name__}")
        return cursor

    def execute(self, sql, parameters=(), /):
        return self.cursor().execute(sql, parameters)

    def executemany(self, sql, parameters, /):
        return self.cursor().executemany(sql, parameters)

    def executescript(self, sql_script, /):
        return self.cursor().executescript(sql_script)

    # ---- transactions ----

    @property
    def in_transaction(self) -> bool:
        self._check()
        if self._autocommit is False:
            return True
        return self._db.in_transaction_as(self._owner)

    @property
    def isolation_level(self):
        return self._isolation_level

    @isolation_level.setter
    def isolation_level(self, value):
        level = self._isolation(value)
        if level is None:
            # back to autocommit: what is open is committed, as sqlite3 does
            self.commit()
        self._isolation_level = level

    @staticmethod
    def _isolation(value):
        if value is None:
            return None
        if not isinstance(value, str):
            raise TypeError(f"isolation_level must be str or None, not {type(value).__name__}")
        if value.upper() not in _ISOLATION:
            raise ValueError("isolation_level string must be '', 'DEFERRED', 'IMMEDIATE', or 'EXCLUSIVE'")
        return value

    @property
    def autocommit(self):
        return self._autocommit

    @autocommit.setter
    def autocommit(self, value):
        if value not in (True, False, LEGACY_TRANSACTION_CONTROL) or type(value) not in (bool, int):
            raise ValueError("autocommit must be True, False, or sqlite3.LEGACY_TRANSACTION_CONTROL")
        self._check()
        if value is True and self._db.in_transaction_as(self._owner):
            self._end(commit=True)
        self._autocommit = value

    @property
    def total_changes(self) -> int:
        self._check()
        self._settle()
        return self._session.total_changes

    def commit(self):
        """End the transaction, durably. Without one there is nothing to do; with
        autocommit=True neither (a BEGIN in SQL is ended by a COMMIT in SQL)."""
        self._check()
        with self._lock:
            if self._autocommit is not True and self._db.in_transaction_as(self._owner):
                self._end(commit=True)

    def rollback(self):
        """Take back the transaction, if there is one (not with autocommit=True: see commit)."""
        self._check()
        with self._lock:
            if self._autocommit is not True and self._db.in_transaction_as(self._owner):
                self._end(commit=False)

    def _end(self, commit: bool):
        self._settle()
        if self._trace is not None:
            self._traced("COMMIT" if commit else "ROLLBACK")
        try:
            if commit:
                self._db.commit_as(self._owner)
            else:
                self._db.rollback_as(self._owner)
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def close(self):
        """Close the connection. A transaction it has open is taken back, not committed."""
        if self._db is None:
            return
        self._check()
        self._close()

    def _close(self):
        db = self._db
        if db is None:
            return
        try:
            if db.in_transaction_as(self._owner):
                db.rollback_as(self._owner)
        finally:
            self._detach()

    def __enter__(self):
        return self

    def __exit__(self, kind, value, traceback):
        if kind is None:
            try:
                self.commit()
            except BaseException:
                self.rollback()
                raise
        else:
            self.rollback()
        return False

    def __del__(self):
        try:
            self._close()
        except Exception:
            pass

    # ---- functions ----

    def create_function(self, name, narg, func, *, deterministic=False):
        """Make `func` the SQL function `name` taking `narg` arguments (-1: any number); None
        removes it. It is the open database's: every connection to it in this process has it."""
        self._check()
        if not isinstance(name, str):
            raise TypeError(f"create_function() argument 'name' must be str, not {type(name).__name__}")
        if not isinstance(narg, int) or isinstance(narg, bool):
            raise TypeError(f"'{type(narg).__name__}' object cannot be interpreted as an integer")
        if not -1 <= narg <= 1000:
            raise OperationalError("Error creating function: it takes -1 (any number) to 1000 arguments")
        call = None
        if func is not None:
            if not callable(func):
                raise TypeError("func must be callable")

            def call(*args):
                return _result(_reported(func, *args))

        try:
            self._db.create_function(name, narg, call)
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def _not_supported(self, what: str):
        self._check()
        raise NotSupportedError(f"Qsql does not offer {what}")

    def create_aggregate(self, name, n_arg, aggregate_class):
        """Make `aggregate_class` the SQL aggregate `name` taking `n_arg` arguments (-1: any
        number): an instance for each group, made at its first row, `step(*args)` for each
        row, `finalize()` for the result. Like a function it is the open database's."""
        if not isinstance(name, str):
            raise TypeError(f"create_aggregate() argument 'name' must be str, not {type(name).__name__}")
        n_arg = _operator.index(n_arg)
        self._check()
        if not -1 <= n_arg <= 1000:
            raise OperationalError("Error creating aggregate")
        # (None too is given as a class, as in sqlite3: making an instance of it fails)
        self._give_aggregate(name, n_arg, _functools.partial(_Group, aggregate_class), False)

    def create_window_function(self, name, num_params, aggregate_class, /):
        """The same with `value()` (the result so far) and `inverse(*args)` (take back a row),
        so that it can also run over a window (`... OVER (...)`); None removes it."""
        if not isinstance(name, str):
            raise TypeError(f"create_window_function() argument 1 must be str, not {type(name).__name__}")
        num_params = _operator.index(num_params)
        self._check()
        if not -1 <= num_params <= 1000:
            raise ProgrammingError("bad parameter or other API misuse")
        self._give_aggregate(name, num_params, None if aggregate_class is None else _functools.partial(_Group, aggregate_class), True)

    def _give_aggregate(self, name, nargs, make, window):
        try:
            self._db.create_aggregate(name, nargs, make, window)
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def create_collation(self, name, callable, /):  # noqa: A002 - sqlite3's parameter name
        """Make `callable(a, b)` the collation `name` (`... COLLATE name`): a negative int
        when the text `a` comes first, 0 when the two are equal, a positive one when `b` comes
        first; None removes it. What it raises is raised by the statement."""
        if not isinstance(name, str):
            raise TypeError(f"create_collation() argument 1 must be str, not {type(name).__name__}")
        if callable is not None and not _callable(callable):
            raise TypeError("parameter must be callable")
        self._check()
        try:
            self._db.create_collation(name, callable)
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def set_authorizer(self, authorizer_callback):
        if authorizer_callback is not None:
            self._not_supported("an authorizer (set_authorizer)")
        self._check()

    def set_progress_handler(self, progress_handler, n):
        """Call `progress_handler()` about every `n` rows a statement of this connection
        reads (sqlite3 counts instructions of its virtual machine); one that returns
        something true stops the statement with an OperationalError. None ends it."""
        self._check()
        self._session.watch(max(1, min(int(n), 2**32 - 1)) if n > 0 else 1, progress_handler if n > 0 else None)

    def set_trace_callback(self, trace_callback):
        """Call `trace_callback(sql)` with every statement this connection runs, its
        parameters written in (one call for an executescript), and BEGIN, COMMIT, ROLLBACK."""
        self._check()
        self._trace = trace_callback

    def enable_load_extension(self, enabled, /):
        if enabled:
            self._not_supported("SQLite extensions (enable_load_extension)")
        self._check()

    def load_extension(self, name, /, *, entrypoint=None):
        self._not_supported("SQLite extensions (load_extension)")

    def interrupt(self):
        """Stop the statements this connection runs now, from any thread: they raise an
        OperationalError, and what they wrote is taken back."""
        if self._db is None:
            raise ProgrammingError("Cannot operate on a closed database.")
        self._session.interrupt()

    def blobopen(self, table, column, row, /, *, readonly=False, name="main"):
        self._not_supported("incremental BLOB I/O (blobopen)")

    def getlimit(self, category, /):
        self._not_supported("SQLite's limits (getlimit)")

    def setlimit(self, category, limit, /):
        self._not_supported("SQLite's limits (setlimit)")

    def getconfig(self, op, /):
        self._not_supported("SQLite's configuration (getconfig)")

    def setconfig(self, op, enable=True, /):
        self._not_supported("SQLite's configuration (setconfig)")

    # ---- copies ----

    def backup(self, target, *, pages=-1, progress=None, name="main", sleep=0.250):
        """Copy this database into `target`, another connection, whose database it replaces.
        Other threads go on reading meanwhile; their commits wait for the copy. It is made in
        one step: `progress`, if given, is called once at the end."""
        self._check()
        if not isinstance(target, Connection):
            raise TypeError(f"backup() argument 'target' must be qsql.dbapi2.Connection, not {type(target).__name__}")
        if target is self:
            raise ValueError("target cannot be the same connection instance")
        if progress is not None and not callable(progress):
            raise TypeError("progress argument must be a callable")
        if name != "main":
            raise OperationalError(f"unknown database {name}")
        target._check()
        if target._shared is self._shared:
            raise OperationalError("the source and the target are the same database")
        if target._read_only:
            raise _readonly()
        if target.in_transaction and target._autocommit is not False:
            raise OperationalError("target is in transaction")
        size = target._replace(self._db)
        if progress is not None:
            pages_total = -(-size // 16384)
            progress(101, 0, pages_total)

    def serialize(self, *, name="main"):
        """The database as bytes: a Qsql file (not an SQLite one), which `deserialize` opens."""
        self._check()
        if name != "main":
            raise OperationalError(f"unknown database {name}")
        try:
            return self._db.image()
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def deserialize(self, data, /, *, name="main"):
        """Make this connection's database an in-memory copy of `data` (what `serialize`
        gave); the database it had is left as it was."""
        self._check()
        if name != "main":
            raise OperationalError(f"unknown database {name}")
        options = dict(self._shared.options)
        try:
            db = _Database.open_image(bytes(data), memory_budget=options["memory_budget"], manual_embedding=not options["background"], busy_timeout=self._timeout)
        except _errors.Error as e:
            raise _sqlite_error(e) from None
        self._close()
        self._read_only = False
        self._path = _MEMORY
        self._attach(None, _Shared(db, options))

    def _replace(self, source) -> int:
        """Put a copy of `source` (an open database) in place of this connection's database;
        returns its size in bytes."""
        shared = self._shared
        if shared.users > 1:
            raise OperationalError("the target database has other connections open in this process; Qsql replaces a database only while one connection has it")
        options = shared.options
        try:
            if self._path == _MEMORY:
                image = source.image()
                db = _Database.open_image(image, memory_budget=options["memory_budget"], manual_embedding=not options["background"], busy_timeout=self._timeout)
                shared.db = self._db = db
                return len(image)
            # the copy is written beside the file first: a failure leaves the target as it was
            temporary = f"{self._path}.backup-{_os.getpid()}-{self._owner}"
            try:
                size = source.backup(temporary)
                shared.db = self._db = None
                _os.replace(temporary, self._path)
            except BaseException:
                if _os.path.exists(temporary):
                    _os.remove(temporary)
                raise
            finally:
                if shared.db is None:
                    shared.db = self._db = _Database.open(self._path, memory_budget=options["memory_budget"], manual_embedding=not options["background"], busy_timeout=self._timeout, keep_free_pages=options["keep_free_pages"])
            return size
        except _errors.Error as e:
            raise _sqlite_error(e) from None

    def iterdump(self, *, filter=None):  # noqa: A002 - sqlite3's parameter name
        """The database as SQL statements, as sqlite3 writes them: its tables with their rows,
        then indexes, views and the rest (`filter`: a LIKE pattern of the table names)."""
        self._check()

        def rows(sql, params=()):
            # the values as the engine gives them: no row or text factory of the connection
            results = self._run(sql, list(params))
            return results[-1][1] if results else []

        condition, params = ("AND name LIKE ?", (filter,)) if filter is not None else ("", ())
        yield "BEGIN TRANSACTION;"
        for table, sql in rows(f"SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL AND type = 'table' {condition} ORDER BY name", params):
            if table.startswith("sqlite_"):
                continue
            yield f"{sql};"
            quoted = '"' + table.replace('"', '""') + '"'
            for row in rows(f"SELECT * FROM {quoted}"):
                yield f"INSERT INTO {quoted} VALUES({','.join(_literal(v) for v in row)});"
        for (sql,) in rows(f"SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND type <> 'table' {condition}", params):
            yield f"{sql};"
        yield "COMMIT;"


def connect(database, timeout=5.0, detect_types=0, isolation_level="", check_same_thread=True, factory=Connection, cached_statements=128, uri=False, **kwargs):
    """Open a connection to a Qsql database, as sqlite3.connect (see `Connection`)."""
    if factory is None:
        factory = Connection
    con = factory(database, timeout, detect_types, isolation_level, check_same_thread, factory, cached_statements, uri, **kwargs)
    if not isinstance(con, Connection):
        raise TypeError(f"factory must return a qsql.dbapi2.Connection, not {type(con).__name__}")
    return con
