"""Qsql: an embedded database for AI retrieval.

Tables, full text (BM25) and vectors live in one file and change in one transaction; a
`retrieve()` in SQL searches by text, by vector or by both, and every condition on the table
applies before the top k.

    import qsql

    db = qsql.connect("notes.qsql")
    db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("CREATE RETRIEVAL INDEX notes_ri ON notes (body)")
    db.execute("INSERT INTO notes VALUES (?, ?)", (1, "颱風來襲時停班停課的標準"))
    for id, score in db.execute("SELECT id, score FROM retrieve(notes_ri, text => ?) LIMIT 5", ("停班停課",)):
        print(id, score)

`connect()` gives a `Connection`; `Connection.execute()` gives a `Result` of rows. The
low-level `Database` class (documents, permissions, the acceptance tests' interface) is
`qsql.Database`; `Connection.raw` is the one behind a connection.

A program written for Python's `sqlite3` module uses `qsql.dbapi2` instead
(`from qsql import dbapi2 as sqlite3`): the same functions and classes, over this engine.
"""

from __future__ import annotations

import os
import threading
from contextlib import contextmanager, suppress
from typing import Any, Callable, Iterable, Iterator, Mapping, Optional, Sequence, Union

from ._errors import (
    BusyError,
    CorruptError,
    DatabaseError,
    DataError,
    Error,
    IntegrityError,
    InterfaceError,
    InternalError,
    InterruptedStatementError,
    InvalidError,
    NotSupportedError,
    OperationalError,
    ProgrammingError,
    StorageError,
    TransactionError,
    Warning,
)
from ._native import FORMAT, Database, __version__, analyze, analyzers, default_memory_budget, parameters as _parameters, parse_memory_budget, powercut_simulation, writes

__all__ = [
    "connect",
    "import_sqlite",
    "Connection",
    "Cursor",
    "Result",
    "Database",
    "Error",
    "InvalidError",
    "TransactionError",
    "BusyError",
    "StorageError",
    "CorruptError",
    # not Warning: `from qsql import *` would hide the built-in one
    "InterfaceError",
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "InterruptedStatementError",
    "analyze",
    "analyzers",
    "default_memory_budget",
    "powercut_simulation",
    "FORMAT",
    "__version__",
    "apilevel",
    "threadsafety",
    "paramstyle",
]

# PEP 249, as far as it goes here (see Connection)
apilevel = "2.0"
threadsafety = 2  # threads may share the module and connections
paramstyle = "qmark"


