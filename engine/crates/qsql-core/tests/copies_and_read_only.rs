//! What the sqlite3-style Python interface needs of the engine: a database that lives in
//! memory, a file opened to be read only, and a copy taken while the database is in use.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use qsql_core::store::io::{FileIo, MemIo, SimIo};
use qsql_core::*;

fn schema() -> Schema {
    Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn int(db: &Database, sql: &str) -> i64 {
    match &db.sql(sql, &[]).unwrap()[0].rows[0][0] {
        Value::Int(n) => *n,
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_database_in_memory_works_and_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    // the path only names it
    let db = Database::create_with(dir.path().join("named.qsql"), schema(), Options { io: Some(Arc::new(MemIo::new())), ..Options::default() }).unwrap();
    db.sql("CREATE TABLE t (n INTEGER PRIMARY KEY, s TEXT)", &[]).unwrap();
    for i in 0..500 {
        db.sql("INSERT INTO t VALUES ($1, $2)", &[Value::Int(i), Value::Text("x".repeat(300))]).unwrap();
    }
    db.checkpoint().unwrap();
    db.sql("DELETE FROM t WHERE n % 2 = 0", &[]).unwrap();
    db.vacuum().unwrap();
    assert_eq!(int(&db, "SELECT count(*) FROM t"), 250);
    db.check().unwrap();
    drop(db);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_file_opened_read_only_is_read_and_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.qsql");
    {
        // the file a process leaves that is killed after its commits: they are in the log,
        // which an opener replays, and in no checkpoint
        let io = Arc::new(SimIo::new());
        let db = Database::create_with("killed", schema(), Options { io: Some(io.clone()), ..Options::default() }).unwrap();
        db.sql("CREATE TABLE t (n INTEGER)", &[]).unwrap();
        db.sql("INSERT INTO t VALUES (1), (2)", &[]).unwrap();
        std::fs::write(&path, io.image()).unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let read_only = |path: &std::path::Path| Options { io: Some(Arc::new(FileIo::open_read_only(path).unwrap())), read_only: true, ..Options::default() };
    let db = Database::open_with(&path, read_only(&path)).unwrap();
    assert_eq!(int(&db, "SELECT count(*) FROM t"), 2);
    // a second reader may have it too; a writer may not
    let other = Database::open_with(&path, read_only(&path)).unwrap();
    assert_eq!(int(&other, "SELECT sum(n) FROM t"), 3);
    assert!(matches!(Database::open(&path), Err(Error::Busy(_))));
    for sql in ["INSERT INTO t VALUES (3)", "CREATE TABLE u (n INTEGER)", "CHECKPOINT", "VACUUM"] {
        let e = db.sql(sql, &[]).unwrap_err().to_string();
        assert!(e.contains("readonly"), "{sql}: {e}");
    }
    // a refused write leaves the database usable
    assert_eq!(int(&db, "SELECT count(*) FROM t"), 2);
    drop(db);
    drop(other);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let db = Database::open(&path).unwrap();
    assert_eq!(int(&db, "SELECT count(*) FROM t"), 2);
}

#[test]
fn a_reader_waits_for_no_writer_and_a_writer_shuts_out_readers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.qsql");
    let db = Database::create(&path, schema()).unwrap();
    assert!(matches!(FileIo::open_read_only(&path), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    drop(db);
    let reader = FileIo::open_read_only(&path).unwrap();
    assert!(matches!(Database::open(&path), Err(Error::Busy(_))));
    drop(reader);
    Database::open(&path).unwrap();
}

#[test]
fn a_copy_taken_while_another_thread_commits_opens_with_whole_commits() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::create(dir.path().join("t.qsql"), schema()).unwrap());
    db.sql("CREATE TABLE t (n INTEGER PRIMARY KEY, s TEXT)", &[]).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (db, stop) = (db.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0i64;
            while !stop.load(Ordering::SeqCst) {
                // ten rows a commit, so that a copy holds a multiple of ten
                db.begin().unwrap();
                for _ in 0..10 {
                    db.sql("INSERT INTO t VALUES ($1, $2)", &[Value::Int(n), Value::Text("y".repeat(500))]).unwrap();
                    n += 1;
                }
                db.commit().unwrap();
            }
            n
        })
    };
    let mut seen = Vec::new();
    for i in 0..8 {
        std::thread::sleep(std::time::Duration::from_millis(30));
        let mut image = Vec::new();
        let n = db.backup(&mut image).unwrap();
        assert_eq!(n as usize, image.len());
        // into a file too, as the Python interface writes it
        let copy = if i % 2 == 0 {
            Database::open_with(":memory:", Options { io: Some(Arc::new(MemIo::from_image(image))), ..Options::default() }).unwrap()
        } else {
            let file = dir.path().join(format!("copy{i}.qsql"));
            std::fs::write(&file, image).unwrap();
            Database::open(&file).unwrap()
        };
        let rows = int(&copy, "SELECT count(*) FROM t");
        assert_eq!(rows % 10, 0, "a copy holds whole commits");
        assert_eq!(int(&copy, &format!("SELECT count(*) FROM t WHERE n < {rows}")), rows, "the rows of the commits before");
        copy.check().unwrap();
        seen.push(rows);
    }
    stop.store(true, Ordering::SeqCst);
    let written = writer.join().unwrap();
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
    assert!(*seen.last().unwrap() > 0 && *seen.last().unwrap() <= written, "{seen:?} of {written}");
    // the database itself went on
    assert_eq!(int(&db, "SELECT count(*) FROM t"), written);
}
