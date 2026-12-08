//! One database used by several threads (milestone E13). A write transaction belongs to the
//! thread that began it: another thread's writing statement waits for it to end and is never
//! part of it, another thread's query reads the committed state and waits for nothing.
//!
//! Before E13 the one transaction of a database belonged to whoever called. A statement from
//! another thread ran inside it: it was committed or rolled back with that transaction, and
//! had told its caller "done" before either.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Barrier};
use std::time::{Duration, Instant};

use qsql_core::*;

fn create(path: &std::path::Path, busy: Option<Duration>) -> Arc<Database> {
    let schema = Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    let db = Database::create_with(path, schema, Options { manual_embedding: true, busy_timeout: busy, ..Options::default() }).unwrap();
    db.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, who TEXT, body TEXT)", &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX ri ON t (body)", &[]).unwrap();
    Arc::new(db)
}

fn count(db: &Database, sql: &str) -> i64 {
    match db.sql(sql, &[]).unwrap().pop().unwrap().rows[0][0] {
        Value::Int(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_statement_of_another_thread_is_never_part_of_a_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let db = create(&dir.path().join("db.qsql"), None);
    const THREADS: i64 = 6;
    const EACH: i64 = 150;
    let stop = Arc::new(AtomicBool::new(false));
    // the workers: statements that commit by themselves
    let workers: Vec<_> = (0..THREADS)
        .map(|w| {
            let db = db.clone();
            std::thread::spawn(move || {
                for i in 0..EACH {
                    let id = 1_000_000 * (w + 1) + i;
                    db.sql("INSERT INTO t VALUES ($1, $2, $3)", &[Value::Int(id), Value::Text(format!("w{w}")), Value::Text(format!("工作者 {w} 的第 {i} 列"))]).unwrap();
                    // told "done": the row is there, whatever any other thread does next
                    assert_eq!(count(&db, &format!("SELECT count(*) FROM t WHERE id = {id}")), 1, "worker {w}, row {i}");
                }
            })
        })
        .collect();
    // this thread: transactions of several statements, every other one taken back
    let (mut kept, mut round) = (0i64, 0i64);
    while !stop.load(SeqCst) {
        db.sql("BEGIN", &[]).unwrap();
        for i in 0..5 {
            db.sql("INSERT INTO t VALUES ($1, 'main', $2)", &[Value::Int(round * 10 + i), Value::Text(format!("主執行緒第 {round} 輪"))]).unwrap();
        }
        // its own rows are there for it, before the commit
        assert_eq!(count(&db, &format!("SELECT count(*) FROM t WHERE who = 'main' AND id >= {} AND id < {}", round * 10, round * 10 + 5)), 5);
        if round % 2 == 0 {
            db.sql("COMMIT", &[]).unwrap();
            kept += 5;
        } else {
            db.sql("ROLLBACK", &[]).unwrap();
        }
        round += 1;
        if workers.iter().all(|w| w.is_finished()) {
            stop.store(true, SeqCst);
        }
    }
    for w in workers {
        w.join().unwrap();
    }
    assert!(round > 2, "the transactions and the workers' statements ran side by side");
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE who <> 'main'"), THREADS * EACH, "a worker's row went with a transaction that was rolled back");
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE who = 'main'"), kept);
    // the index holds what the table holds
    let found = db.sql("SELECT count(*) FROM (SELECT id FROM retrieve(ri, text => '工作者') LIMIT 100000) x", &[]).unwrap().pop().unwrap().rows[0][0].clone();
    assert_eq!(found, Value::Int(THREADS * EACH));
    db.check().unwrap();
    let path = dir.path().join("db.qsql");
    drop(db);
    let db = Database::open_with(&path, Options { manual_embedding: true, ..Options::default() }).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), THREADS * EACH + kept);
}

#[test]
fn another_thread_reads_what_is_committed_and_waits_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = create(&dir.path().join("db.qsql"), None);
    db.sql("INSERT INTO t VALUES (1, 'a', '已經提交的一列')", &[]).unwrap();
    let (to_reader, reader_in) = mpsc::channel::<()>();
    let (to_main, main_in) = mpsc::channel::<(i64, Duration)>();
    let reader = {
        let db = db.clone();
        std::thread::spawn(move || {
            while reader_in.recv().is_ok() {
                let t = Instant::now();
                let n = count(&db, "SELECT count(*) FROM t");
                to_main.send((n, t.elapsed())).unwrap();
            }
        })
    };
    let ask = || {
        to_reader.send(()).unwrap();
        main_in.recv_timeout(Duration::from_secs(20)).expect("the reader answered")
    };
    db.sql("BEGIN", &[]).unwrap();
    db.sql("INSERT INTO t VALUES (2, 'a', '還沒提交的一列')", &[]).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 2, "the transaction reads its own row");
    let (n, took) = ask();
    assert_eq!(n, 1, "another thread does not see a row that is not committed");
    assert!(took < Duration::from_secs(2), "and does not wait for the transaction to end: {took:?}");
    // nor does it have a transaction to end
    let other = {
        let db = db.clone();
        std::thread::spawn(move || (db.sql("COMMIT", &[]).unwrap_err().to_string(), db.sql("ROLLBACK", &[]).unwrap_err().to_string(), db.in_transaction())).join().unwrap()
    };
    assert_eq!(other, ("no active write transaction".to_string(), "no active write transaction".to_string(), false));
    assert!(db.in_transaction());
    db.sql("COMMIT", &[]).unwrap();
    assert_eq!(ask().0, 2);
    drop(to_reader);
    reader.join().unwrap();
}