class Result:
    """What one statement returned.

    `columns` are the names and `rows` a list of tuples. Iterating a result iterates its
    rows. A value is None, bool, int, float, str, bytes (a BLOB), a list of floats (a
    vector) or dicts and lists (JSON).

    After a query with `retrieve()`, `strategy`, `plan`, `eligible` and `estimated_recall`
    say how the search went: the method and why, the chunks that were eligible before the
    top k, and the recall an approximate search expects. They are None otherwise.

    `fallback` is None unless a `retrieve()` was answered by less than its default: a query
    by text with no `mode`, over an index with an embedding model, is answered from the text
    alone while the model fails on the query text (down, rate-limited, rejecting it), and
    `fallback` then says why.

    For code written against PEP 249 a result also reads like a cursor: `fetchone()`,
    `fetchmany()` and `fetchall()` go through the rows once, `description` names the columns,
    `lastrowid` is the row id of the last row an INSERT added (None for other statements).
    """

    __slots__ = ("columns", "rows", "strategy", "plan", "eligible", "estimated_recall", "fallback", "changes", "lastrowid", "_at", "_arraysize")

    def __init__(
        self,
        columns: list[str],
        rows: list[tuple],
        strategy: Optional[str] = None,
        plan: Optional[dict] = None,
        eligible: Optional[int] = None,
        estimated_recall: Optional[float] = None,
        fallback: Optional[str] = None,
        changes: Optional[int] = None,
        lastrowid: Optional[int] = None,
    ):
        self.columns = columns
        self.rows = rows
        self.strategy = strategy
        self.plan = plan
        self.eligible = eligible
        self.estimated_recall = estimated_recall
        self.fallback = fallback
        # rows an INSERT, UPDATE or DELETE changed; None for other statements
        self.changes = changes
        self.lastrowid = lastrowid

    def __iter__(self) -> Iterator[tuple]:
        return iter(self.rows)

    def __len__(self) -> int:
        return len(self.rows)

    def __getitem__(self, i):
        return self.rows[i]

    def __repr__(self) -> str:
        return f"<qsql.Result {len(self.rows)} rows: {', '.join(self.columns)}>"

    @property
    def rowcount(self) -> int:
        """Rows changed by an INSERT, UPDATE or DELETE; rows returned by anything else."""
        if self.columns == ["rows_affected"] and self.rows:
            return int(self.rows[0][0])
        return len(self.rows)

    def first(self) -> Optional[tuple]:
        """The first row, or None."""
        return self.rows[0] if self.rows else None

    def scalar(self) -> Any:
        """The first value of the first row (None when there is no row)."""
        return self.rows[0][0] if self.rows else None

    def dicts(self) -> list[dict]:
        """The rows as dicts by column name."""
        return [dict(zip(self.columns, row)) for row in self.rows]

    # ---- PEP 249, for code that reads a result like a cursor ----

    @property
    def description(self) -> Optional[list[tuple]]:
        """One 7-tuple per column, its name first and the rest None (as sqlite3 gives it);
        None for a result without columns."""
        if not self.columns:
            return None
        return [(name, None, None, None, None, None, None) for name in self.columns]

    @property
    def arraysize(self) -> int:
        """Rows a `fetchmany()` without a size gives: 1 unless set."""
        return getattr(self, "_arraysize", 1)

    @arraysize.setter
    def arraysize(self, n: int) -> None:
        self._arraysize = n

    def fetchone(self) -> Optional[tuple]:
        """The next row, or None after the last."""
        at = getattr(self, "_at", 0)
        if at >= len(self.rows):
            return None
        self._at = at + 1
        return self.rows[at]

    def fetchmany(self, size: Optional[int] = None) -> list[tuple]:
        """The next `size` rows (`arraysize` without one); fewer at the end."""
        at = getattr(self, "_at", 0)
        n = self.arraysize if size is None else size
        rows = self.rows[at:] if n < 0 else self.rows[at : at + n]
        self._at = at + len(rows)
        return rows

    def fetchall(self) -> list[tuple]:
        """The rows not fetched yet."""
        at = getattr(self, "_at", 0)
        self._at = len(self.rows)
        return self.rows[at:]


class _Shared:
    """One open file of this process and the connections on it."""

    def __init__(self, db: Database, options: dict, read_only: bool = False):
        self.db = db
        self.options = options
        self.users = 0
        # the file was opened to be read only: no connection to it may write
        self.read_only = read_only
        # what an `executemany` that runs now has gathered, by its thread
        self.many: dict = {}


_open: dict[str, _Shared] = {}
_open_lock = threading.Lock()


def _budget(given: "int | str | None") -> Optional[int]:
    """The memory budget `connect` was given, as the engine takes it: bytes, or None for no budget."""
    if given is None:
        return default_memory_budget()
    if isinstance(given, str):
        return parse_memory_budget(given)
    if isinstance(given, bool) or not isinstance(given, int) or given < 0:
        raise InvalidError(f'memory_budget is a number of bytes, a size such as "512M" or "4G", or "unlimited"; got {given!r}')
    return given


def _shown(options: dict) -> dict:
    """Options as a message names them: no budget reads "unlimited", as it is asked for."""
    return {**options, "memory_budget": "unlimited" if options["memory_budget"] is None else options["memory_budget"]}


MEMORY = ":memory:"


def import_sqlite(source, target, **options):
    """Copy the SQLite database `source` into a new Qsql file `target`, verify it, and return a
    report of what was carried over and how (`qsql.sqlite_import.import_sqlite` says what the
    options are; ``qsql import`` does the same from a command line)."""
    # (it needs Python's sqlite3, which not every Python has)
    from .sqlite_import import import_sqlite

    return import_sqlite(source, target, **options)


