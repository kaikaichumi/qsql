"""The exceptions of the package.

Each is also the built-in exception the engine's Python module raised before it had its own
(ValueError, or RuntimeError for trouble with the file), so code that catches those still does.

They also follow PEP 249, as Python's sqlite3 module does: `Error` is the base of all of them,
and what the engine reports is a `DatabaseError` of the kind sqlite3 would raise for it. A
violated constraint is an `IntegrityError`, and still an `InvalidError` as it was before;
`BusyError`, `TransactionError` and `StorageError` are `OperationalError`s. `qsql.dbapi2`
raises these same classes, and an `OperationalError` or `ProgrammingError` for what the engine
calls an `InvalidError`.
"""


class Warning(Exception):  # noqa: A001 - the name PEP 249 gives it
    """PEP 249's warning; nothing raises it."""


class Error(Exception):
    """Anything the engine reports."""


class InvalidError(Error, ValueError):
    """The statement or what it was given is wrong: a syntax error, an unknown table or
    column, a value that breaks a constraint, an embedding model that is not registered."""


class InterfaceError(Error):
    """The interface was used in a way it does not allow."""


class DatabaseError(Error):
    """An error of the database (PEP 249); the classes below are its kinds."""


class DataError(DatabaseError):
    """A value does not fit (PEP 249)."""


class OperationalError(DatabaseError):
    """The statement could not run: a syntax error, an unknown table, a database that is busy
    or read-only, a file that cannot be read or written (as in sqlite3)."""


class IntegrityError(DatabaseError, InvalidError):
    """A constraint was violated: PRIMARY KEY, UNIQUE, NOT NULL, CHECK, FOREIGN KEY. Before
    the engine told these apart they were InvalidErrors, and they still are."""


class InternalError(DatabaseError):
    """The database is in a state it should never be in (PEP 249)."""


class ProgrammingError(DatabaseError):
    """The interface was used wrongly: a closed connection, the wrong number of parameters."""


class NotSupportedError(DatabaseError):
    """Something sqlite3 offers that Qsql does not do."""


class TransactionError(OperationalError, ValueError):
    """COMMIT or ROLLBACK without a transaction of this thread, or BEGIN inside one."""


class BusyError(OperationalError, ValueError):
    """Someone else has it: another thread held the write transaction for longer than the
    busy timeout, or the file is open in another process."""


class InterruptedStatementError(OperationalError, RuntimeError):
    """A statement was stopped while it ran: `interrupt()`, or a progress handler."""


class StorageError(OperationalError, RuntimeError):
    """The file could not be read or written."""


class CorruptError(StorageError):
    """What was read from the file is not what was written to it."""
