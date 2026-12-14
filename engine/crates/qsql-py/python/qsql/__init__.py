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
"""

from __future__ import annotations

import os
import threading
from contextlib import contextmanager
from typing import Any, Callable, Iterable, Iterator, Optional, Sequence

from ._errors import BusyError, CorruptError, Error, InvalidError, StorageError, TransactionError
from ._native import FORMAT, Database, __version__, analyze, analyzers, default_memory_budget, parse_memory_budget, powercut_simulation

__all__ = [
    "connect",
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
    """

    __slots__ = ("columns", "rows", "strategy", "plan", "eligible", "estimated_recall", "fallback")

    def __init__(
        self,
        columns: list[str],
        rows: list[tuple],
        strategy: Optional[str] = None,
        plan: Optional[dict] = None,
        eligible: Optional[int] = None,
        estimated_recall: Optional[float] = None,
        fallback: Optional[str] = None,
    ):
        self.columns = columns
        self.rows = rows
        self.strategy = strategy
        self.plan = plan
        self.eligible = eligible
        self.estimated_recall = estimated_recall
        self.fallback = fallback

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


class _Shared:
    """One open file of this process and the connections on it."""

    def __init__(self, db: Database, options: dict):
        self.db = db
        self.options = options
        self.users = 0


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


def connect(
    path: "str | os.PathLike[str]",
    *,
    create: bool = True,
    memory_budget: "int | str | None" = None,
    analyzer: str = "zh_tw",
    busy_timeout: float = 5.0,
    background: bool = True,
    keep_free_pages: bool = False,
) -> "Connection":
    """Open the database file at `path`, making it if it is not there (unless `create` is false).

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

    A file has one opener at a time among processes (the second gets BusyError; several
    programs share a database through qsql-server). Within this process, connecting to a
    file that is already open gives another connection to the same open database: connect
    wherever it is convenient, once per thread if you like. The options of the first
    connection are the database's; a later one asking for another memory budget is refused.
    """
    file = os.path.realpath(os.fspath(path))
    # one entry per file, however its name was written
    key = os.path.normcase(file)
    memory_budget = _budget(memory_budget)
    options = {"memory_budget": memory_budget, "background": background, "keep_free_pages": keep_free_pages}
    with _open_lock:
        shared = _open.get(key)
        if shared is None:
            exists = os.path.exists(file) and os.path.getsize(file) > 0
            if exists:
                db = Database.open(file, memory_budget=memory_budget, manual_embedding=not background, busy_timeout=busy_timeout, keep_free_pages=keep_free_pages)
            elif create:
                # dimension 0: the file's own document space holds no vectors; tables and
                # their retrieval indexes bring theirs
                db = Database.create(file, 0, [], analyzer, "tenant", memory_budget=memory_budget, manual_embedding=not background, busy_timeout=busy_timeout, keep_free_pages=keep_free_pages)
            else:
                raise InvalidError(f"{os.fspath(path)} does not exist (and create is False)")
            shared = _open[key] = _Shared(db, options)
        elif shared.options != options:
            raise InvalidError(f"{os.fspath(path)} is already open in this process with {_shown(shared.options)}; it cannot also be opened with {_shown(options)}")
        shared.users += 1
        return Connection(file, key, shared)


class Connection:
    """A database, open.

    Statements commit by themselves unless a transaction is open. A transaction belongs to
    the thread that began it: statements of other threads wait for it to end (BusyError
    after the busy timeout), queries of other threads read what is committed. So one
    connection may be used from several threads, and so may several connections to one file.

    Parameters are written `?` (or `$1, $2, ...`) and given as a sequence: None, bool, int,
    float, str, bytes, or a sequence of numbers for a vector (a list, a NumPy array).
    """

    def __init__(self, path: str, key: str, shared: _Shared):
        self._path = path
        self._key = key
        self._shared: Optional[_Shared] = shared
        self._db: Optional[Database] = shared.db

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

    def execute(self, sql: str, params: Optional[Sequence[Any]] = None) -> Result:
        """Run `sql` and return what its last statement returned.

        A text may hold several statements separated by semicolons; they share `params`.
        """
        results = self.raw.execute(sql, None if params is None else list(params))
        return Result(*results[-1]) if results else Result([], [])

    def execute_all(self, sql: str, params: Optional[Sequence[Any]] = None) -> list[Result]:
        """Run `sql` and return one Result per statement."""
        return [Result(*r) for r in self.raw.execute(sql, None if params is None else list(params))]

    def executemany(self, sql: str, rows: Iterable[Sequence[Any]]) -> int:
        """Run `sql` once per parameter sequence, all in one transaction (this thread's open
        one, or one of its own); returns the rows changed. A transaction of its own is taken
        back when a statement or its commit fails: nothing is written and none is left open."""
        own = not self.in_transaction
        if own:
            self.begin()
        changed = 0
        try:
            for params in rows:
                changed += self.execute(sql, params).rowcount
        except BaseException:
            if own:
                self.rollback()
            raise
        if own:
            # a commit that failed used to leave this transaction open, to a caller who had
            # not opened one: the next statements then ran inside it, uncommitted
            self._commit_own()
        return changed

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
        if self.in_transaction:
            self.raw.commit()

    def rollback(self) -> None:
        """Take back this thread's transaction, if it has one."""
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

    def execute(self, sql: str, params: Optional[Sequence[Any]] = None) -> "Cursor":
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