def connect(
    path: "str | os.PathLike[str]",
    *,
    create: bool = True,
    memory_budget: "int | str | None" = None,
    analyzer: str = "zh_tw",
    busy_timeout: float = 5.0,
    background: bool = True,
    keep_free_pages: bool = False,
    read_only: bool = False,
) -> "Connection":
    """Open the database file at `path`, making it if it is not there (unless `create` is false).

    `":memory:"` makes a new database in memory: nothing of it reaches a disk, it is gone
    when its connection is closed, and every such call makes another one.

    memory_budget: how much memory the open database may keep, as a number of bytes or a
        size such as "512M" or "4G"; what does not fit is read from the file as needed.
        None, the default, is a gibibyte, or a quarter of the machine's memory where that
        is less (`qsql.default_memory_budget()`). "unlimited" keeps everything the database
        has read, which is fastest and takes more memory than the file is large.
    analyzer: how the text of a new file's documents is cut into terms ("zh_tw" or
        "cjk_bigram"); a retrieval index may name its own.
    busy_timeout: seconds a statement waits for another thread's write transaction before
        it fails with BusyError.
    background: embed the chunks of ASYNC retrieval indexes, and build new generations, on
        a thread of the database. With False, `Connection.embed_pending()` does it when called.
    keep_free_pages: leave the file at its size when it is closed. Without it a file of
        which a tenth or more is free (and 256 KiB at least) is made smaller as a connection
        that wrote to it closes, which moves what lies at its end: at most a few hundred
        MiB, a second or so. A connection that only read leaves the file as it is.
    read_only: only read the file, which must exist. Nothing is written to it, and every
        statement that would write is refused with InvalidError. Other processes may open
        it read-only at the same time; one that writes may not (it gets BusyError, and so
        does this call while a writer has the file).

    A file has one opener at a time among processes (the second gets BusyError; several
    programs share a database through qsql-server). Within this process, connecting to a
    file that is already open gives another connection to the same open database: connect
    wherever it is convenient, once per thread if you like. The options of the first
    connection are the database's; a later one asking for another memory budget is refused,
    and so is one that would write while the file is open read-only.
    """
    memory_budget = _budget(memory_budget)
    options = {"memory_budget": memory_budget, "background": background, "keep_free_pages": keep_free_pages}
    if os.fspath(path) == MEMORY:
        if read_only:
            raise InvalidError("a new database in memory cannot be opened read-only")
        shared = _Shared(_memory_database(analyzer, memory_budget, background, busy_timeout), options)
        shared.users = 1
        return Connection(MEMORY, None, shared)
    file = os.path.realpath(os.fspath(path))
    # one entry per file, however its name was written
    key = os.path.normcase(file)
    with _open_lock:
        shared = _open.get(key)
        if shared is None:
            exists = os.path.exists(file) and os.path.getsize(file) > 0
            if exists:
                db = Database.open(file, memory_budget=memory_budget, manual_embedding=not background, busy_timeout=busy_timeout, keep_free_pages=keep_free_pages, read_only=read_only)
            elif create and not read_only:
                # dimension 0: the file's own document space holds no vectors; tables and
                # their retrieval indexes bring theirs
                db = Database.create(file, 0, [], analyzer, "tenant", memory_budget=memory_budget, manual_embedding=not background, busy_timeout=busy_timeout, keep_free_pages=keep_free_pages)
            else:
                raise InvalidError(f"{os.fspath(path)} does not exist" + ("" if read_only else " (and create is False)"))
            shared = _open[key] = _Shared(db, options, read_only)
        elif shared.options != options:
            raise InvalidError(f"{os.fspath(path)} is already open in this process with {_shown(shared.options)}; it cannot also be opened with {_shown(options)}")
        elif shared.read_only and not read_only:
            raise BusyError(f"{os.fspath(path)} is open read-only in this process; close those connections before opening it to write")
        shared.users += 1
        return (_ReadOnlyConnection if read_only else Connection)(file, key, shared)


def _memory_database(analyzer: str, memory_budget: Optional[int], background: bool, busy_timeout: float) -> Database:
    """A new database that lives in memory only."""
    return Database.create(MEMORY, 0, [], analyzer, "tenant", memory_budget=memory_budget, manual_embedding=not background, busy_timeout=busy_timeout, memory=True)


# the values of `?` and `$1` in their order, or those of `:name` by name
Params = Union[Sequence[Any], Mapping[str, Any]]


def _given(sql: str, params: Optional[Params]) -> Optional[list]:
    """The parameters as the engine takes them: a list in the order of their places."""
    if params is None:
        return None
    if not isinstance(params, Mapping):
        return list(params)
    names, count = _parameters(sql)
    if count and "" in (names or [""]):
        raise InvalidError("the parameters are given by name, and the statement has some without one (`?`, `$1`)")
    missing = [n for n in names if n not in params]
    if missing:
        raise InvalidError(f"no value is given for the parameter :{missing[0]}")
    return [params[n] for n in names]


