"""What every run of these tests says of itself."""

import sqlite3
import time


def pytest_report_header(config):
    # several tests compare with the sqlite3 of the Python that runs them, and SQLite differs
    # between its versions; two read the machine's time zone
    import qsql

    return f"qsql {qsql.__version__}; sqlite3 has SQLite {sqlite3.sqlite_version}; time zone {time.strftime('%z')}"
