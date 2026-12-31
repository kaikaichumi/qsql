"""'localtime' and 'utc' beside sqlite3, under the machine's own time zone and under others.

    python local_time.py [MOMENTS] [SEED]

Each zone is a child process with `TZ` set (the C library reads it once): on Windows in the
form `EST5EDT`, a name of three letters and the hours behind UTC (of `AEST-10AEDT` it reads
`AES` and no hours: UTC with summer time), elsewhere by the name of the zone. The script
holds the hours each zone is ahead of UTC against what it was meant to be, so a `TZ` that
was read as something else is `BAD`. A child asks `qsql.dbapi2` and `sqlite3`
about the same moments (the hours summer time leaves out and has twice, the ends of what the
C library is asked about, the 29th of February that 1900 and 2100 do not have, and MOMENTS
drawn from the years 1 to 9998) and prints what differs. Ends in `BAD: []`.

Qsql answers as SQLite 3.55 does: run it with an interpreter of that version first. Up to
3.53 SQLite wrote two things otherwise, which the script rewrites before it compares and
counts apart (`by version`): a 29th of February in a year that has none (3.55: the 1st of
March) and a year before 1 with fewer than four digits.

What it leaves out, because Qsql answers NULL there on purpose: the first and the last day
there is (day number 0, 9999-12-31), where a local time or a step leaves the range and
SQLite goes on from 2000-01-01 or from the year 0.
"""
import ast
import os
import random
import re
import sqlite3
import subprocess
import sys


def as_sqlite_does_now(answer):
    """A date as SQLite 3.55 writes it, made of what an older one answers (the rewriting of
    `_as_sqlite_does_now` in engine/crates/qsql-py/tests/test_dbapi2.py, and a year in the
    middle of a text)."""
    if not isinstance(answer, str):
        return answer
    day = re.match(r"(-?\d+)-02-29(.*)", answer, re.S)
    if day and (int(day[1]) % 4 != 0 or int(day[1]) % 400 in (100, 200, 300)):
        answer = f"{day[1]}-03-01{day[2]}"
    # (a year before 1, at the start or after a space: `%G` in the middle of a strftime)
    return re.sub(r"(^| )-(\d{1,3})-", lambda m: f"{m[1]}-{int(m[2]):04d}-", answer)

QUERIES = ["datetime(?, 'localtime')", "datetime(?, 'utc')", "julianday(?, 'utc')", "julianday(?, 'localtime')", "datetime(?, 'utc', 'localtime')",
           "datetime(?, 'localtime', 'utc')", "strftime('%s', ?, 'utc')", "date(?, '+1 month', 'utc')", "datetime(?, 'localtime', '+1 day', 'utc')",
           "strftime('%Y-%m-%d %H:%M:%f', ?, 'subsec', 'localtime')", "date(?, 'localtime', 'start of month')", "datetime(?, 'localtime', 'localtime')",
           "date(?, 'localtime', '+1 month')", "datetime(?, 'localtime', 'weekday 0')", "datetime(?, 'localtime', 'floor')", "strftime('%j %w %W %u %G-%V', ?, 'localtime')",
           "datetime(?, 'localtime', '-1 year', 'ceiling')", "unixepoch(?, 'localtime')", "time(?, 'utc', '+90 minutes')"]
MOMENTS = ["2024-01-15 10:20:30", "2024-07-15 23:59:59", "2024-03-10 02:30:00", "2024-03-31 01:30:00", "2024-11-03 01:30:00", "2024-10-27 02:30:00", "1999-12-31 23:00:00",
           "2024-03-15 24:00", "1900-03-01 00:00:00", "1900-02-28 23:30:00", "2100-02-28 23:59:59.999", "2100-03-01 03:00:00", "0801-01-01", "0001-01-02 00:00:00",
           "1969-12-31 23:59:59", "1970-01-01 00:00:00", "2038-01-17 23:59:59", "2038-01-18 00:00:00", "2038-01-18 00:00:01", "2040-03-11 07:30:00", "2040-04-01 12:00:00",
           "1965-04-10 12:00:00", "1946-07-04 12:00:00.123", "9998-12-31 20:00:00", 2460000.5, 2440587.5, 2440587.4, 2465442.5, 2465443.5, 1721425.5, 1721426.25, 5, 1000.5]