class Connection:
    """A database, open.

    Statements commit by themselves unless a transaction is open. A transaction belongs to
    the thread that began it: statements of other threads wait for it to end (BusyError
    after the busy timeout), queries of other threads read what is committed. So one
    connection may be used from several threads, and so may several connections to one file.

    Parameters are written `?` (or `$1, $2, ...`) and given as a sequence, or `:name` (also
    `@name`, `$name`) and given as a dict. A value is None, bool, int, float, str, bytes, or a
    sequence of numbers for a vector (a list, a NumPy array).
    """

    def __init__(self, path: str, key: str, shared: _Shared):
        self._path = path
        self._key = key
        self._shared: Optional[_Shared] = shared
        self._db: Optional[Database] = shared.db
        self._many = shared.many

    # ---- statements ----

    @property
    def raw(self) -> Database:
        """The low-level database object behind this connection."""
        if self._db is None:
            raise InvalidError("this connection is closed")
        return self._db

    @property
    def path(self) -> str:
        return self._path

    def execute(self, sql: str, params: Optional[Params] = None) -> Result:
        """Run `sql` and return what its last statement returned.

        A text may hold several statements separated by semicolons; they share `params`.
        """
        if self._many:
            self._settle()
        results = self.raw.execute(sql, _given(sql, params))
        return Result(*results[-1]) if results else Result([], [])

    def execute_all(self, sql: str, params: Optional[Params] = None) -> list[Result]:
        """Run `sql` and return one Result per statement."""
        self._settle()
        return [Result(*r) for r in self.raw.execute(sql, _given(sql, params))]

    def executemany(self, sql: str, rows: Iterable[Params]) -> int:
        """Run `sql` once per parameter sequence (or dict), all in one transaction (this thread's open
        one, or one of its own); returns the rows changed. A transaction of its own is taken
        back when a statement or its commit fails: nothing is written and none is left open."""
        self._settle()
        own = not self.in_transaction
        if own:
            self.begin()
        me = threading.get_ident()
        many = self.raw.many(sql, lambda params: _given(sql, params) or [])
        before = self._many.get(me)
        try:
            self._many[me] = many
            changed = many.extend(rows)
        except BaseException:
            if own:
                self._many.pop(me, None)
                self.rollback()
            raise
        finally:
            if before is None:
                self._many.pop(me, None)
            else:
                self._many[me] = before
        if own:
            # a commit that failed used to leave this transaction open, to a caller who had
            # not opened one: the next statements then ran inside it, uncommitted
            self._commit_own()
        return changed

    def _settle(self) -> None:
        """Run what an `executemany` of this thread has gathered so far: the rows it goes
        through may come from a generator that looks into the database itself."""
        many = self._many.get(threading.get_ident()) if self._many else None
        if many is not None:
            many.flush()

    def interrupt(self) -> None:
        """Stop the statements that run on this database now, from another thread: each
        raises InterruptedStatementError, and what it wrote is taken back."""
        self.raw.interrupt()

    def cursor(self) -> "Cursor":
        """A cursor in the manner of PEP 249, for code written against that interface."""
        return Cursor(self)

    # ---- transactions ----

    @property
    def in_transaction(self) -> bool:
        """Whether this thread has a transaction open."""
        return self.raw.in_transaction()

    def begin(self) -> None:
        self.raw.begin()

    def commit(self) -> None:
        """End this thread's transaction, durably. Without one there is nothing to do: every
        statement outside a transaction has committed already."""
        self._settle()
        if self.in_transaction:
            self.raw.commit()

    def rollback(self) -> None:
        """Take back this thread's transaction, if it has one."""
        with suppress(Error):
            self._settle()
        if self.in_transaction:
            self.raw.rollback()

    def _commit_own(self) -> None:
        """Commit a transaction this connection opened for its caller (`with transaction()`,
        `executemany`). If the commit fails with the transaction left open (an embedding
        model it needs failed), it is taken back, and the error says so."""
        if self.in_transaction:
            self.raw.commit_or_rollback()

    @contextmanager
    def transaction(self) -> Iterator["Connection"]:
        """`with db.transaction(): ...` commits at the end, or takes everything back if the
        block raises or the commit fails."""
        self.begin()
        try:
            yield self
        except BaseException:
            self.rollback()
            raise
        else:
            self._commit_own()

    # ---- functions given to SQL ----

    def create_function(self, name: str, nargs: int, func: Optional[Callable[..., Any]]) -> None:
        """Make `func` the SQL function `name` taking `nargs` arguments (-1: any number), also
        in place of a built-in function of that name; None takes it back. It is the open
        database's: every connection to the file in this process has it, none in another."""
        self.raw.create_function(name, nargs, func)

    def create_aggregate(self, name: str, nargs: int, aggregate_class: Optional[Callable[[], Any]]) -> None:
        """Make a class the SQL aggregate `name`, as `sqlite3` runs one: an instance for each
        group, made at its first row (a group without rows is NULL), `step(*args)` for each
        row, `finalize()` for the result. None takes it back."""
        self.raw.create_aggregate(name, nargs, aggregate_class, False)

    def create_window_function(self, name: str, nargs: int, aggregate_class: Optional[Callable[[], Any]]) -> None:
        """The same with `value()` (the result so far) and `inverse(*args)` (take back a row the
        frame let go of): it also runs over a window, `name(...) OVER (...)`."""
        self.raw.create_aggregate(name, nargs, aggregate_class, True)

    def create_collation(self, name: str, func: Optional[Callable[[str, str], int]]) -> None:
        """Make `func(a, b)` the collation `name` (`... COLLATE name`): negative when the text
        `a` comes first, 0 when the two are equal, positive when `b` does. It is for queries:
        a column or an index is declared BINARY or NOCASE only. None takes it back; what it
        raises is raised by the statement."""
        self.raw.create_collation(name, func)

    # ---- embedding models ----

    def register_embedder(self, name: str, dim: int, model: Callable[[list[str], bool], Sequence[Sequence[float]]]) -> None:
        """Make a Python function the embedding model `name`: `model(texts, is_query)`
        returns one sequence of `dim` floats per text. Retrieval indexes declared
        `EMBED WITH 'name'` embed their rows and their queries' texts with it.

        An exception it raises is a failure. `ConnectionError` and `TimeoutError` (and their
        subclasses) say that the model gave no answer, whatever the texts: they wait, and
        queries do not call the function again for a moment. Any other exception may be
        about the texts: those the model fails for while it embeds others are marked as
        failed."""
        self.raw.register_embedder(name, dim, model)

    def register_http_embedder(
        self,
        name: str,
        dim: int,
        url: str,
        *,
        model: Optional[str] = None,
        api_key: Optional[str] = None,
        headers: Optional[dict[str, str]] = None,
        ca: Optional[str] = None,
        timeout: Optional[float] = None,
        query_timeout: Optional[float] = None,
    ) -> None:
        """Make an endpoint that answers like the OpenAI embeddings API the model `name`
        (Ollama, llama.cpp, text-embeddings-inference, vLLM, a hosted service): http or
        https, called by the engine itself.

        model: the model name sent to the endpoint (default: `name`).
        api_key: sent as a bearer token; headers: further request headers.
        ca: whose certificates an https endpoint is believed on: "system" (the default: what
            the operating system trusts), "bundled" (the list compiled into the library), or
            the path of a PEM file (a private authority, and only it).
        timeout: seconds for one call (default 120).
        query_timeout: seconds for the call that embeds a query's text (default 10, or
            `timeout` if that is shorter). A query that gets no answer in that time is
            answered from the text alone when it names no mode (`Result.fallback` says so),
            and the queries of the next moments do not ask the model.
        """
        self.raw.register_http_embedder(name, dim, url, model, api_key, headers, ca, timeout, query_timeout)

    def embed_pending(self) -> dict:
        """Embed the chunks that wait for a registered model and fill the generations being
        built, until nothing more can be done now. Returns the counts: filled, embedded,
        failed, waiting, and whether a model answered nothing (outage)."""
        import json

        return json.loads(self.raw.embed_pending())

    def retrieval_indexes(self) -> list[dict]:
        """The retrieval indexes with the state of their embeddings, one dict per generation."""
        import json

        return json.loads(self.raw.retrieval_status_json())

    # ---- the file ----

    def checkpoint(self) -> None:
        """Write a checkpoint now (also done automatically, and when the file is closed)."""
        self.raw.checkpoint()

    def vacuum(self) -> int:
        """Make the file as small as what it holds: the free pages that deleted and rewritten
        rows and the log left behind are filled from the end of the file, which is then cut.
        Pages of which only a part has died are written again as well, so the file may be
        larger for a while before it gets smaller. Returns the bytes the file lost, as its
        size before and after the call tells: 0 for a file that is as small as it gets, and
        for one that came out longer because changes that were in the log only had to be
        written into pages first. In SQL: ``VACUUM``. Other statements wait while
        it runs, as for a checkpoint. A file of which a tenth or more is free is also made
        smaller when a connection that wrote to it is closed (``connect(...,
        keep_free_pages=True)`` leaves it); one that only read leaves the file as it is."""
        return self.raw.vacuum()

    def backup(self, path) -> int:
        """Copy the database, as of its latest commit, to a new file at `path` (which must not
        exist) and return its length. The copy is a database like any other, with its
        retrieval indexes and vectors. Others go on reading meanwhile; their commits wait."""
        return self.raw.backup(os.fspath(path))

    def check(self) -> None:
        """Verify the indexes against the data; raises if something does not add up."""
        self.raw.check()

    def status(self) -> dict:
        """Sizes, memory and the state of the file."""
        import json

        return json.loads(self.raw.status_json())

    def close(self) -> None:
        """Give up this connection. The file is closed (with a checkpoint) when the last
        connection to it in this process is."""
        shared, self._shared, self._db = self._shared, None, None
        if shared is None:
            return
        with _open_lock:
            shared.users -= 1
            if shared.users <= 0 and _open.get(self._key) is shared:
                del _open[self._key]

    def __enter__(self) -> "Connection":
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def __repr__(self) -> str:
        return f"<qsql.Connection {self._path}{'' if self._db is not None else ' (closed)'}>"


