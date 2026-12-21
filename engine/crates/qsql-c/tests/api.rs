//! The C interface driven from Rust where C would be long-winded: many threads on one
//! handle, one file under several names.

use std::ffi::{c_char, CStr, CString};

use ::qsql::*;

struct Db(*mut qsql);
unsafe impl Send for Db {}
unsafe impl Sync for Db {}

fn open(path: &std::path::Path) -> *mut qsql {
    let path = CString::new(path.to_str().unwrap()).unwrap();
    let mut db = std::ptr::null_mut();
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { qsql_open(path.as_ptr(), std::ptr::null(), &mut db, &mut err) };
    assert_eq!(rc, QSQL_OK, "{}", if err.is_null() { String::new() } else { unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned() });
    db
}

fn exec(db: *mut qsql, sql: &str) -> i32 {
    let sql = CString::new(sql).unwrap();
    unsafe { qsql_exec(db, sql.as_ptr()) }
}

fn scalar(db: *mut qsql, sql: &str) -> i64 {
    let sql = CString::new(sql).unwrap();
    let mut st = std::ptr::null_mut();
    unsafe {
        assert_eq!(qsql_prepare(db, sql.as_ptr(), -1, &mut st), QSQL_OK);
        assert_eq!(qsql_step(st), QSQL_ROW);
        let v = qsql_column_int64(st, 0);
        qsql_finalize(st);
        v
    }
}

#[test]
fn writes_of_many_threads_through_one_handle_each_commit_by_themselves() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("w.qsql"));
    assert_eq!(exec(db, "CREATE TABLE t (id INTEGER PRIMARY KEY, thread INTEGER)"), QSQL_OK);
    let handle = Db(db);
    std::thread::scope(|s| {
        for thread in 0..8 {
            let handle = &handle;
            s.spawn(move || {
                for i in 0..50 {
                    let rc = exec(handle.0, &format!("INSERT INTO t VALUES ({}, {thread})", thread * 1000 + i));
                    assert_eq!(rc, QSQL_OK, "{}", unsafe { CStr::from_ptr(qsql_errmsg(handle.0)) }.to_string_lossy());
                    assert_eq!(unsafe { qsql_changes(handle.0) }, 1);
                    // no statement of another thread left a transaction open behind this one
                    assert_eq!(unsafe { qsql_in_transaction(handle.0) }, 0);
                }
            });
        }
        // and reads beside them
        for _ in 0..4 {
            let handle = &handle;
            s.spawn(move || {
                let mut last = 0;
                for _ in 0..100 {
                    let n = scalar(handle.0, "SELECT count(*) FROM t");
                    assert!(n >= last, "a count went back from {last} to {n}");
                    last = n;
                }
            });
        }
    });
    assert_eq!(scalar(db, "SELECT count(*) FROM t"), 400);
    assert_eq!(scalar(db, "SELECT count(DISTINCT thread) FROM t"), 8);
    unsafe { qsql_close(db) };
}

#[test]
fn one_file_under_several_names_is_one_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Names.qsql");
    let a = open(&path);
    assert_eq!(exec(a, "CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1)"), QSQL_OK);
    // the same file through a path with a `..` in it, and in other letters where names do not
    // tell them apart
    let other = dir.path().join("sub").join("..").join(if cfg!(windows) { "NAMES.QSQL" } else { "Names.qsql" });
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let b = open(&other);
    assert_eq!(scalar(b, "SELECT count(*) FROM t"), 1);
    unsafe {
        qsql_close(a);
        assert_eq!(scalar(b, "SELECT count(*) FROM t"), 1, "the file stays open while a handle to it lives");
        qsql_close(b);
    }
    // closed with the last handle: another opener after it starts from the file
    let c = open(&path);
    assert_eq!(scalar(c, "SELECT x FROM t"), 1);
    unsafe { qsql_close(c) };
}

#[test]
fn a_transaction_left_by_a_thread_that_ended_stays_with_the_handle() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("t.qsql"));
    assert_eq!(exec(db, "CREATE TABLE t (x INTEGER)"), QSQL_OK);
    let handle = Db(db);
    std::thread::scope(|s| {
        s.spawn(|| {
            let handle = &handle;
            assert_eq!(unsafe { qsql_begin(handle.0) }, QSQL_OK);
            assert_eq!(exec(handle.0, "INSERT INTO t VALUES (1)"), QSQL_OK);
        });
    });
    // the engine takes back a transaction whose thread ended; a handle's is not a thread's
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert_eq!(unsafe { qsql_in_transaction(db) }, 1);
    assert_eq!(unsafe { qsql_commit(db) }, QSQL_OK);
    assert_eq!(scalar(db, "SELECT count(*) FROM t"), 1);
    unsafe { qsql_close(db) };
}

#[test]
fn texts_with_a_nul_inside_come_back_whole() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("n.qsql"));
    let mut st = std::ptr::null_mut();
    unsafe {
        assert_eq!(qsql_prepare(db, c"SELECT ?, ?".as_ptr(), -1, &mut st), QSQL_OK);
        assert_eq!(qsql_bind_text(st, 1, b"x\0y".as_ptr() as *const c_char, 3), QSQL_OK);
        assert_eq!(qsql_bind_text(st, 2, c"plain".as_ptr(), -1), QSQL_OK);
        assert_eq!(qsql_step(st), QSQL_ROW);
        let mut n = 0;
        let p = qsql_column_text(st, 0, &mut n);
        assert_eq!(std::slice::from_raw_parts(p as *const u8, n + 1), b"x\0y\0");
        // asked twice: the same text, and its blob and JSON views agree with it
        let q = qsql_column_text(st, 0, &mut n);
        assert_eq!((p, n), (q, 3));
        let b = qsql_column_blob(st, 0, &mut n);
        assert_eq!(std::slice::from_raw_parts(b as *const u8, n), b"x\0y");
        assert_eq!(CStr::from_ptr(qsql_column_json(st, 0, &mut n)).to_str().unwrap(), "\"x\\u0000y\"");
        assert_eq!(CStr::from_ptr(qsql_column_text(st, 1, std::ptr::null_mut())).to_str().unwrap(), "plain");
        qsql_finalize(st);
        qsql_close(db);
    }
}
