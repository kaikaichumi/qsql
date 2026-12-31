//! Qsql's SQL against SQLite's answers. Every file in tests/sql is a list of statements, each
//! with what SQLite answered to it; harness/scripts/sql_golden.py runs them on SQLite and
//! writes the answers, so they come from SQLite and never from here (its doc describes the
//! format). Each file runs on a new database and has to give the same answers, and runs again
//! with the database closed and opened before each block (a `## heading`): by turns as a clean
//! close leaves it, as a process killed after its commits leaves it (the log is replayed), and
//! after a checkpoint, so that every answer read back from the file is checked as well.
//!
//! Where Qsql answers otherwise on purpose the file says why and what Qsql answers
//! (`---- qsql meant: ...`), and that answer is wanted. A difference that is a defect not fixed
//! yet is marked `---- qsql known: ...`: it is reported and does not fail the test, and once
//! Qsql answers as SQLite does the test fails until the mark is taken away, so that the file
//! keeps saying what is still different.
//!
//! `QSQL_SQL_TEST=json cargo test -p qsql-core --test sql_golden -- --nocapture` runs the files
//! whose names contain `json` and prints the known differences too.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use qsql_core::sql::Session;
use qsql_core::store::io::{Io, MemIo, SimIo};
use qsql_core::*;

#[derive(Clone, Debug)]
enum V {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Clone, Debug)]
enum Answer {
    Ok,
    Changes(u64),
    Rows(Vec<Vec<V>>),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Meant,
    Known,
}

struct Record {
    line: usize,
    /// The block it is in: a reopening may come before the first record of a block.
    block: usize,
    sql: String,
    sqlite: Option<Answer>,
    qsql: Option<(Mark, String, Answer)>,
}

fn same_value(a: &V, b: &V) -> bool {
    match (a, b) {
        (V::Null, V::Null) => true,
        (V::Int(a), V::Int(b)) => a == b,
        // (the last bits of a function of reals may differ between two libraries of mathematics)
        (V::Real(a), V::Real(b)) => a == b || (a.is_nan() && b.is_nan()) || (a - b).abs() <= 1e-13 * a.abs().max(b.abs()),
        (V::Text(a), V::Text(b)) => a == b,
        (V::Blob(a), V::Blob(b)) => a == b,
        _ => false,
    }
}

fn order_key(v: &V) -> (u8, f64, &[u8]) {
    match v {
        V::Null => (0, 0.0, &[]),
        V::Int(i) => (1, *i as f64, &[]),
        V::Real(f) => (1, *f, &[]),
        V::Text(s) => (2, 0.0, s.as_bytes()),
        V::Blob(b) => (3, 0.0, b),
    }
}

fn sorted(rows: &[Vec<V>]) -> Vec<Vec<V>> {
    let mut rows = rows.to_vec();
    rows.sort_by(|a, b| {
        let (a, b): (Vec<_>, Vec<_>) = (a.iter().map(order_key).collect(), b.iter().map(order_key).collect());
        a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

fn same_rows(a: &[Vec<V>], b: &[Vec<V>], ordered: bool) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let (a, b) = if ordered { (a.to_vec(), b.to_vec()) } else { (sorted(a), sorted(b)) };
    a.iter().zip(&b).all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_value(p, q)))
}

