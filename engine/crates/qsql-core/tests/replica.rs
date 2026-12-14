//! Replication (milestone E6): a replica bootstrapped from a copy of the primary's file
//! follows the primary's log frame by frame and answers every query the same way. Since E7
//! the log also carries the tables: their rows, their indexes and their schema changes.

use std::collections::BTreeSet;
use std::sync::Arc;

use qsql_core::store::io::{Io, SimIo};
use qsql_core::*;

const DIM: usize = 8;

fn schema() -> Schema {
    Schema { dim: DIM, attrs: vec![("n".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn options(io: &Arc<SimIo>, read_only: bool) -> Options {
    let io: Arc<dyn Io> = io.clone();
    Options { memory_budget: None, checkpoint_bytes: Some(64 * 1024), io: Some(io), log_retain_bytes: 8 << 20, read_only, ..Options::default() }
}

fn doc(i: u32, version: i64) -> DocumentInput {
    let vector: Vec<f32> = (0..DIM).map(|j| ((i * 7 + j as u32 * 13) % 100) as f32 / 50.0 - 1.0).collect();
    DocumentInput {
        doc_id: format!("d{i}"),
        version,
        tenant: "t".into(),
        acl: vec![format!("g{}", i % 3)],
        attrs: vec![("n".into(), AttrValue::Int(i as i64))],
        chunks: vec![ChunkInput { ordinal: 0, text: format!("文件 {i} 版本 {version} w{}", i % 5), vector }],
    }
}

fn commit_batch(db: &Database, from: u32, to: u32, version: i64) -> u64 {
    db.begin().unwrap();
    for i in from..to {
        db.put_document(doc(i, version)).unwrap();
    }
    if from % 2 == 0 {
        db.set_membership("u", &["g1".to_string()]).unwrap();
    }
    db.commit().unwrap()
}

fn same(a: &Database, b: &Database) {
    for channel in ["base", "lexical", "dense"] {
        let x: BTreeSet<String> = a.scan(channel).unwrap().into_iter().map(|r| r.0).collect();
        let y: BTreeSet<String> = b.scan(channel).unwrap().into_iter().map(|r| r.0).collect();
        assert_eq!(x, y, "{channel}");
    }
    assert_eq!(a.acl_pairs().unwrap(), b.acl_pairs().unwrap());
    assert_eq!(a.status().csn, b.status().csn);
    let q = Query { channel: Channel::Hybrid, k: 5, principal: Some("u".into()), text: Some("文件 w1".into()), vector: Some(vec![0.2; DIM]), filter: None, approx: None, fusion: None, window: None };
    let (ra, rb) = (a.search(&q).unwrap(), b.search(&q).unwrap());
    assert_eq!(ra.hits, rb.hits);
    b.check().unwrap();
    // every table row for row, and an index answering the same on both sides
    let rows = |db: &Database, sql: &str| db.sql(sql, &[]).unwrap().pop().unwrap().rows;
    let tables = rows(a, "SELECT tables()");
    assert_eq!(tables, rows(b, "SELECT tables()"));
    for t in &tables {
        let Value::Text(name) = &t[0] else { panic!("a table name") };
        assert_eq!(rows(a, &format!("SELECT * FROM {name}")), rows(b, &format!("SELECT * FROM {name}")), "{name}");
        if name == "notes" {
            let by_tag = "SELECT id FROM notes WHERE tag = 'tag1' ORDER BY id";
            assert_eq!(rows(a, by_tag), rows(b, by_tag));
            assert!(!rows(b, by_tag).is_empty());
        }
    }
}

/// Table changes in one transaction: new rows (one in ten long), an update and a delete.
fn notes(db: &Database, from: i64, to: i64) {
    db.begin().unwrap();
    for i in from..to {
        let body = if i % 10 == 0 { "長".repeat(3000) } else { format!("note {i}") };
        db.sql("INSERT OR REPLACE INTO notes (id, body, tag) VALUES ($1, $2, $3)", &[Value::Int(i), Value::Text(body), Value::Text(format!("tag{}", i % 4))]).unwrap();
    }
    db.sql("UPDATE notes SET tag = 'tag1' WHERE id = $1; DELETE FROM notes WHERE id = $2", &[Value::Int(from), Value::Int(from + 1)]).unwrap();
    db.commit().unwrap();
}

/// Pull everything the replica lacks from the primary.
fn follow(primary: &Database, replica: &Database) -> usize {
    let frames = primary.log_since(replica.status().csn).unwrap().expect("the log is retained");
    let n = frames.len();
    for (csn, payload) in frames {
        replica.apply_log(csn, &payload).unwrap();
    }
    n
}

#[test]
fn a_replica_follows_the_log_and_matches_the_primary() {
    let pio = Arc::new(SimIo::new());
    let primary = Database::create_with("primary.qsql", schema(), options(&pio, false)).unwrap();
    commit_batch(&primary, 0, 50, 1);
    primary.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, tag TEXT); CREATE INDEX notes_tag ON notes (tag)", &[]).unwrap();
    notes(&primary, 0, 40);
    primary.checkpoint().unwrap();
    commit_batch(&primary, 50, 80, 1);
    notes(&primary, 40, 60);

    // bootstrap: a copy of the file as it is on disk (the last commit is in its log)
    let rio = Arc::new(SimIo::from_image(pio.image()));
    let replica = Database::open_with("replica.qsql", options(&rio, true)).unwrap();
    assert_eq!(replica.status().csn, primary.status().csn);
    same(&primary, &replica);
    assert!(replica.begin().is_err(), "a replica takes no transactions of its own");

    // the primary moves on, through checkpoints; the replica keeps up frame by frame
    let mut pulled = 0;
    for round in 0..12u32 {
        commit_batch(&primary, 80 + round * 10, 90 + round * 10, 1);
        notes(&primary, 60 + round as i64 * 5, 70 + round as i64 * 5);
        let ddl = match round {
            4 => "CREATE TABLE extra (k TEXT PRIMARY KEY, v JSON); INSERT INTO extra VALUES ('a', '[1, 2]'); ALTER TABLE notes ADD COLUMN stars INTEGER DEFAULT 0",
            7 => "DROP INDEX notes_tag; CREATE UNIQUE INDEX notes_pair ON notes (id, tag); UPDATE notes SET stars = id % 5 WHERE id > 80",
            9 => "DROP TABLE extra; CREATE INDEX notes_tag ON notes (tag, stars)",
            _ => "",
        };
        primary.sql(ddl, &[]).unwrap();
        if round % 3 == 2 {
            commit_batch(&primary, 0, 10, 2 + round as i64);
            primary.checkpoint().unwrap();
        }
        if round % 2 == 1 {
            pulled += follow(&primary, &replica);
            same(&primary, &replica);
        }
    }
    pulled += follow(&primary, &replica);
    assert!(pulled >= 28, "{pulled} frames pulled");
    same(&primary, &replica);

    // a frame out of order, or one that is not next, is refused and changes nothing
    let frames = primary.log_since(0).unwrap().unwrap();
    assert!(replica.apply_log(frames.last().unwrap().0 + 5, &frames.last().unwrap().1).is_err());
    assert!(replica.apply_log(replica.status().csn + 1, b"garbage").is_err());
    same(&primary, &replica);

    // the replica's own file is complete: it reopens and still matches, and can itself be
    // read from where it left off
    drop(replica);
    let replica = Database::open_with("replica.qsql", options(&rio, true)).unwrap();
    same(&primary, &replica);
}

/// A primary that is stopped and started again has the log since its last checkpoint: what
/// it replays when it is opened. A replica that had got as far as that checkpoint goes on
/// from where it is; one that had not is told that the log it lacks is gone. Neither is
/// handed nothing while the primary moves on, which is what happened until 0.14.0: the
/// opened file read its log segment from the wrong place, found no frame, and answered
/// every replica with an empty list for as long as it ran.
#[test]
fn a_replica_goes_on_after_its_primary_was_stopped_and_started() {
    let manual = |io: &Arc<SimIo>, read_only: bool| Options { checkpoint_bytes: Some(1 << 30), ..options(io, read_only) };
    let pio = Arc::new(SimIo::new());
    let primary = Database::create_with("primary.qsql", schema(), manual(&pio, false)).unwrap();
    primary.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, tag TEXT); CREATE INDEX notes_tag ON notes (tag)", &[]).unwrap();
    commit_batch(&primary, 0, 40, 1);
    notes(&primary, 0, 40);
    primary.checkpoint().unwrap();
    let replica = Database::open_with("replica.qsql", manual(&Arc::new(SimIo::from_image(pio.image())), true)).unwrap();
    let late = Database::open_with("late.qsql", manual(&Arc::new(SimIo::from_image(pio.image())), true)).unwrap();

    // the primary moves on and checkpoints; one replica follows, the other does not
    for round in 0..4u32 {
        commit_batch(&primary, 40 + round * 10, 50 + round * 10, 1);
        notes(&primary, 40 + round as i64 * 5, 50 + round as i64 * 5);
    }
    follow(&primary, &replica);
    primary.checkpoint().unwrap();
    // commits the replica has not pulled when the primary goes
    for round in 4..7u32 {
        commit_batch(&primary, 40 + round * 10, 50 + round * 10, 1);
        notes(&primary, 40 + round as i64 * 5, 50 + round as i64 * 5);
    }
    assert!(replica.status().csn < primary.status().csn);

    let mut pio = pio;
    let mut primary = primary;
    for restart in 0..4u32 {
        // the file as the process leaves it when it is killed, opened by the next one
        let (csn, image) = (primary.status().csn, pio.image());
        drop(primary);
        pio = Arc::new(SimIo::from_image(image));
        primary = Database::open_with("primary.qsql", manual(&pio, false)).unwrap();
        assert_eq!(primary.status().csn, csn);

        // what the replica lacked is there, and so is every commit from now on
        let lacked = csn - replica.status().csn;
        assert_eq!(follow(&primary, &replica) as u64, lacked, "restart {restart}");
        same(&primary, &replica);
        for round in 0..3u32 {
            let i = 200 + restart * 40 + round * 10;
            commit_batch(&primary, i, i + 10, 1);
            notes(&primary, i as i64, i as i64 + 8);
            if round == 1 {
                assert_eq!(follow(&primary, &replica), 4, "restart {restart}");
                same(&primary, &replica);
            }
        }
        assert!(primary.log_since(primary.status().csn).unwrap().unwrap().is_empty());
        // the one that never got to the checkpoint is told, every time
        assert!(primary.log_since(late.status().csn).unwrap().is_none(), "restart {restart}");
        // and one with commits this primary never made is not handed an empty list
        assert!(primary.log_since(primary.status().csn + 1).is_err());
        match restart {
            // killed with commits the replica lacks
            0 => {}
            // killed right after a checkpoint, the replica level with it
            1 => {
                follow(&primary, &replica);
                primary.checkpoint().unwrap();
            }
            // killed with the replica level, no checkpoint since it was opened
            _ => {
                follow(&primary, &replica);
            }
        }
    }
    follow(&primary, &replica);
    same(&primary, &replica);

    // the replica's own file is whole, and it too hands out what it has since it was opened
    replica.check().unwrap();
    assert!(replica.log_since(replica.status().csn).unwrap().unwrap().is_empty());
}

#[test]
fn the_log_is_retained_only_within_the_limit() {
    let pio = Arc::new(SimIo::new());
    let mut opts = options(&pio, false);
    opts.log_retain_bytes = 2 << 20;
    opts.checkpoint_bytes = Some(256 * 1024);
    let primary = Database::create_with("primary.qsql", schema(), opts).unwrap();
    // large commits so that several segments pass by
    for round in 0..40u32 {
        primary.begin().unwrap();
        for i in 0..40 {
            let mut d = doc(round * 40 + i, 1);
            d.chunks[0].text = "字".repeat(2000);
            primary.put_document(d).unwrap();
        }
        primary.commit().unwrap();
    }
    primary.checkpoint().unwrap();
    assert!(primary.log_since(0).unwrap().is_none(), "the log from the start is no longer retained");
    let csn = primary.status().csn;
    assert!(primary.log_since(csn).unwrap().unwrap().is_empty());
    let recent = primary.log_since(csn - 1).unwrap().expect("the newest frames are retained");
    assert_eq!(recent.len(), 1);
}

/// A compaction of the primary's file takes the log it keeps for its replicas along: a
/// replica gets every frame it lacks afterwards, and nothing of that log holds the end of
/// the file where it was.
#[test]
fn a_replica_follows_through_compactions_of_the_primary() {
    let pio = Arc::new(SimIo::new());
    let mut opts = options(&pio, false);
    opts.log_retain_bytes = 3 << 20;
    let primary = Database::create_with("primary.qsql", schema(), opts).unwrap();
    primary.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, tag TEXT); CREATE INDEX notes_tag ON notes (tag)", &[]).unwrap();
    commit_batch(&primary, 0, 50, 1);
    notes(&primary, 0, 40);
    primary.checkpoint().unwrap();
    let rio = Arc::new(SimIo::from_image(pio.image()));
    let replica = Database::open_with("replica.qsql", options(&rio, true)).unwrap();

    // megabytes of rows, written over again and again through checkpoints
    let long_rows = |round: i64| {
        primary.begin().unwrap();
        for i in 0..6 {
            let body = "長文".repeat(15_000 + (round * 6 + i) as usize);
            primary.sql("INSERT OR REPLACE INTO notes (id, body, tag) VALUES ($1, $2, $3)", &[Value::Int(1000 + (round * 6 + i) % 60), Value::Text(body), Value::Text(format!("tag{}", i % 4))]).unwrap();
        }
        primary.commit().unwrap();
    };
    for round in 0..12i64 {
        commit_batch(&primary, 50 + round as u32 * 20, 70 + round as u32 * 20, 1);
        long_rows(round);
        notes(&primary, 40 + round * 30, 70 + round * 30);
        follow(&primary, &replica);
    }
    same(&primary, &replica);
    // rows go, and the replica is away for a megabyte of log and a compaction
    primary.sql("DELETE FROM notes WHERE id % 3 > 0", &[]).unwrap();
    long_rows(12);
    long_rows(13);
    let before = pio.image().len();
    let freed = primary.vacuum().unwrap();
    let s = primary.status().storage;
    assert!(freed > 0 && pio.image().len() < before * 3 / 4, "{before} bytes before, {} after", pio.image().len());
    assert!(s.pages - s.used_pages < 16 + s.pages / 8, "{} of {} pages free", s.pages - s.used_pages, s.pages);
    let pulled = follow(&primary, &replica);
    assert!(pulled >= 3, "{pulled} frames pulled");
    same(&primary, &replica);

    // both go on, each compacting its own file
    commit_batch(&primary, 0, 30, 2);
    notes(&primary, 400, 420);
    primary.vacuum().unwrap();
    let rbefore = rio.image().len();
    replica.vacuum().unwrap();
    assert!(rio.image().len() < rbefore, "the replica's file: {rbefore} bytes before, {} after", rio.image().len());
    follow(&primary, &replica);
    same(&primary, &replica);
    commit_batch(&primary, 30, 40, 3);
    follow(&primary, &replica);
    same(&primary, &replica);
}
