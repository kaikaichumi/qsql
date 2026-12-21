"""The qsql command: SQL at a prompt, from an argument or from standard input, in the manner
of the sqlite3 program.

    qsql shop.qsql                          a prompt; a statement ends with ;
    qsql shop.qsql "SELECT * FROM t"        run it, print the rows, exit
    qsql shop.qsql < script.sql             the statements and dot commands of a file
    qsql import old.sqlite new.qsql         bring a SQLite database over

Exit codes: 0 when everything ran; 1 when a statement or a command failed (the others still
ran, unless -bail); 2 for a command line that is wrong; 3 for `qsql import --strict` when not
everything came over as it was; 130 when interrupted.
"""

from __future__ import annotations

import contextlib
import csv
import io
import json
import math
import os
import shutil
import struct
import sys
import tempfile
import time
from typing import Any, Callable, Iterator, Optional, TextIO

from . import _sqltext as sqltext
from ._sqltext import pad as _pad
from ._sqltext import quote
from ._sqltext import width as _width

MODES = ("list", "csv", "tabs", "json", "line", "markdown", "table", "box")
# statements whose result is a count or an acknowledgement print nothing, as in sqlite3
QUIET_COLUMNS = (["rows_affected"], ["ok"], ["csn"])
QUERY_WORDS = {"SELECT", "VALUES", "WITH", "EXPLAIN", "WHY", "PRAGMA", "TABLE"}
SQLITE_HEADER = b"SQLite format 3\x00"

USAGE = """\
usage: qsql [OPTIONS] [FILE] [SQL ...]
       qsql import [--overwrite] [--type TABLE.COLUMN=TYPE ...] OLD.sqlite NEW.qsql

FILE is a Qsql database; it is made if it is not there. Without FILE a temporary database is
used. SQL arguments are run one after another; without them statements are read from
standard input (a prompt when that is a terminal). Dot commands (.help) work in both.

options:
  -table, -box, -list, -csv, -tabs, -json, -line, -markdown
                       how rows are printed (at a terminal: table; else: list)
  -header, -noheader   print the column names or not (list, csv, tabs)
  -separator SEP       between the values of a row in list mode (default |)
  -nullvalue TEXT      what NULL is printed as (default: nothing)
  -cmd COMMAND         run COMMAND (SQL or a dot command) before the rest
  -bail                stop at the first error
  -echo                print each statement before it runs
  -interactive         a prompt even when standard input is not a terminal
  -batch               no prompt even at a terminal
  -memory-budget SIZE  of the database (see qsql.connect), such as 256M
  -version             print the version
  -help                print this

Options may be written with one dash or two. "qsql import --help" tells about importing."""

IMPORT_USAGE = """\
usage: qsql import [OPTIONS] OLD.sqlite NEW.qsql

Copies a SQLite database into a new Qsql file, verifies every table (row counts and every
value), and prints what was decided and what could not come over. NEW.qsql gets its name
only when all of it is done; until then it is NEW.qsql.partial.

options:
  --overwrite              replace NEW.qsql if it exists
  --type TABLE.COLUMN=TYPE a type asked for: JSON, VECTOR(n), BOOLEAN, INTEGER, REAL, TEXT
                           or BLOB (the report suggests where one fits); may be repeated
  --renumber-rowids        number the rows of a table without a primary key anew, instead
                           of keeping row numbers with gaps in a column "rowid"
  --report FILE            also write the report as JSON
  --strict                 exit with code 3 unless everything came over as it was
  --memory-budget SIZE     of the new database while it is written (default 64M)
  --quiet                  print no progress (it is printed only at a terminal anyway)"""

HELP = """\
.backup FILE            copy the database into FILE
.bail on|off            stop at the first error
.changes on|off         print how many rows a statement changed
.dump [TABLE ...]       the database (or tables) as SQL statements
.echo on|off            print each statement before it runs
.exit [CODE]            leave, with CODE as the exit code
.headers on|off         print the column names (list, csv, tabs)
.help                   this
.import [--skip N] FILE TABLE
                        rows of a CSV file into TABLE; a TABLE that is not there is made
                        from the first row's names, with a type for each column that fits
                        all of its values
.indexes [TABLE]        the indexes (of TABLE)
.mode MODE              list, csv, tabs, json, line, markdown, table or box
.nullvalue TEXT         what NULL is printed as
.once FILE              the next result goes to FILE
.open FILE              close this database and open FILE
.output [FILE]          results go to FILE; without FILE to the screen again
.print TEXT ...         print TEXT
.quit                   leave
.read FILE              run the statements and commands of FILE
.schema [PATTERN]       the CREATE statements (of tables whose name is like PATTERN)
.separator SEP          between the values of a row in list mode
.shorten N|off          in table and box modes, shorten values wider than N columns
                        (default 60); vectors show their first numbers and their size
.show                   the settings
.tables [PATTERN]       the tables (whose name is like PATTERN)
.timer on|off           print how long each statement took"""


class Usage(Exception):
    """The command line is wrong."""


class Quit(Exception):
    def __init__(self, code: int = 0):
        super().__init__(code)
        self.code = code


class CommandError(Exception):
    """A dot command failed; the message says why."""


# ---- the entry point ----


def main(argv: Optional[list] = None) -> int:
    argv = sys.argv[1:] if argv is None else list(argv)
    _utf8()
    if argv and argv[0] == "import":
        return _import_command(argv[1:])
    try:
        options, file, sql = _parse(argv)
    except Usage as e:
        print(f"qsql: {e}", file=sys.stderr)
        print('Use "qsql -help" for the options.', file=sys.stderr)
        return 2
    if options.get("help"):
        print(USAGE)
        return 0
    if options.get("version"):
        from . import __version__

        print(f"qsql {__version__}")
        return 0
    shell = Shell(options)
    try:
        shell.open(file)
    except CommandError as e:
        print(f"Error: {e}", file=sys.stderr)
        return 1
    try:
        return shell.run(sql)
    finally:
        shell.close()