#[test]
fn a_writer_waits_for_the_transaction_before_it_and_gives_up_after_the_busy_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let db = create(&dir.path().join("db.qsql"), Some(Duration::from_millis(300)));
    db.sql("BEGIN", &[]).unwrap();
    db.sql("INSERT INTO t VALUES (1, 'a', '先開始的交易')", &[]).unwrap();
    // gives up: nothing of the statement happened
    let late = {
        let db = db.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            let e = db.sql("INSERT INTO t VALUES (2, 'b', '等太久的敘述')", &[]).unwrap_err();
            (e.to_string(), t.elapsed())
        })
        .join()
        .unwrap()
    };
    assert!(late.0.starts_with("the database is busy"), "{}", late.0);
    assert!(late.1 >= Duration::from_millis(280) && late.1 < Duration::from_secs(10), "{:?}", late.1);
    // waits: the statement runs as soon as the transaction ends
    let barrier = Arc::new(Barrier::new(2));
    let waiting = {
        let (db, barrier) = (db.clone(), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            db.sql("INSERT INTO t VALUES (3, 'c', '等到了的敘述')", &[]).map(|_| ()).map_err(|e| e.to_string())
        })
    };
    barrier.wait();
    std::thread::sleep(Duration::from_millis(60));
    db.sql("COMMIT", &[]).unwrap();
    assert_eq!(waiting.join().unwrap(), Ok(()));
    let ids: Vec<Value> = db.sql("SELECT id FROM t ORDER BY id", &[]).unwrap().pop().unwrap().rows.into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, vec![Value::Int(1), Value::Int(3)]);
    // the same thread beginning twice is its own mistake, told at once
    db.sql("BEGIN", &[]).unwrap();
    assert_eq!(db.sql("BEGIN", &[]).unwrap_err().to_string(), "a write transaction is already active");
    db.sql("ROLLBACK", &[]).unwrap();
}

/// The write transaction goes to the threads in the order they asked for it. It used to go
/// to whoever got there first when it became free, and that was nearly always the thread
/// that had just committed and asked again, the others still waking up: beside a thread
/// writing one statement after another, a statement of another thread waited for some
/// thirty of its commits (Windows; one time in ten for more than a hundred). The commit
/// lock went the same way and is handed out in order as well (`src/fair.rs`).
#[test]
fn a_thread_that_writes_without_a_pause_does_not_overtake_the_threads_that_wait() {
    let dir = tempfile::tempdir().unwrap();
    let db = create(&dir.path().join("db.qsql"), None);
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicI64::new(0));
    let busy = {
        let (db, stop, written) = (db.clone(), stop.clone(), written.clone());
        std::thread::spawn(move || {
            let mut n = 0i64;
            while !stop.load(SeqCst) {
                db.sql("INSERT INTO t VALUES ($1, 'busy', '一筆接一筆，中間不停')", &[Value::Int(n)]).unwrap();
                n += 1;
                written.store(n, SeqCst);
            }
        })
    };
    while written.load(SeqCst) < 20 {
        std::thread::sleep(Duration::from_millis(1));
    }
    // the statements the busy thread got done while one of this thread waited for its turn
    let mut overtaken = Vec::new();
    for k in 0..200 {
        let before = written.load(SeqCst);
        db.sql("INSERT INTO t VALUES ($1, 'other', '偶爾寫一筆')", &[Value::Int(1_000_000 + k)]).unwrap();
        overtaken.push(written.load(SeqCst) - before);
        std::thread::sleep(Duration::from_millis(1));
    }
    stop.store(true, SeqCst);
    busy.join().unwrap();
    // The one it was at; a second one only by the way this is counted (it had finished the
    // one before and not said so yet). Never a statement begun after this thread asked. Half
    // of the counts are looked at, not all: a count also holds what the busy thread wrote
    // while this one was kept from running between reading the number and asking, which a
    // loaded machine does now and then. Out of turn, half of them were above twenty.
    let mut sorted = overtaken.clone();
    sorted.sort();
    assert!(sorted[sorted.len() / 2] <= 2, "statements of the busy thread during each of the other thread's: {overtaken:?}");
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE who = 'other'"), 200);
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE who = 'busy'"), written.load(SeqCst));
    db.check().unwrap();
}

