"""The exceptions of the package.

Each is also the built-in exception the engine's Python module raised before it had its own
(ValueError, or RuntimeError for trouble with the file), so code that catches those still does.
"""


class Error(Exception):
    """Anything the engine reports."""


class InvalidError(Error, ValueError):
    """The statement or what it was given is wrong: a syntax error, an unknown table or
    column, a value that breaks a constraint, an embedding model that is not registered."""


class TransactionError(Error, ValueError):
    """COMMIT or ROLLBACK without a transaction of this thread, or BEGIN inside one."""


class BusyError(Error, ValueError):
    """Someone else has it: another thread held the write transaction for longer than the
    busy timeout, or the file is open in another process."""


class StorageError(Error, RuntimeError):
    """The file could not be read or written."""


class CorruptError(StorageError):
    """What was read from the file is not what was written to it."""