def child(count: int, seed: int) -> None:
    from qsql import dbapi2

    r = random.Random(seed)
    lite, mine = sqlite3.connect(":memory:"), dbapi2.connect(":memory:")
    moments = list(MOMENTS)
    for _ in range(count):
        y = r.choice([r.randint(1, 9998), r.randint(1890, 2110), r.randint(1960, 2045)])
        text = f"{y:04d}-{r.randint(1, 12):02d}-{r.randint(1, 28):02d} {r.randint(0, 23):02d}:{r.randint(0, 59):02d}:{r.randint(0, 59):02d}"
        moments.append(r.choice([text, text, text + f".{r.randint(0, 999):03d}", round(r.uniform(2, 5373483), r.choice([0, 1, 5]))]))
    differ, by_version = [], 0
    for m in moments:
        for sql in QUERIES:
            a, b = (c.execute("SELECT " + sql, (m,)).fetchone()[0] for c in (lite, mine))
            if a != b and sqlite3.sqlite_version_info < (3, 54) and as_sqlite_does_now(a) == b:
                by_version += 1
            elif a != b:
                differ.append((sql, m, a, b))
    ahead = [lite.execute("SELECT round((julianday(?, 'localtime') - julianday(?)) * 24, 2)", (d, d)).fetchone()[0] for d in ("2024-01-15 12:00:00", "2024-07-15 12:00:00")]
    print(repr((ahead, len(moments) * len(QUERIES), differ[:6], len(differ), by_version)))


def main() -> None:
    count = int(sys.argv[1]) if len(sys.argv) > 1 else 3000
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else 1
    windows = os.name == "nt"
    # A zone, and the hours it is ahead of UTC in January and in July: a `TZ` the C library
    # does not read as it was meant gives other hours, and the same answers on both sides.
    zones = [(None, None)] + ([("EST5EDT", [-5.0, -4.0]), ("CET-1CEST", [1.0, 2.0]), ("NST3:30NDT", [-3.5, -2.5]), ("AES-10AED", [10.0, 11.0]), ("NPT-5:45", [5.75, 5.75]), ("UTC0", [0.0, 0.0])] if windows else
                              [("America/New_York", [-5.0, -4.0]), ("Europe/Berlin", [1.0, 2.0]), ("America/St_Johns", [-3.5, -2.5]), ("Australia/Sydney", [11.0, 10.0]), ("Asia/Kathmandu", [5.75, 5.75]), ("UTC", [0.0, 0.0])])
    bad = []
    print(f"sqlite3 {sqlite3.sqlite_version}")
    for zone, hours in zones:
        env = {k: v for k, v in os.environ.items() if k != "TZ"}
        if zone:
            env["TZ"] = zone
        p = subprocess.run([sys.executable, "-X", "utf8", __file__, "--child", str(count), str(seed)], env=env, capture_output=True, text=True, timeout=1800)
        name = zone or "the machine's own zone"
        if p.returncode != 0:
            bad.append((name, p.stderr[-600:]))
            continue
        ahead, answers, differ, n, by_version = ast.literal_eval(p.stdout.strip().splitlines()[-1])
        meant = hours is None or ahead == hours
        print(f"{'ok ' if n == 0 and meant else 'BAD'} {name}: {ahead[0]} hours ahead of UTC in January, {ahead[1]} in July; {answers} answers, {n} differ{f' ({by_version} more as this older SQLite writes them)' if by_version else ''}")
        for row in differ:
            print("      ", row)
        if n:
            bad.append((name, n))
        if not meant:
            bad.append((name, f"read as {ahead} hours ahead of UTC, not {hours}"))
    print("BAD:", bad)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--child":
        child(int(sys.argv[2]), int(sys.argv[3]))
    else:
        main()