def _utf8() -> None:
    """Text out is UTF-8 whatever the console's code page, with \\n at the end of a line
    (CSV writes its own \\r\\n); a character that cannot be written never stops the output."""
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace", newline="\n")
        except (AttributeError, ValueError, io.UnsupportedOperation):
            pass


FLAGS = {
    "bail": ("bail", True),
    "batch": ("interactive", False),
    "interactive": ("interactive", True),
    "echo": ("echo", True),
    "header": ("headers", True),
    "headers": ("headers", True),
    "noheader": ("headers", False),
    "noheaders": ("headers", False),
    "help": ("help", True),
    "h": ("help", True),
    "version": ("version", True),
}
VALUED = {"separator", "nullvalue", "cmd", "memory-budget"}


def _parse(argv: list) -> tuple[dict, Optional[str], list]:
    options: dict = {"cmd": []}
    rest = []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a.startswith("-") and len(a) > 1 and not rest:
            name = a.lstrip("-")
            if name in MODES:
                options["mode"] = name
            elif name in FLAGS:
                key, value = FLAGS[name]
                options[key] = value
            elif name in VALUED:
                if i + 1 >= len(argv):
                    raise Usage(f"{a} needs a value")
                i += 1
                if name == "cmd":
                    options["cmd"].append(argv[i])
                else:
                    options[name] = argv[i]
            else:
                raise Usage(f"unknown option {a}")
        else:
            rest.append(a)
        i += 1
    return options, (rest[0] if rest else None), rest[1:]


# ---- the shell ----