/// A thread that ends inside its transaction is no longer there to end it, so the transaction
/// is taken back and the other threads write on. It used to stay open until the process
/// ended: every write of another thread waited for the busy timeout and failed.
#[test]
fn a_transaction_whose_thread_has_ended_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.qsql");
    // a busy timeout no part of this test may come near
    let db = create(&path, Some(Duration::from_secs(60)));
    db.sql("INSERT INTO t VALUES (1, 'kept', '已經提交的一列')", &[]).unwrap();
    let ids = |db: &Database| -> Vec<i64> {
        db.sql("SELECT id FROM t ORDER BY id", &[]).unwrap().pop().unwrap().rows.into_iter().map(|r| if let Value::Int(n) = r[0] { n } else { panic!("{r:?}") }).collect()
    };
    let leave_open = |id: i64, panic: bool| {
        let db = db.clone();
        std::thread::spawn(move || {
            db.sql("BEGIN", &[]).unwrap();
            db.sql("INSERT INTO t VALUES ($1, 'gone', '執行緒結束時還沒提交')", &[Value::Int(id)]).unwrap();
            assert!(db.in_transaction());
            if panic {
                panic!("the thread fails inside its transaction (expected by the test)");
            }
        })
        .join()
    };

    // a writer that comes after the thread has ended: nothing to wait for
    leave_open(2, false).unwrap();
    assert!(!db.in_transaction(), "the transaction was never this thread's");
    let t = Instant::now();
    db.sql("INSERT INTO t VALUES (3, 'kept', '執行緒結束之後才來的寫入')", &[]).unwrap();
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    assert_eq!(ids(&db), vec![1, 3], "what the thread had not committed is not there");

    // the same when the thread ends by a panic, and for a transaction of several statements
    assert!(leave_open(4, true).is_err());
    db.sql("BEGIN", &[]).unwrap();
    db.sql("INSERT INTO t VALUES (5, 'kept', '下一筆交易')", &[]).unwrap();
    db.sql("COMMIT", &[]).unwrap();
    assert_eq!(ids(&db), vec![1, 3, 5]);

    // writers that already wait when the thread ends: they go on, in the order they came.
    // Each writes how many of them had written before it.
    let (holding, held) = mpsc::channel::<()>();
    let (let_go, end) = mpsc::channel::<()>();
    let holder = {
        let db = db.clone();
        std::thread::spawn(move || {
            db.sql("BEGIN", &[]).unwrap();
            db.sql("INSERT INTO t VALUES (6, 'gone', '有人在等的時候結束')", &[]).unwrap();
            holding.send(()).unwrap();
            end.recv().unwrap();
        })
    };
    held.recv().unwrap();
    const WAITERS: i64 = 4;
    let waiters: Vec<_> = (0..WAITERS)
        .map(|w| {
            let db = db.clone();
            let h = std::thread::spawn(move || {
                let t = Instant::now();
                db.sql("BEGIN", &[]).unwrap();
                let before = count(&db, "SELECT count(*) FROM t WHERE who = 'waiter'");
                db.sql("INSERT INTO t VALUES ($1, 'waiter', $2)", &[Value::Int(100 + w), Value::Text(format!("第 {before} 個"))]).unwrap();
                db.sql("COMMIT", &[]).unwrap();
                t.elapsed()
            });
            // so that they begin to wait in this order
            std::thread::sleep(Duration::from_millis(60));
            h
        })
        .collect();
    assert!(waiters.iter().all(|w| !w.is_finished()), "the transaction is held: they wait");
    let_go.send(()).unwrap();
    holder.join().unwrap();
    for w in waiters {
        let waited = w.join().unwrap();
        assert!(waited < Duration::from_secs(30), "{waited:?}");
    }
    let order: Vec<(i64, String)> = db
        .sql("SELECT id, body FROM t WHERE who = 'waiter' ORDER BY id", &[])
        .unwrap()
        .pop()
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match (&r[0], &r[1]) {
            (Value::Int(n), Value::Text(b)) => (*n, b.clone()),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(order, (0..WAITERS).map(|w| (100 + w, format!("第 {w} 個"))).collect::<Vec<_>>());
    assert_eq!(ids(&db), vec![1, 3, 5, 100, 101, 102, 103]);

    // a thread that lives keeps its transaction, however long it does nothing
    let (holding, held) = mpsc::channel::<()>();
    let (let_go, end) = mpsc::channel::<()>();
    let idle = {
        let db = db.clone();
        std::thread::spawn(move || {
            db.sql("BEGIN", &[]).unwrap();
            db.sql("INSERT INTO t VALUES (7, 'kept', '活著的執行緒的交易')", &[]).unwrap();
            holding.send(()).unwrap();
            end.recv().unwrap();
            db.sql("COMMIT", &[]).unwrap();
        })
    };
    held.recv().unwrap();
    let late = {
        let db = db.clone();
        std::thread::spawn(move || db.sql("INSERT INTO t VALUES (8, 'kept', '等活著的執行緒')", &[]).map(|_| ()).map_err(|e| e.to_string()))
    };
    // several looks for a thread that has ended
    std::thread::sleep(Duration::from_millis(400));
    assert!(!late.is_finished(), "the transaction of a living thread was taken from it");
    let_go.send(()).unwrap();
    idle.join().unwrap();
    assert_eq!(late.join().unwrap(), Ok(()));
    assert_eq!(ids(&db), vec![1, 3, 5, 7, 8, 100, 101, 102, 103]);

    // the index holds what the table holds, now and after the file is opened again
    let found = |db: &Database| db.sql("SELECT count(*) FROM (SELECT id FROM retrieve(ri, text => '執行緒') LIMIT 1000) x", &[]).unwrap().pop().unwrap().rows[0][0].clone();
    assert_eq!(found(&db), Value::Int(3), "rows 3, 7 and 8 name a thread; those never committed are not found");
    db.check().unwrap();
    drop(db);
    let db = Database::open_with(&path, Options { manual_embedding: true, ..Options::default() }).unwrap();
    assert_eq!(ids(&db), vec![1, 3, 5, 7, 8, 100, 101, 102, 103]);
    assert_eq!(found(&db), Value::Int(3));
}