_WRITES: dict[str, bool] = {}


def _refuse_writes(sql: str) -> None:
    """Raise if `sql` holds a statement that would write (for a connection that only reads)."""
    writing = _WRITES.get(sql)
    if writing is None:
        writing = writes(sql)
        if len(_WRITES) >= 512:
            _WRITES.clear()
        _WRITES[sql] = writing
    if writing:
        raise InvalidError("attempt to write a readonly database: this connection was opened with read_only=True")


class _ReadOnlyConnection(Connection):
    """A connection that only reads (`connect(..., read_only=True)`): every statement that
    would write is refused before it runs, also where the file is open to write in this
    process through other connections."""

    def execute(self, sql: str, params: Optional[Params] = None) -> Result:
        _refuse_writes(sql)
        return super().execute(sql, params)

    def execute_all(self, sql: str, params: Optional[Params] = None) -> list[Result]:
        _refuse_writes(sql)
        return super().execute_all(sql, params)

    def begin(self) -> None:
        raise InvalidError("attempt to write a readonly database: this connection was opened with read_only=True")

    def _read_only(self, *args, **kwargs):
        raise InvalidError("attempt to write a readonly database: this connection was opened with read_only=True")

    checkpoint = vacuum = embed_pending = _read_only


class Cursor:
    """Enough of a PEP 249 cursor for code written against that interface (pandas.read_sql
    among it): execute, the fetch methods, description, rowcount.

    Transactions are not PEP 249's: a statement commits by itself unless the connection has
    a transaction open (`Connection.begin()` or `with connection.transaction():`).
    """

    arraysize = 100

    def __init__(self, connection: Connection):
        self.connection = connection
        self._result: Optional[Result] = None
        self._at = 0

    @property
    def description(self) -> Optional[list[tuple]]:
        if self._result is None or not self._result.columns:
            return None
        return [(name, None, None, None, None, None, None) for name in self._result.columns]

    @property
    def rowcount(self) -> int:
        return -1 if self._result is None else self._result.rowcount

    @property
    def lastrowid(self) -> Optional[int]:
        """The row id of the last row the last INSERT added; None for other statements."""
        return None if self._result is None else self._result.lastrowid

    def execute(self, sql: str, params: Optional[Params] = None) -> "Cursor":
        self._result = self.connection.execute(sql, params)
        self._at = 0
        return self

    def executemany(self, sql: str, rows: Iterable[Sequence[Any]]) -> "Cursor":
        changed = self.connection.executemany(sql, rows)
        self._result = Result(["rows_affected"], [(changed,)])
        self._at = 0
        return self

    def fetchone(self) -> Optional[tuple]:
        rows = self.fetchmany(1)
        return rows[0] if rows else None

    def fetchmany(self, size: Optional[int] = None) -> list[tuple]:
        if self._result is None:
            raise InvalidError("nothing was executed on this cursor")
        n = self.arraysize if size is None else size
        rows = self._result.rows[self._at : self._at + n]
        self._at += len(rows)
        return rows

    def fetchall(self) -> list[tuple]:
        if self._result is None:
            raise InvalidError("nothing was executed on this cursor")
        rows = self._result.rows[self._at :]
        self._at = len(self._result.rows)
        return rows

    def __iter__(self) -> Iterator[tuple]:
        return iter(self.fetchall())

    def close(self) -> None:
        self._result = None

    def setinputsizes(self, sizes) -> None:
        pass

    def setoutputsize(self, size, column=None) -> None:
        pass