class Shell:
    def __init__(self, options: dict):
        self.db = None
        self.path: Optional[str] = None
        self.temp_dir: Optional[str] = None
        self.memory_budget = options.get("memory-budget")
        self.stdin_tty = _isatty(sys.stdin)
        self.interactive = options.get("interactive", self.stdin_tty)
        self.mode = options.get("mode") or ("table" if _isatty(sys.stdout) else "list")
        self.headers = options.get("headers", False)
        self.separator = options.get("separator", "|")
        self.nullvalue = options.get("nullvalue", "")
        self.shorten = 60
        self.bail = options.get("bail", False)
        self.echo = options.get("echo", False)
        self.timer = False
        self.changes = False
        self.cmd = options.get("cmd", [])
        self.out: TextIO = sys.stdout
        self.out_file: Optional[TextIO] = None
        self.once = False
        self.errors = 0
        self.depth = 0

    # ---- the database ----

    def open(self, path: Optional[str]) -> None:
        import qsql

        self.close()
        if path is None:
            self.temp_dir = tempfile.mkdtemp(prefix="qsql-")
            path = os.path.join(self.temp_dir, "temporary.qsql")
        elif os.path.isfile(path):
            with open(path, "rb") as f:
                if f.read(16) == SQLITE_HEADER:
                    raise CommandError(f"{path} is a SQLite database; bring it over with: qsql import {_arg(path)} {_arg(os.path.splitext(path)[0] + '.qsql')}")
        try:
            self.db = qsql.connect(path, memory_budget=self.memory_budget)
        except Exception as e:
            raise CommandError(f"cannot open {path}: {_message(e)}") from e
        self.path = path

    def close(self) -> None:
        if self.db is not None:
            db, self.db = self.db, None
            db.close()
            del db
        if self.out_file is not None:
            self.out_file.close()
            self.out_file = None
            self.out = sys.stdout
        if self.temp_dir is not None:
            shutil.rmtree(self.temp_dir, ignore_errors=True)
            self.temp_dir = None

    # ---- input ----

    def run(self, sql: list) -> int:
        try:
            for command in self.cmd:
                self.text(command, None)
            if sql:
                for text in sql:
                    self.text(text, None)
            elif self.interactive:
                self.prompt()
            else:
                self.process(self.stdin_reader(), "standard input")
        except Quit as q:
            return q.code
        except KeyboardInterrupt:
            print("Interrupted", file=sys.stderr)
            return 130
        return 1 if self.errors else 0

    def text(self, text: str, where: Optional[str]) -> None:
        """One argument: SQL, or a dot command when it begins with a dot."""
        if text.lstrip().startswith("."):
            for line in text.strip().splitlines():
                self.dot(line.strip(), where, 1)
        else:
            self.sql(text, where, 1)

    def stdin_reader(self) -> Callable[[bool], Optional[str]]:
        stream = io.TextIOWrapper(sys.stdin.buffer, encoding="utf-8-sig", newline=None) if hasattr(sys.stdin, "buffer") else sys.stdin

        def read(_continuing: bool) -> Optional[str]:
            try:
                line = stream.readline()
            except UnicodeDecodeError as e:
                raise CommandError(f"standard input is not UTF-8 ({e.reason} at byte {e.start} of a line)") from e
            return line or None

        read.stream = stream  # type: ignore[attr-defined]
        return read

    def prompt(self) -> None:
        from . import __version__

        print(f"Qsql {__version__}")
        print('Enter ".help" for usage hints.')
        if self.temp_dir is not None:
            print('Connected to a temporary database; ".open FILE" opens a file.')
        reader = self.stdin_reader() if not self.stdin_tty else None

        def read(continuing: bool) -> Optional[str]:
            prompt = "   ...> " if continuing else "qsql> "
            if self.stdin_tty:
                try:
                    return input(prompt) + "\n"
                except EOFError:
                    print()
                    return None
            # a prompt over a pipe: the lines read are shown after it, as at a terminal
            sys.stdout.write(prompt)
            line = reader(continuing)
            if line is None:
                sys.stdout.write("\n")
                return None
            sys.stdout.write(line if line.endswith("\n") else line + "\n")
            sys.stdout.flush()
            return line

        try:
            import readline  # noqa: F401  (line editing where the platform has it)
        except ImportError:
            pass
        self.process(read, None, interactive=True)

    def process(self, read: Callable[[bool], Optional[str]], where: Optional[str], interactive: bool = False) -> None:
        """Lines in, statements and dot commands out, as sqlite3 reads them: a dot command is
        a line of its own outside a statement; a statement runs once a ; ends it (or at the
        end of the input)."""
        buffer: list = []
        start = number = 0
        while True:
            try:
                line = read(bool(buffer))
            except KeyboardInterrupt:
                if not interactive:
                    raise
                print("^C")
                buffer = []
                continue
            except CommandError as e:
                self.error(str(e), where, number + 1)
                return
            if line is None:
                break
            number += 1
            try:
                if not buffer:
                    if line.lstrip().startswith("."):
                        self.dot(line.strip(), where, number)
                        continue
                    if not sqltext.significant(sqltext.tokens(line)):
                        continue
                    start = number
                buffer.append(line)
                if ";" in line:
                    text = "".join(buffer)
                    if sqltext.is_complete(text):
                        buffer = []
                        self.sql(text, where, start)
            except KeyboardInterrupt:
                if not interactive:
                    raise
                print("Interrupted", file=sys.stderr)
                buffer = []
        if buffer and sqltext.significant(sqltext.tokens("".join(buffer))):
            self.sql("".join(buffer), where, start)

    # ---- statements ----

    def sql(self, text: str, where: Optional[str], line: int) -> None:
        for statement, offset in sqltext.split_statements(text):
            if self.echo:
                self.write(statement + "\n")
            started = time.perf_counter()
            try:
                result = self.db.execute(statement)
            except KeyboardInterrupt:
                raise
            except Exception as e:
                self.error(_message(e), where, line + offset - 1)
                return
            if self.timer:
                print(f"Run Time: real {time.perf_counter() - started:.3f}", file=sys.stderr)
            if self.shows(statement, result):
                self.render(result.columns, result.rows)
            elif self.changes and result.columns == ["rows_affected"]:
                self.write(f"changes: {result.rows[0][0]}\n")

    @staticmethod
    def shows(statement: str, result) -> bool:
        if not result.columns:
            return False
        if result.columns in QUIET_COLUMNS:
            words = list(sqltext.words_of(statement))
            return bool(words) and (words[0] in QUERY_WORDS or "RETURNING" in words)
        return True

    def error(self, message: str, where: Optional[str], line: int) -> None:
        self.errors += 1
        place = f"{where}:{line}: " if where else ""
        # what was printed before comes before the error, where both go to one place
        self.out.flush()
        sys.stdout.flush()
        print(f"Error: {place}{message}", file=sys.stderr)
        sys.stderr.flush()
        if self.bail:
            raise Quit(1)

    def write(self, text: str) -> None:
        self.out.write(text)

    # ---- printing rows ----

    def render(self, columns: list, rows: list) -> None:
        mode = self.mode
        if not rows:
            pass  # no row prints nothing, in every mode, as in sqlite3
        elif mode in ("table", "box"):
            self.write(_grid(columns, rows, self.nullvalue, self.shorten, box=mode == "box"))
        elif mode == "markdown":
            self.write(_markdown(columns, rows, self.nullvalue))
        elif mode == "line":
            self.write(_lines(columns, rows, self.nullvalue))
        elif mode == "json":
            self.write(_json(columns, rows))
        elif mode == "csv":
            w = csv.writer(self.out, lineterminator="\r\n")
            if self.headers:
                w.writerow(columns)
            for row in rows:
                w.writerow([_text(v, self.nullvalue) for v in row])
        else:
            sep = "\t" if mode == "tabs" else self.separator
            if self.headers:
                self.write(sep.join(columns) + "\n")
            for row in rows:
                self.write(sep.join(_text(v, self.nullvalue) for v in row) + "\n")
        self.out.flush()
        if self.once:
            self.once = False
            self.set_output(None)

    def set_output(self, path: Optional[str]) -> None:
        if self.out_file is not None:
            self.out_file.close()
            self.out_file = None
        self.out = sys.stdout
        if path is not None:
            try:
                self.out_file = self.out = open(path, "w", encoding="utf-8", newline="")
            except OSError as e:
                raise CommandError(f"cannot write {path}: {e.strerror}") from e

    # ---- dot commands ----

    def dot(self, line: str, where: Optional[str], number: int) -> None:
        if self.echo:
            self.write(line + "\n")
        words = _split(line[1:])
        if not words:
            return
        name, args = words[0].lower(), words[1:]
        command = getattr(self, "dot_" + name.replace("-", "_"), None) if name.isidentifier() else None
        if command is None:
            self.error(f'unknown command ".{name}"; ".help" lists them', where, number)
            return
        try:
            command(args)
        except CommandError as e:
            self.error(str(e), where, number)
        except Quit:
            raise
        except KeyboardInterrupt:
            raise
        except Exception as e:
            self.error(f".{name}: {_message(e)}", where, number)

    @staticmethod
    def _switch(args: list, name: str) -> bool:
        if len(args) != 1 or args[0].lower() not in ("on", "off", "1", "0", "yes", "no"):
            raise CommandError(f"write .{name} on or .{name} off")
        return args[0].lower() in ("on", "1", "yes")

    def dot_help(self, args: list) -> None:
        self.write(HELP + "\n")

    def dot_quit(self, args: list) -> None:
        raise Quit(1 if self.errors and not self.interactive else 0)

    def dot_exit(self, args: list) -> None:
        if args and not args[0].lstrip("-").isdigit():
            raise CommandError("write .exit or .exit CODE")
        raise Quit(int(args[0]) if args else (1 if self.errors and not self.interactive else 0))

    def dot_bail(self, args: list) -> None:
        self.bail = self._switch(args, "bail")

    def dot_echo(self, args: list) -> None:
        self.echo = self._switch(args, "echo")

    def dot_timer(self, args: list) -> None:
        self.timer = self._switch(args, "timer")

    def dot_changes(self, args: list) -> None:
        self.changes = self._switch(args, "changes")

    def dot_headers(self, args: list) -> None:
        self.headers = self._switch(args, "headers")

    dot_header = dot_headers

    def dot_mode(self, args: list) -> None:
        if not args:
            self.write(f"current output mode: {self.mode}\n")
            return
        mode = args[0].lower()
        if mode not in MODES:
            raise CommandError(f"mode {args[0]} is not one of {', '.join(MODES)}")
        self.mode = mode

    def dot_nullvalue(self, args: list) -> None:
        if len(args) != 1:
            raise CommandError("write .nullvalue TEXT")
        self.nullvalue = args[0]

    def dot_separator(self, args: list) -> None:
        if not args:
            raise CommandError("write .separator SEP")
        self.separator = args[0].replace("\\t", "\t").replace("\\n", "\n")

    def dot_shorten(self, args: list) -> None:
        if len(args) != 1 or not (args[0].lower() == "off" or args[0].isdigit()):
            raise CommandError("write .shorten N (columns) or .shorten off")
        self.shorten = 0 if args[0].lower() == "off" else max(int(args[0]), 8)

    def dot_print(self, args: list) -> None:
        self.write(" ".join(args) + "\n")

    def dot_show(self, args: list) -> None:
        settings = [
            ("database", self.path if self.temp_dir is None else "(temporary)"),
            ("mode", self.mode),
            ("headers", "on" if self.headers else "off"),
            ("separator", repr(self.separator)),
            ("nullvalue", repr(self.nullvalue)),
            ("shorten", str(self.shorten) if self.shorten else "off"),
            ("output", "stdout" if self.out_file is None else self.out_file.name),
            ("echo", "on" if self.echo else "off"),
            ("bail", "on" if self.bail else "off"),
            ("timer", "on" if self.timer else "off"),
            ("changes", "on" if self.changes else "off"),
        ]
        for k, v in settings:
            self.write(f"{k:>10}: {v}\n")

    def dot_output(self, args: list) -> None:
        if len(args) > 1:
            raise CommandError("write .output FILE, or .output alone for the screen")
        self.once = False
        self.set_output(args[0] if args else None)

    def dot_once(self, args: list) -> None:
        if len(args) != 1:
            raise CommandError("write .once FILE")
        self.set_output(args[0])
        self.once = True

    def dot_open(self, args: list) -> None:
        if len(args) != 1:
            raise CommandError("write .open FILE")
        self.open(args[0])

    def dot_read(self, args: list) -> None:
        if len(args) != 1:
            raise CommandError("write .read FILE")
        if self.depth > 20:
            raise CommandError(".read within .read goes too deep")
        try:
            stream = open(args[0], encoding="utf-8-sig", newline=None)
        except OSError as e:
            raise CommandError(f"cannot read {args[0]}: {e.strerror}") from e

        def read(_continuing: bool) -> Optional[str]:
            try:
                return stream.readline() or None
            except UnicodeDecodeError as e:
                raise CommandError(f"{args[0]} is not UTF-8 ({e.reason})") from e

        self.depth += 1
        try:
            self.process(read, args[0])
        finally:
            self.depth -= 1
            stream.close()

    # ---- what the database holds ----

    def tables(self) -> list:
        """(name, rows, columns, primary key, indexes, retrieval indexes) of every table."""
        return self.db.execute("SELECT tables()").rows

    def master(self) -> Optional[list]:
        """(type, name, table, sql) of the schema as the engine keeps it, without SQLite's own
        tables; None from an engine without sqlite_master."""
        try:
            rows = self.db.execute("SELECT type, name, tbl_name, sql FROM sqlite_master").rows
        except Exception:
            return None
        return [r for r in rows if not r[1].lower().startswith("sqlite_")]

    def dot_tables(self, args: list) -> None:
        master = self.master()
        if master is None:
            names = [t[0] for t in self.tables()]
        else:
            names = sorted({r[1] for r in master if r[0] in ("table", "view")}, key=lambda n: n.lower())
        self.write(_columns_of([n for n in names if not args or _like(n, args[0])]))

    def dot_indexes(self, args: list) -> None:
        for t in self.tables():
            if args and not sqltext.same_name(t[0], args[0]) and not _like(t[0], args[0]):
                continue
            for ix in t[4]:
                self.write(ix["name"] + "\n")
            for name in t[5]:
                self.write(f"{name} (retrieval index)\n")

    dot_indices = dot_indexes

    def dot_schema(self, args: list) -> None:
        for statement in self.schema(args[0] if args else None):
            self.write(statement + "\n")

    def schema(self, pattern: Optional[str]) -> list:
        """CREATE statements: as the engine keeps them (sqlite_master), or, from an engine
        without that, made from what `tables()` says of each table."""
        tables = self.tables()
        master = self.master()
        out = []
        if master is not None:
            for kind, name, table, sql in master:
                if sql and (pattern is None or _like(table, pattern) or _like(name, pattern)):
                    out.append(_statement(sql))
        else:
            for name, _rows, columns, pk, indexes, _retrieval in tables:
                if pattern is not None and not _like(name, pattern):
                    continue
                out.append(_create_table(name, columns, pk))
                out += [_create_index(name, ix) for ix in indexes]
        for name, *_x, retrieval in tables:
            if pattern is None or _like(name, pattern):
                out += [f"-- retrieval index {quote(r)} on {quote(name)}: its CREATE RETRIEVAL INDEX statement is not shown (this engine does not report it)" for r in retrieval]
        return out

    def dot_dump(self, args: list) -> None:
        """The tables (or those named) as SQL: CREATE statements, their rows, then indexes,
        views and triggers, so that .read of it in an empty database makes the same one."""
        from . import __version__
        from .sqlite_import import capabilities, pages

        def wanted(name: str) -> bool:
            return not args or any(sqltext.same_name(name, a) or _like(name, a) for a in args)

        tables = [t for t in self.tables() if wanted(t[0])]
        master = self.master()
        caps = capabilities() if master is not None else {}
        lost = [f"{r} (on {t[0]})" for t in tables for r in t[5]]
        self.write(f"-- qsql {__version__} .dump\n")
        if caps.get("foreign_keys_pragma"):
            # rows go in table by table: a row may come before the one it refers to
            self.write("PRAGMA foreign_keys = OFF;\n")
        self.write("BEGIN;\n")
        made = {}
        if master is not None:
            made = {name.lower(): sql for kind, name, table, sql in master if kind == "table" and sql}
        else:
            self.write("-- DEFAULT values are not in this dump: this engine does not report them\n")
        for name, _rows, columns, pk, _indexes, _retrieval in tables:
            self.write((_statement(made[name.lower()]) if name.lower() in made else _create_table(name, columns, pk)) + "\n")
            # generated columns are computed again, not written
            stored = [c for c in columns if c["name"].lower() not in self.generated(name)]
            names = [c["name"] for c in stored]
            types = [c["type"].upper() for c in stored]
            rowid = not pk and caps.get("rowid_insert")
            head = f"INSERT INTO {quote(name)} ({', '.join((['rowid'] if rowid else []) + [quote(n) for n in names])}) VALUES ("
            for row in pages(self.db, name, (["rowid"] if rowid else []) + names, list(pk) or ["rowid"]):
                values = [_literal(v, "INTEGER") for v in row[:1]] if rowid else []
                values += [_literal(v, t) for v, t in zip(row[1:] if rowid else row, types)]
                self.write(head + ", ".join(values) + ");\n")
        if master is not None and any(r[1] == "sqlite_sequence" for r in self.db.execute("SELECT type, name FROM sqlite_master").rows):
            sequence = [r for r in self.db.execute("SELECT name, seq FROM sqlite_sequence").rows if wanted(r[0])]
            for name, seq in sequence:
                # the rows above moved it to their highest number; SQLite's may be higher
                self.write(f"DELETE FROM sqlite_sequence WHERE name = {sqltext.literal(name)};\n")
                self.write(f"INSERT INTO sqlite_sequence (name, seq) VALUES ({sqltext.literal(name)}, {int(seq)});\n")
        if master is not None:
            for kind, name, table, sql in master:
                if kind in ("index", "view", "trigger") and sql and (kind == "view" and wanted(name) or kind != "view" and wanted(table)):
                    self.write(_statement(sql) + "\n")
        else:
            for name, _rows, _columns, _pk, indexes, _r in tables:
                self.write("".join(_create_index(name, ix) + "\n" for ix in indexes))
        for r in lost:
            self.write(f"-- retrieval index {r} is not in this dump: make it again with CREATE RETRIEVAL INDEX\n")
        self.write("COMMIT;\n")
        if caps.get("foreign_keys_pragma"):
            self.write("PRAGMA foreign_keys = ON;\n")
        self.out.flush()
        if lost:
            print(f"note: .dump: {len(lost)} retrieval index(es) are not in the dump: " + ", ".join(lost), file=sys.stderr)

    def generated(self, table: str) -> set:
        """The names (lower case) of the columns of `table` the engine computes."""
        try:
            return {r[1].lower() for r in self.db.execute(f"PRAGMA table_xinfo({quote(table)})").rows if r[6] in (2, 3)}
        except Exception:
            return set()

    def dot_backup(self, args: list) -> None:
        import qsql

        if len(args) == 2 and args[0] == "main":
            args = args[1:]
        if len(args) != 1:
            raise CommandError("write .backup FILE")
        target = args[0]
        if os.path.abspath(target) == os.path.abspath(self.path):
            raise CommandError("the backup cannot be the database itself")
        if self.db.in_transaction:
            raise CommandError("a transaction is open: COMMIT or ROLLBACK first")
        # (an older backup stays until the new one is whole)
        written = f"{target}.partial"
        with contextlib.suppress(FileNotFoundError):
            os.remove(written)
        self.db.backup(written)
        with qsql.connect(written, memory_budget="64M") as copy:
            copy.execute("SELECT tables()")
        os.replace(written, target)

    def dot_import(self, args: list) -> None:
        skip = 0
        files = []
        i = 0
        while i < len(args):
            a = args[i]
            if a in ("--csv", "-csv"):
                pass
            elif a in ("--skip", "-skip") and i + 1 < len(args) and args[i + 1].isdigit():
                skip = int(args[i + 1])
                i += 1
            elif a.startswith("-") and len(a) > 1:
                raise CommandError(f".import: unknown option {a}")
            else:
                files.append(a)
            i += 1
        if len(files) != 2:
            raise CommandError("write .import [--skip N] FILE TABLE")
        path, table = files
        try:
            with open(path, encoding="utf-8-sig", newline="") as f:
                records = list(csv.reader(f))
        except OSError as e:
            raise CommandError(f"cannot read {path}: {e.strerror}") from e
        except UnicodeDecodeError as e:
            raise CommandError(f"{path} is not UTF-8 ({e.reason})") from e
        records = records[skip:]
        existing = next((t for t in self.tables() if sqltext.same_name(t[0], table)), None)
        first_line = skip + 1
        if existing is None:
            if not records:
                raise CommandError(f"{path} is empty: no names for the columns of {table}")
            names, records = records[0], records[1:]
            first_line += 1
            if any(not n for n in names) or len({n.lower() for n in names}) != len(names):
                raise CommandError(f"{path}: the first row must name every column once: {names}")
            types = [_csv_type([r[i] if i < len(r) else "" for r in records]) for i in range(len(names))]
            self.db.execute(f"CREATE TABLE {quote(table)} ({', '.join(f'{quote(n)} {t}' for n, t in zip(names, types))})")
            if self.interactive:
                print(f"made table {table} ({', '.join(f'{n} {t}' for n, t in zip(names, types))})", file=sys.stderr)
            table_name = table
        else:
            table_name = existing[0]
            names = [c["name"] for c in existing[2]]
            types = [c["type"].upper() for c in existing[2]]
        rows = []
        for n, record in enumerate(records):
            if len(record) != len(names):
                raise CommandError(f"{path}:{first_line + n}: {len(record)} value(s) for {len(names)} column(s); nothing was imported")
            try:
                rows.append([_from_csv(v, t) for v, t in zip(record, types)])
            except ValueError as e:
                raise CommandError(f"{path}:{first_line + n}: {e}; nothing was imported") from e
        per = max(1, min(200, 2000 // max(len(names), 1)))
        head = f"INSERT INTO {quote(table_name)} ({', '.join(quote(n) for n in names)}) VALUES "
        one = "(" + ", ".join("?" * len(names)) + ")"
        try:
            with self.db.transaction():
                for k in range(0, len(rows), per):
                    chunk = rows[k : k + per]
                    self.db.execute(head + ", ".join([one] * len(chunk)), [v for r in chunk for v in r])
        except Exception as e:
            if existing is None:
                self.db.execute(f"DROP TABLE IF EXISTS {quote(table_name)}")
            raise CommandError(f".import {path}: {_message(e)}; nothing was imported") from e


# ---- values as text ----


def _message(e: BaseException) -> str:
    text = str(e)
    for prefix in ("invalid input: sql: ", "invalid input: "):
        if text.startswith(prefix):
            return text[len(prefix) :]
    return text


def _isatty(stream) -> bool:
    try:
        return stream is not None and stream.isatty()
    except (AttributeError, ValueError):
        return False


def _arg(path: str) -> str:
    return f'"{path}"' if any(c.isspace() for c in path) else path


def _split(text: str) -> list:
    """The words of a dot command; quotes ("..." or '...') hold spaces. Backslashes stay as
    they are (they are in Windows paths)."""
    words, word, quote_char, had = [], [], None, False
    for ch in text:
        if quote_char:
            if ch == quote_char:
                quote_char = None
            else:
                word.append(ch)
        elif ch in "\"'":
            quote_char, had = ch, True
        elif ch.isspace():
            if word or had:
                words.append("".join(word))
            word, had = [], False
        else:
            word.append(ch)
    if word or had:
        words.append("".join(word))
    return words


def _like(name: str, pattern: str) -> bool:
    """LIKE as SQL has it: % any text, _ one character, ASCII letters without case."""
    import re

    rx = "".join(".*" if c == "%" else "." if c == "_" else re.escape(c) for c in pattern)
    return re.fullmatch(rx, name, re.IGNORECASE | re.DOTALL) is not None


def _f32(x: float) -> Optional[str]:
    """The shortest digits of a float32 number, or None when x is no float32."""
    if not math.isfinite(x):
        return None
    try:
        if struct.unpack("<f", struct.pack("<f", x))[0] != x:
            return None
    except OverflowError:
        return None
    for digits in range(6, 10):
        text = f"{x:.{digits}g}"
        if struct.unpack("<f", struct.pack("<f", float(text)))[0] == x:
            break
    return text if any(c in text for c in ".en") else text + ".0"


def _number(x: float) -> str:
    if math.isinf(x):
        return "inf" if x > 0 else "-inf"
    return repr(x)


def _vector_text(v: list) -> str:
    return "[" + ", ".join(_f32(x) or _number(x) for x in v) + "]"


def _is_vector(v: Any) -> bool:
    return isinstance(v, list) and bool(v) and all(type(x) is float for x in v)


def _text(v: Any, null: str) -> str:
    """A value as list, csv, line and markdown modes print it."""
    if v is None:
        return null
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, float):
        return _number(v)
    if isinstance(v, str):
        return v
    if isinstance(v, (bytes, bytearray, memoryview)):
        return "x'" + bytes(v).hex() + "'"
    if _is_vector(v):
        return _vector_text(v)
    return json.dumps(v, ensure_ascii=False, separators=(",", ":"))


def _cell(v: Any, null: str, width: int) -> str:
    """A value as table and box modes show it: on one line, and no wider than `width`
    columns (0: as wide as it is)."""
    if _is_vector(v) and width and len(v) > 4:
        head = ", ".join(_f32(x) or _number(x) for x in v[:3])
        return _cut(f"[{head}, ... ({len(v)})]", width)
    text = _text(v, null)
    if any(ord(c) < 32 or c == "\x7f" for c in text):
        text = "".join({"\n": "\\n", "\r": "\\r", "\t": "\\t"}.get(c, f"\\x{ord(c):02x}") if (ord(c) < 32 or c == "\x7f") else c for c in text)
    return _cut(text, width) if width else text


def _cut(text: str, width: int) -> str:
    if _width(text) <= width:
        return text
    out, w = [], 0
    for ch in text:
        cw = _width(ch)
        if w + cw > width - 3:
            break
        out.append(ch)
        w += cw
    return "".join(out) + "..."


def _grid(columns: list, rows: list, null: str, shorten: int, box: bool) -> str:
    cells = [[_cell(v, null, shorten) for v in row] for row in rows]
    heads = [_cut(c, shorten) if shorten else c for c in columns]
    widths = [max([_width(h)] + [_width(r[i]) for r in cells]) for i, h in enumerate(heads)]
    numeric = [bool(rows) and all(isinstance(r[i], (int, float)) and not isinstance(r[i], bool) for r in rows if r[i] is not None) and any(r[i] is not None for r in rows) for i in range(len(columns))]
    if box:
        top, mid, bottom, bar = ("┌", "┬", "┐"), ("├", "┼", "┤"), ("└", "┴", "┘"), "│"
        line = "─"
    else:
        top = mid = bottom = ("+", "+", "+")
        bar, line = "|", "-"

    def rule(ends):
        return ends[0] + ends[1].join(line * (w + 2) for w in widths) + ends[2] + "\n"

    def row_text(values, align):
        return bar + bar.join(f" {_pad(v, w, right)} " for v, w, right in zip(values, widths, align)) + bar + "\n"

    out = [rule(top), row_text(heads, [False] * len(heads)), rule(mid)]
    out += [row_text(r, numeric) for r in cells]
    out.append(rule(bottom))
    return "".join(out)


def _markdown(columns: list, rows: list, null: str) -> str:
    def md(v):
        return _text(v, null).replace("|", "\\|").replace("\r\n", "<br>").replace("\n", "<br>")

    cells = [[md(v) for v in row] for row in rows]
    heads = [c.replace("|", "\\|") for c in columns]
    widths = [max([3, _width(h)] + [_width(r[i]) for r in cells]) for i, h in enumerate(heads)]
    out = ["| " + " | ".join(_pad(h, w) for h, w in zip(heads, widths)) + " |\n"]
    out.append("|" + "|".join("-" * (w + 2) for w in widths) + "|\n")
    out += ["| " + " | ".join(_pad(v, w) for v, w in zip(r, widths)) + " |\n" for r in cells]
    return "".join(out)


def _lines(columns: list, rows: list, null: str) -> str:
    width = max((_width(c) for c in columns), default=0)
    out = []
    for n, row in enumerate(rows):
        if n:
            out.append("\n")
        out += [f"{_pad(c, width, right=True)} = {_text(v, null)}\n" for c, v in zip(columns, row)]
    return "".join(out)


def _json_value(v: Any) -> str:
    if isinstance(v, float) and math.isinf(v):
        return "1e999" if v > 0 else "-1e999"
    if isinstance(v, float) and math.isnan(v):
        return "null"
    if isinstance(v, (bytes, bytearray, memoryview)):
        return json.dumps("x'" + bytes(v).hex() + "'")
    if _is_vector(v):
        return _vector_text(v).replace(" ", "")
    return json.dumps(v, ensure_ascii=False, separators=(",", ":"))


def _json(columns: list, rows: list) -> str:
    if not rows:
        return ""
    names = [json.dumps(c, ensure_ascii=False) for c in columns]
    objects = ["{" + ",".join(f"{n}:{_json_value(v)}" for n, v in zip(names, row)) + "}" for row in rows]
    return "[" + ",\n".join(objects) + "]\n"


def _columns_of(names: list, width: int = 80) -> str:
    """Names in columns across the line, as sqlite3's .tables prints them."""
    if not names:
        return ""
    col = max(_width(n) for n in names) + 2
    per = max(1, width // col)
    lines = []
    for i in range(0, len(names), per):
        part = names[i : i + per]
        lines.append("".join(_pad(n, col) for n in part[:-1]) + part[-1])
    return "\n".join(lines) + "\n"


# ---- schema and dump ----


def _create_table(name: str, columns: list, pk: list) -> str:
    defs = []
    single = len(pk) == 1
    for c in columns:
        d = quote(c["name"]) + (f" {c['type']}" if c.get("type") else "")
        if single and c["name"] == pk[0]:
            d += " PRIMARY KEY"
        elif c.get("not_null"):
            d += " NOT NULL"
        defs.append(d)
    if len(pk) > 1:
        defs.append(f"PRIMARY KEY ({', '.join(quote(n) for n in pk)})")
    return f"CREATE TABLE {quote(name)} ({', '.join(defs)});"


def _statement(sql: str) -> str:
    """A statement of sqlite_master as one ends in a script."""
    sql = sql.strip()
    return sql if sql.endswith(";") else sql + ";"


def _create_index(table: str, ix: dict) -> str:
    name = ix["name"]
    if name.lower().startswith("sqlite_"):
        # the index of a UNIQUE constraint: names beginning with sqlite_ are the engine's own
        name = f"{table}_{'_'.join(ix['columns'])}_key"
    return f"CREATE {'UNIQUE ' if ix['unique'] else ''}INDEX {quote(name)} ON {quote(table)} ({', '.join(quote(c) for c in ix['columns'])});"


def _literal(v: Any, kind: str) -> str:
    """A value as SQL that gives it back in a column of this type."""
    if v is not None and kind == "JSON":
        return "'" + json.dumps(v, ensure_ascii=False, separators=(",", ":")).replace("'", "''") + "'"
    if _is_vector(v) and all(_f32(x) for x in v):
        # the shortest digits that give the same float32 back
        return _vector_text(v)
    return sqltext.literal(v)


# ---- .import ----


_INT = None
_REAL = None


def _is_int(s: str) -> bool:
    """Digits with an optional sign, and no leading zero (007 is a code, not a number)."""
    import re

    global _INT
    _INT = _INT or re.compile(r"[+-]?(0|[1-9][0-9]*)")
    return _INT.fullmatch(s) is not None and -(2**63) <= int(s) < 2**63


def _is_real(s: str) -> bool:
    """A decimal number (1.5, -.5, 2e10), with no leading zero before other digits."""
    import re

    global _REAL
    _REAL = _REAL or re.compile(r"[+-]?(0|[1-9][0-9]*)?(\.[0-9]*)?([eE][+-]?[0-9]+)?")
    m = _REAL.fullmatch(s)
    return m is not None and any(ch.isdigit() for ch in (m.group(1) or "") + (m.group(2) or ""))


def _csv_type(values: list) -> str:
    """The type of a new column: INTEGER or REAL when every value that is not empty is one
    (a number written with a leading zero, like 007, stays TEXT), else TEXT."""
    present = [v for v in values if v != ""]
    if present and all(_is_int(v) for v in present):
        return "INTEGER"
    if present and all(_is_int(v) or _is_real(v) for v in present):
        return "REAL"
    return "TEXT"


def _from_csv(v: str, kind: str) -> Any:
    k = kind.upper()
    if k == "TEXT" or k.startswith("VARCHAR") or k.startswith("CHAR"):
        return v
    if v == "":
        return None
    if k == "INTEGER":
        if not _is_int(v.strip()):
            raise ValueError(f"{v!r} is not an integer")
        return int(v)
    if k == "REAL":
        if not (_is_int(v.strip()) or _is_real(v.strip())):
            raise ValueError(f"{v!r} is not a number")
        return float(v)
    if k == "BOOLEAN":
        low = v.strip().lower()
        if low in ("1", "true", "t", "yes"):
            return True
        if low in ("0", "false", "f", "no"):
            return False
        raise ValueError(f"{v!r} is not true or false")
    if k == "BLOB":
        return v.encode("utf-8")
    if k.startswith("VECTOR"):
        try:
            xs = json.loads(v)
        except ValueError:
            raise ValueError(f"{v!r} is not a list of numbers") from None
        return xs
    return v


# ---- qsql import ----


def _import_command(argv: list) -> int:
    from .sqlite_import import ImportFailed, import_sqlite

    files, types = [], {}
    options = {"overwrite": False, "quiet": False, "strict": False, "report": None, "budget": None, "renumber": False}
    i = 0
    try:
        while i < len(argv):
            a = argv[i]
            if a in ("-h", "--help", "-help"):
                print(IMPORT_USAGE)
                return 0
            if a in ("--overwrite", "-f", "--force"):
                options["overwrite"] = True
            elif a in ("--quiet", "-q"):
                options["quiet"] = True
            elif a == "--strict":
                options["strict"] = True
            elif a == "--renumber-rowids":
                options["renumber"] = True
            elif a in ("--type", "--report", "--memory-budget") or a.startswith(("--type=", "--report=", "--memory-budget=")):
                name, _, value = a.partition("=")
                if not _:
                    if i + 1 >= len(argv):
                        raise Usage(f"{a} needs a value")
                    i += 1
                    value = argv[i]
                if name == "--type":
                    column, eq, kind = value.rpartition("=")
                    if not eq or not column or not kind:
                        raise Usage(f"--type {value}: write --type TABLE.COLUMN=TYPE")
                    types[column] = kind
                elif name == "--report":
                    options["report"] = value
                else:
                    options["budget"] = value
            elif a.startswith("-") and len(a) > 1:
                raise Usage(f"unknown option {a}")
            else:
                files.append(a)
            i += 1
        if len(files) != 2:
            raise Usage("write qsql import OLD.sqlite NEW.qsql")
    except Usage as e:
        print(f"qsql import: {e}", file=sys.stderr)
        print('Use "qsql import --help" for the options.', file=sys.stderr)
        return 2
    source, target = files
    progress = _Progress(enabled=not options["quiet"] and _isatty(sys.stderr))
    try:
        budget = {"memory_budget": options["budget"]} if options["budget"] else {}
        report = import_sqlite(source, target, overwrite=options["overwrite"], column_types=types, keep_rowids=not options["renumber"], progress=progress, **budget)
    except ImportFailed as e:
        progress.clear()
        print(f"qsql import: {e}", file=sys.stderr)
        print(f"qsql import: nothing was written under {target}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        progress.clear()
        print(f"qsql import: interrupted; nothing was written under {target}", file=sys.stderr)
        return 130
    except Exception as e:  # noqa: BLE001
        progress.clear()
        print(f"qsql import: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    progress.clear()
    print(report.text(timing=True))
    if options["report"]:
        with open(options["report"], "w", encoding="utf-8") as f:
            json.dump(report.as_dict(), f, ensure_ascii=False, indent=1)
    return 3 if options["strict"] and not report.exact else 0


class _Progress:
    """One line on the terminal, written over as an import goes on."""

    WORDS = {"copy": "copying", "verify": "verifying"}

    def __init__(self, enabled: bool):
        self.enabled = enabled
        self.shown = 0
        self.started = time.perf_counter()

    def __call__(self, table: str, phase: str, done: int, total: int) -> None:
        if not self.enabled:
            return
        if phase == "verify":
            done, total = done // 2, total // 2
        line = f"{table}: {self.WORDS.get(phase, phase)} {done:,} of {total:,} rows  ({time.perf_counter() - self.started:.0f} s)"
        sys.stderr.write("\r" + _pad(line, self.shown))
        sys.stderr.flush()
        self.shown = max(self.shown, _width(line))

    def clear(self) -> None:
        if self.enabled and self.shown:
            sys.stderr.write("\r" + " " * self.shown + "\r")
            sys.stderr.flush()
            self.shown = 0