/// A host with sessions of its own (the server) serves one session from several threads: it
/// names the owner itself.
#[test]
fn a_host_may_carry_a_transaction_from_thread_to_thread() {
    let dir = tempfile::tempdir().unwrap();
    let db = create(&dir.path().join("db.qsql"), Some(Duration::from_millis(200)));
    let on_a_thread = |f: Box<dyn FnOnce(&Database) -> std::result::Result<(), String> + Send>| {
        let db = db.clone();
        std::thread::spawn(move || f(&db)).join().unwrap()
    };
    on_a_thread(Box::new(|db| acting_as(7, || db.sql("BEGIN", &[]).map(|_| ()).map_err(|e| e.to_string())))).unwrap();
    on_a_thread(Box::new(|db| acting_as(7, || db.sql("INSERT INTO t VALUES (1, 's7', '同一個 session 的另一個執行緒')", &[]).map(|_| ()).map_err(|e| e.to_string())))).unwrap();
    // another owner: neither in the transaction nor able to end it
    assert!(on_a_thread(Box::new(|db| acting_as(8, || db.sql("INSERT INTO t VALUES (2, 's8', '別的 session')", &[]).map(|_| ()).map_err(|e| e.to_string())))).unwrap_err().starts_with("the database is busy"));
    assert_eq!(on_a_thread(Box::new(|db| acting_as(8, || db.sql("COMMIT", &[]).map(|_| ()).map_err(|e| e.to_string())))).unwrap_err(), "no active write transaction");
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 0);
    on_a_thread(Box::new(|db| acting_as(7, || db.sql("COMMIT", &[]).map(|_| ()).map_err(|e| e.to_string())))).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 1);
}

/// A database file has one opener at a time: a second `Database` on it, in this process or
/// another, would write its own log and pages over the first one's.
#[test]
fn a_file_that_is_open_cannot_be_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.qsql");
    let db = create(&path, None);
    db.sql("INSERT INTO t VALUES (1, 'a', '第一個開啟者寫的')", &[]).unwrap();
    let options = || Options { manual_embedding: true, ..Options::default() };
    let schema = || Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    let refused = Database::open_with(&path, options()).err().expect("the second opener is refused").to_string();
    assert!(refused.starts_with("the database is busy") && refused.contains("already open"), "{refused}");
    assert!(Database::create_with(&path, schema(), options()).is_err(), "nor is the file made anew under the first");
    // a copy can be taken (a backup; it holds what was checkpointed and logged by then)
    db.checkpoint().unwrap();
    let copy = dir.path().join("copy.qsql");
    std::fs::copy(&path, &copy).unwrap();
    let other = Database::open_with(&copy, options()).unwrap();
    assert_eq!(count(&other, "SELECT count(*) FROM t"), 1);
    // the first opener was not disturbed, and the file is free once it is closed
    db.sql("INSERT INTO t VALUES (2, 'a', '被拒絕的開啟沒有影響它')", &[]).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 2);
    drop(db);
    let again = Database::open_with(&path, options()).unwrap();
    assert_eq!(count(&again, "SELECT count(*) FROM t"), 2);
    again.check().unwrap();
}