/// Whether a statement fixes the order of its rows: an ORDER BY outside parentheses (one in
/// a subquery, a window or an aggregate does not).
fn ordered(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    let b = upper.as_bytes();
    let (mut depth, mut i) = (0i32, 0);
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'[' => {
                while i < b.len() && b[i] != b']' {
                    i += 1;
                }
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'O' if depth == 0 && upper[i..].starts_with("ORDER") && (i == 0 || !b[i - 1].is_ascii_alphanumeric()) => {
                let rest = upper[i + 5..].trim_start();
                if rest.starts_with("BY") && rest.len() < upper.len() - i - 5 {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn parse_values(line: &str) -> Result<Vec<V>, String> {
    let b = line.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b' ' {
            i += 1;
            continue;
        }
        let start = i;
        if b[i] == b'"' {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            let text: String = serde_json::from_str(line.get(start..=i).ok_or("a text without its end")?).map_err(|e| e.to_string())?;
            out.push(V::Text(text));
            i += 1;
            continue;
        }
        while i < b.len() && b[i] != b' ' {
            i += 1;
        }
        let token = &line[start..i];
        out.push(if token == "NULL" {
            V::Null
        } else if let Some(hex) = token.strip_prefix("x'").and_then(|t| t.strip_suffix('\'')) {
            V::Blob((0..hex.len()).step_by(2).map(|k| u8::from_str_radix(&hex[k..k + 2], 16)).collect::<Result<_, _>>().map_err(|e| e.to_string())?)
        } else if let Ok(n) = token.parse::<i64>() {
            V::Int(n)
        } else if let Ok(f) = token.parse::<f64>() {
            V::Real(f)
        } else {
            return Err(format!("not a value: {token}"));
        });
    }
    Ok(out)
}

fn parse_answer(lines: &[&str]) -> Result<Answer, String> {
    if let [one] = lines {
        if *one == "ok" {
            return Ok(Answer::Ok);
        }
        if let Some(n) = one.strip_prefix("changes ") {
            return n.parse().map(Answer::Changes).map_err(|e| e.to_string());
        }
        if let Some(m) = one.strip_prefix("error: ") {
            return Ok(Answer::Error(m.to_string()));
        }
    }
    lines.iter().map(|l| parse_values(l)).collect::<Result<_, _>>().map(Answer::Rows)
}

fn parse_file(text: &str) -> Result<Vec<Record>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let (mut out, mut block, mut i) = (Vec::new(), 0, 0);
    let blank = |l: &str| l.trim().is_empty();
    while i < lines.len() {
        let line = lines[i];
        if blank(line) || line.starts_with('#') {
            if line.starts_with("##") {
                block += 1;
            }
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut sql = Vec::new();
        while i < lines.len() && !blank(lines[i]) && !lines[i].starts_with("----") {
            sql.push(lines[i]);
            i += 1;
        }
        let section = |i: &mut usize| {
            *i += 1;
            let from = *i;
            while *i < lines.len() && !blank(lines[*i]) && !lines[*i].starts_with("----") {
                *i += 1;
            }
            parse_answer(&lines[from..*i]).map_err(|e| format!("line {}: {e}", from + 1))
        };
        if sql.is_empty() {
            return Err(format!("line {start}: an answer without a statement (a blank line too many above it?)"));
        }
        let sqlite = if i < lines.len() && lines[i] == "----" { Some(section(&mut i)?) } else { None };
        let mut qsql = None;
        if i < lines.len() && lines[i].starts_with("----") {
            let head = lines[i];
            let (mark, why) = if let Some(why) = head.strip_prefix("---- qsql meant: ") {
                (Mark::Meant, why)
            } else if let Some(why) = head.strip_prefix("---- qsql known: ") {
                (Mark::Known, why)
            } else {
                return Err(format!("line {}: expected `---- qsql meant: ...` or `---- qsql known: ...`", i + 1));
            };
            qsql = Some((mark, why.to_string(), section(&mut i)?));
        }
        out.push(Record { line: start, block, sql: sql.join("\n"), sqlite, qsql });
    }
    Ok(out)
}

fn show_value(v: &V) -> String {
    match v {
        V::Null => "NULL".into(),
        V::Int(i) => i.to_string(),
        V::Real(f) => format!("{f:?}"),
        V::Text(s) => serde_json::to_string(s).unwrap(),
        V::Blob(b) => format!("x'{}'", b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
    }
}

fn show(a: &Answer) -> String {
    match a {
        Answer::Ok => "ok".into(),
        Answer::Changes(n) => format!("changes {n}"),
        Answer::Error(m) => format!("error: {m}"),
        Answer::Rows(rows) if rows.is_empty() => "(no rows)".into(),
        Answer::Rows(rows) => rows.iter().map(|r| r.iter().map(show_value).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("\n            "),
    }
}

fn value(v: Value) -> V {
    match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Int(b as i64),
        Value::Int(i) => V::Int(i),
        Value::Float(f) => V::Real(f),
        Value::Text(s) => V::Text(s),
        Value::Blob(b) => V::Blob(b),
        // (as the sqlite3-style interfaces give them)
        Value::Json(j) => V::Text(j.to_string()),
        Value::Vector(x) => V::Text(format!("{x:?}")),
    }
}

/// The error as SQLite would word it: without the engine's kind of error in front.
fn message(e: &Error) -> String {
    let text = e.to_string();
    let text = text.strip_prefix("invalid input: ").unwrap_or(&text);
    text.strip_prefix("sql: ").unwrap_or(text).to_string()
}

/// Qsql's answer, in the shape of the one it is compared with.
fn answer(got: &Result<Vec<Rows>>, want: &Answer) -> Answer {
    let r = match got {
        Err(e) => return Answer::Error(message(e)),
        Ok(r) => r.last().cloned().unwrap_or_default(),
    };
    match (want, r.changes) {
        (Answer::Ok, _) => Answer::Ok,
        (Answer::Changes(_), Some(n)) if r.columns == ["rows_affected"] => Answer::Changes(n),
        _ => Answer::Rows(r.rows.into_iter().map(|row| row.into_iter().map(value).collect()).collect()),
    }
}

fn same(got: &Answer, want: &Answer, ordered: bool) -> bool {
    match (got, want) {
        (Answer::Ok, Answer::Ok) => true,
        (Answer::Changes(a), Answer::Changes(b)) => a == b,
        (Answer::Rows(a), Answer::Rows(b)) => same_rows(a, b, ordered),
        (Answer::Error(a), Answer::Error(b)) => a == b || worded_otherwise(b),
        _ => false,
    }
}

/// SQLite's errors that Qsql words its own way (docs/sqlite3.md): of these only that both
/// refuse the statement is compared. A syntax error, for one, names the token where SQLite
/// stopped and Qsql's what it expected there. Every other text, that of a constraint above
/// all, has to be SQLite's.
const WORDED_OTHERWISE: &[&str] = &[
    // syntax
    "near \"",
    "incomplete input",
    "unrecognized token: ",
    // names and the shape of a statement
    "ambiguous column name: ",
    "no such table: main.",
    "SELECTs to the left and right of ",
    "has more than one primary key",
    "after rename: duplicate column name: ",
    "Cannot add a PRIMARY KEY column",
    "Cannot add a UNIQUE column",
    "generated column loop on ",
    "generated columns cannot be part of the PRIMARY KEY",
    "RAISE() may only be used within a trigger-program",
    // values
    // (Qsql says how many a function takes: `coalesce() takes at least 2 arguments, got 1`)
    "wrong number of arguments to function ",
    "datatype mismatch",
    "integer overflow",
    "malformed JSON",
    "bad JSON path: ",
    "json_object() labels must be TEXT",
    // windows
    "misuse of window function ",
    "argument of ntile must be ",
    "RANGE with offset PRECEDING/FOLLOWING ",
    // transactions
    "cannot commit - ",
    "cannot rollback - ",
    "cannot start a transaction within a transaction",
    "no such savepoint: ",
];

fn worded_otherwise(sqlite: &str) -> bool {
    WORDED_OTHERWISE.iter().any(|w| sqlite.contains(w))
}

#[derive(Default)]
struct Outcome {
    statements: usize,
    meant: usize,
    known: Vec<String>,
    failures: Vec<String>,
}

fn schema() -> Schema {
    Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn options(io: Arc<dyn Io>) -> Options {
    Options { io: Some(io), ..Options::default() }
}

/// Run one file; `reopen` closes and opens the database before each block.
fn run_file(path: &Path, reopen: bool) -> Outcome {
    let name = format!("tests/sql/{}", path.file_name().unwrap().to_string_lossy());
    let mut out = Outcome::default();
    let records = match parse_file(&std::fs::read_to_string(path).unwrap()) {
        Ok(r) => r,
        Err(e) => {
            out.failures.push(format!("{name}: {e}"));
            return out;
        }
    };
    // foreign keys are off until a file turns them on, as in SQLite
    let session = Session::new(false);
    // (the file of the run that reopens is one of which a killed process's image can be taken)
    let mut sim = Arc::new(SimIo::new());
    let io: Arc<dyn Io> = if reopen { sim.clone() } else { Arc::new(MemIo::new()) };
    let mut db = Some(Database::create_with("golden.qsql", schema(), options(io)).unwrap());
    let mut block = 0;
    for rec in &records {
        if reopen && rec.block != block && !db.as_ref().unwrap().in_transaction() {
            let old = db.take().unwrap();
            match rec.block % 3 {
                // closed as a program closes it
                0 => {}
                // killed after its commits: what the next opener finds is the log to replay
                1 => sim = Arc::new(SimIo::from_image(sim.image())),
                // the same after a checkpoint
                _ => {
                    old.checkpoint().unwrap();
                    sim = Arc::new(SimIo::from_image(sim.image()));
                }
            }
            drop(old);
            db = Some(match Database::open_with("golden.qsql", options(sim.clone())) {
                Ok(d) => d,
                Err(e) => {
                    out.failures.push(format!("{name}:{}: the database did not open again: {e}", rec.line));
                    return out;
                }
            });
        }
        block = rec.block;
        let db = db.as_ref().unwrap();
        out.statements += 1;
        let at = format!("{name}:{}: {}", rec.line, rec.sql.replace('\n', "\n    "));
        let Some(sqlite) = &rec.sqlite else {
            out.failures.push(format!("{at}\n    no answer of SQLite's: run harness/scripts/sql_golden.py"));
            continue;
        };
        let result = db.sql_in(&session, &rec.sql, &[]);
        let ordered = ordered(&rec.sql);
        let got = answer(&result, sqlite);
        let like_sqlite = same(&got, sqlite, ordered);
        match &rec.qsql {
            None if like_sqlite => {}
            None => out.failures.push(format!("{at}\n    SQLite: {}\n    Qsql:   {}", show(sqlite), show(&got))),
            Some((Mark::Meant, why, own)) => {
                let got = answer(&result, own);
                if same(&got, own, ordered) {
                    out.meant += 1;
                } else {
                    out.failures.push(format!("{at}\n    meant to differ ({why}) with: {}\n    Qsql:   {}", show(own), show(&got)));
                }
            }
            Some((Mark::Known, why, own)) => {
                if like_sqlite {
                    out.failures.push(format!("{at}\n    a known difference is gone ({why}): Qsql answers as SQLite now, take the mark away"));
                } else {
                    let before = answer(&result, own);
                    let changed = if same(&before, own, ordered) { String::new() } else { format!(" (the file says {})", show(own)) };
                    out.known.push(format!("{at}\n    known: {why}\n    SQLite: {}\n    Qsql:   {}{changed}", show(sqlite), show(&got)));
                }
            }
        }
    }
    if let Some(db) = db {
        if let Err(e) = db.check() {
            out.failures.push(format!("{name}: check() at the end: {e}"));
        }
    }
    out
}

fn files() -> Vec<PathBuf> {
    let only = std::env::var("QSQL_SQL_TEST").unwrap_or_default();
    let mut files: Vec<PathBuf> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/sql"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "test") && p.file_name().unwrap().to_string_lossy().contains(only.as_str()))
        .collect();
    files.sort();
    files
}

fn run_all(reopen: bool) {
    let files = files();
    assert!(!files.is_empty(), "no test files");
    // each file on a thread of its own: a transaction belongs to the thread that began it
    let outcomes: Vec<(PathBuf, Outcome)> = std::thread::scope(|s| {
        let running: Vec<_> = files.iter().map(|f| (f.clone(), s.spawn(move || run_file(f, reopen)))).collect();
        running.into_iter().map(|(f, h)| (f, h.join().unwrap())).collect()
    });
    let (mut statements, mut meant, mut known, mut failures) = (0, 0, Vec::new(), Vec::new());
    for (_, o) in outcomes {
        statements += o.statements;
        meant += o.meant;
        known.extend(o.known);
        failures.extend(o.failures);
    }
    let mut report = String::new();
    for k in &known {
        writeln!(report, "{k}").unwrap();
    }
    let mode = if reopen { "closed and opened before each block" } else { "on one open database" };
    let summary = format!(
        "sql_golden: {} files {mode}: {statements} statements, {} as SQLite answers, {meant} otherwise on purpose, {} known differences, {} that fail",
        files.len(),
        statements - meant - known.len() - failures.len(),
        known.len(),
        failures.len()
    );
    // the known differences are listed with --nocapture; that they are there is said in every
    // run, past the capture of the test's output
    println!("{report}");
    let _ = writeln!(std::io::stderr(), "{summary}");
    assert!(failures.is_empty(), "{} statements do not answer as they should:\n\n{}", failures.len(), failures.join("\n\n"));
}

#[test]
fn statements_answer_as_sqlite_does() {
    run_all(false);
}

#[test]
fn statements_answer_the_same_read_back_from_the_file() {
    run_all(true);
}

#[test]
fn the_format_reads_what_the_generator_writes() {
    assert_eq!(parse_values(r#"1 -2 1.5 1e+16 -inf NULL "a \"b\" c" "" x'00ff' x''"#).unwrap().len(), 10);
    assert!(matches!(parse_values("12").unwrap()[0], V::Int(12)));
    assert!(matches!(parse_values("12.0").unwrap()[0], V::Real(_)));
    assert!(matches!(&parse_values(r#""a b\nc""#).unwrap()[0], V::Text(t) if t == "a b\nc"));
    assert!(matches!(&parse_values("x'00ff'").unwrap()[0], V::Blob(b) if b == &[0, 255]));
    assert!(ordered("SELECT a FROM t ORDER BY a"));
    assert!(ordered("SELECT a FROM t\nORDER\nBY a"));
    assert!(!ordered("SELECT group_concat(a ORDER BY a), row_number() OVER (ORDER BY a) FROM t"));
    assert!(!ordered("SELECT 'ORDER BY' FROM (SELECT a FROM t ORDER BY a)"));
    let records = parse_file("# c\n## block\nSELECT 1;\n----\n1\n\nSELECT\n  2\n----\nerror: no\n---- qsql meant: why\n2\n").unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!((records[1].line, records[1].block, records[1].sql.as_str()), (7, 1, "SELECT\n  2"));
    assert!(matches!(&records[1].qsql, Some((Mark::Meant, why, Answer::Rows(r))) if why == "why" && r.len() == 1));
    assert!(parse_file("SELECT 1;\n----\n1\n\n----\n2\n").is_err(), "an answer without a statement");
}
