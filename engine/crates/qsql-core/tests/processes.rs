//! Several processes on one file (stage 9). In the simulation, several `Database`s on one
//! simulated file and one simulated machine (its locks and shared memory) take turns at
//! random, are killed at random writes and syncs, and lose their machine to a power loss:
//! every commit one of them acknowledged is seen by every statement any of them begins
//! afterwards, they answer alike, and a crash keeps exactly what was acknowledged (plus at
//! most the commit in flight). With real processes (this test binary run again as a child),
//! the same over the operating system's locks and shared memory, with kills.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use qsql_core::store::coord::{SimCoord, SimWorld};
use qsql_core::store::io::{Io, SimIo};
use qsql_core::*;

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn schema() -> Schema {
    Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global }
}

const SETUP: &str = "CREATE TABLE kv (id INTEGER PRIMARY KEY, n INTEGER, body TEXT, v VECTOR(300)); CREATE INDEX kv_n ON kv (n); CREATE RETRIEVAL INDEX kv_ri ON kv (body) VECTOR v; \
    CREATE TABLE counter (total INTEGER); INSERT INTO counter VALUES (0)";
const WORDS: [&str; 8] = ["river", "stone", "lantern", "harbor", "meadow", "copper", "willow", "ember"];

/// A simulated process's view of the shared file: the machine's page cache (the simulated
/// device), which it stops reaching when it is killed. Killed in the middle of a write, the
/// write lands whole, in part (some of its sectors) or not at all.
struct ProcessIo {
    file: Arc<SimIo>,
    dead: AtomicBool,
    /// Writes and syncs before the kill; u64::MAX: none planned.
    kill_at: AtomicU64,
    calls: AtomicU64,
    coord: Arc<SimCoord>,
    seed: u64,
}

impl ProcessIo {
    fn new(file: &Arc<SimIo>, coord: &Arc<SimCoord>, seed: u64) -> Arc<ProcessIo> {
        Arc::new(ProcessIo { file: file.clone(), dead: AtomicBool::new(false), kill_at: AtomicU64::new(u64::MAX), calls: AtomicU64::new(0), coord: coord.clone(), seed })
    }

    fn gone() -> io::Error {
        io::Error::other("the simulated process was killed")
    }

    fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.coord.kill();
    }

    /// Whether this call is the one the process dies at.
    fn dies_now(&self) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst) + 1 >= self.kill_at.load(Ordering::SeqCst)
    }
}

impl Io for ProcessIo {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Self::gone());
        }
        self.file.read_at(off, buf)
    }

    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Self::gone());
        }
        if self.dies_now() {
            // the write lands whole, as some of its sectors, or not at all
            let mut x = self.seed ^ off;
            match splitmix(&mut x) % 3 {
                0 => self.file.write_at(off, data)?,
                1 => {
                    for (i, sector) in data.chunks(512).enumerate() {
                        if splitmix(&mut x).is_multiple_of(2) {
                            self.file.write_at(off + i as u64 * 512, sector)?;
                        }
                    }
                }
                _ => {}
            }
            self.kill();
            return Err(Self::gone());
        }
        self.file.write_at(off, data)
    }

    fn sync(&self) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Self::gone());
        }
        if self.dies_now() {
            self.kill();
            return Err(Self::gone());
        }
        self.file.sync()
    }

    fn len(&self) -> io::Result<u64> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Self::gone());
        }
        self.file.len()
    }

    fn truncate(&self, len: u64) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Self::gone());
        }
        if self.dies_now() {
            self.kill();
            return Err(Self::gone());
        }
        self.file.truncate(len)
    }
}

struct Process {
    db: Option<Database>,
    io: Arc<ProcessIo>,
    /// The statements of a transaction it began, not yet committed: (id, Some((n, body)) or None).
    open: Option<Changes>,
}

struct Machine {
    file: Arc<SimIo>,
    world: Arc<SimWorld>,
    seed: u64,
    opened: u64,
}

impl Machine {
    fn new(seed: u64) -> Machine {
        Machine { file: Arc::new(SimIo::new()), world: SimWorld::new(), seed, opened: 0 }
    }

    fn options(&mut self, budget: bool) -> (Options, Arc<ProcessIo>) {
        let coord = self.world.process();
        self.opened += 1;
        let io = ProcessIo::new(&self.file, &coord, self.seed ^ self.opened << 40);
        let dyn_io: Arc<dyn Io> = io.clone();
        let options = Options {
            io: Some(dyn_io),
            coord: Some(coord),
            busy_timeout: Some(Duration::from_millis(5)),
            // small, so that checkpoints come often and the log is taken again
            checkpoint_bytes: Some(24 * 1024),
            memory_budget: budget.then_some(8 << 20),
            manual_embedding: true,
            ..Options::default()
        };
        (options, io)
    }

    fn create(&mut self) -> Process {
        let (options, io) = self.options(false);
        let db = Database::create_with("shared.qsql", schema(), options).unwrap();
        db.sql(SETUP, &[]).unwrap();
        Process { db: Some(db), io, open: None }
    }

    fn open(&mut self, budget: bool) -> Result<Process> {
        let (options, io) = self.options(budget);
        Ok(Process { db: Some(Database::open_with("shared.qsql", options)?), io, open: None })
    }
}

fn body(rng: &mut u64, id: i64) -> String {
    let n = 3 + splitmix(rng) % 40;
    let mut words: Vec<&str> = (0..n).map(|_| WORDS[(splitmix(rng) % WORDS.len() as u64) as usize]).collect();
    words.push(if id % 2 == 0 { "even" } else { "odd" });
    words.join(" ")
}

/// The vector of the rows with this `n` (those `stage` writes have none where 3 divides it).
fn vector(n: i64) -> Vec<f32> {
    let mut rng = n as u64;
    (0..300).map(|_| (splitmix(&mut rng) % 2001) as f32 / 1000.0 - 1.0).collect()
}

fn rows(db: &Database) -> Result<BTreeMap<i64, (i64, String)>> {
    let r = db.sql("SELECT id, n, body, v FROM kv ORDER BY id", &[])?.pop().unwrap();
    Ok(r.rows
        .into_iter()
        .map(|r| match (&r[0], &r[1], &r[2]) {
            (Value::Int(id), Value::Int(n), Value::Text(b)) => {
                assert!(r[3].is_null() || r[3] == Value::Vector(vector(*n)), "row {id} has the vector of another");
                (*id, (*n, b.clone()))
            }
            other => panic!("a row of kv: {other:?}"),
        })
        .collect())
}

/// The rows whose text holds `word`, by the retrieval index.
fn found(db: &Database, word: &str) -> Result<Vec<i64>> {
    let r = db.sql("SELECT id FROM retrieve(kv_ri, mode => 'lexical', text => $1) LIMIT 1000", &[Value::Text(word.into())])?.pop().unwrap();
    let mut ids: Vec<i64> = r.rows.into_iter().map(|r| if let Value::Int(i) = r[0] { i } else { panic!("{r:?}") }).collect();
    ids.sort();
    Ok(ids)
}

fn number(db: &Database, sql: &str, params: &[Value]) -> Result<i64> {
    match db.sql(sql, params)?.pop().unwrap().rows.pop().unwrap().pop().unwrap() {
        Value::Int(n) => Ok(n),
        other => panic!("{sql}: {other:?}"),
    }
}

/// What a transaction did to a row of kv: (id, the row it put or None for a delete).
type Change = (i64, Option<(i64, String)>);
type Changes = Vec<Change>;

/// The rows of kv, and the commits counted in `counter` (every transaction adds one: a
/// transaction that read a stale total would lose one).
#[derive(Clone, Debug, Default, PartialEq)]
struct Model {
    rows: BTreeMap<i64, (i64, String)>,
    total: i64,
}

fn apply(model: &mut BTreeMap<i64, (i64, String)>, changes: &[Change]) {
    for (id, row) in changes {
        match row {
            Some(r) => {
                model.insert(*id, r.clone());
            }
            None => {
                model.remove(id);
            }
        }
    }
}

/// Stage a random change to a few rows in the open transaction of `p`.
fn stage(db: &Database, rng: &mut u64, model: &BTreeMap<i64, (i64, String)>, out: &mut Changes) -> Result<()> {
    let id = (splitmix(rng) % 60) as i64;
    let mut seen = model.clone();
    apply(&mut seen, out);
    if seen.contains_key(&id) && splitmix(rng).is_multiple_of(3) {
        db.sql("DELETE FROM kv WHERE id = $1", &[Value::Int(id)])?;
        out.push((id, None));
    } else {
        let (n, b) = ((splitmix(rng) % 1000) as i64, body(rng, id));
        let v = if n % 3 == 0 { Value::Null } else { Value::Vector(vector(n)) };
        db.sql("INSERT OR REPLACE INTO kv VALUES ($1, $2, $3, $4)", &[Value::Int(id), Value::Int(n), Value::Text(b.clone()), v])?;
        out.push((id, Some((n, b))));
    }
    Ok(())
}

/// Several processes take turns at random: transactions (some held open across the turns
/// of others, who then find the write transaction busy), reads that must see every
/// acknowledged commit, checkpoints, VACUUM, and processes that close and open again.
/// Returns the busy errors, the kills, the machine crashes, and what the processes did to
/// keep up with each other.
fn run(seed: u64, steps: usize, kills: bool) -> (u64, u64, u64, db::Sharing) {
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut m = Machine::new(seed);
    let mut model = Model::default();
    let mut procs: Vec<Process> = vec![m.create()];
    for _ in 0..2 + splitmix(&mut rng) % 2 {
        let budget = splitmix(&mut rng).is_multiple_of(2);
        procs.push(m.open(budget).unwrap());
    }
    // the commit in flight in a killed process: it is in the log or it is not
    let mut in_doubt: Option<Changes> = None;
    // such a commit with no process left to tell: the next one that opens the file does
    let mut doubt: Option<Changes> = None;
    let (mut busy, mut killed, mut crashes) = (0u64, 0u64, 0u64);
    let mut done = db::Sharing::default();
    let mut count = |db: &Database| {
        let s = db.sharing_counts().unwrap();
        done.followed += s.followed;
        done.rebases += s.rebases;
        done.adopted_commits += s.adopted_commits;
        done.adopted_checkpoints += s.adopted_checkpoints;
    };
    for step in 0..steps {
        let i = (splitmix(&mut rng) % procs.len() as u64) as usize;
        if procs[i].db.is_none() {
            // a process that ended (or was killed) comes back
            let budget = splitmix(&mut rng).is_multiple_of(2);
            match m.open(budget) {
                Ok(p) => {
                    if let Some(changes) = doubt.take() {
                        resolve(p.db.as_ref().unwrap(), &mut model, changes, seed, step);
                    }
                    procs[i] = p;
                }
                Err(Error::Busy(_)) => busy += 1,
                Err(e) => panic!("seed {seed} step {step}: open: {e}"),
            }
            continue;
        }
        if kills && splitmix(&mut rng).is_multiple_of(150) {
            // the machine goes down: every process with it, and the writes not synced are
            // kept, torn or lost
            for p in procs.iter_mut() {
                if p.db.is_some() {
                    p.io.kill();
                    p.open = None;
                    std::mem::forget(p.db.take());
                }
            }
            m.world.crash();
            m.file.crash(seed ^ step as u64);
            crashes += 1;
            if let Some(changes) = in_doubt.take() {
                doubt = Some(changes);
            }
            continue;
        }
        if kills && in_doubt.is_none() && splitmix(&mut rng).is_multiple_of(25) {
            // this process dies at one of its next writes or syncs
            procs[i].io.kill_at.store(procs[i].io.calls.load(Ordering::SeqCst) + 1 + splitmix(&mut rng) % 12, Ordering::SeqCst);
        }
        let p = &mut procs[i];
        let db = p.db.as_ref().unwrap();
        let what = splitmix(&mut rng) % 100;
        if trace() {
            eprintln!("step {step}: process {i} does {what} (open {:?}, csn {}, kill at {})", p.open.as_ref().map(|o| o.len()), db.status().csn, p.io.kill_at.load(Ordering::SeqCst));
        }
        let mut close = false;
        let outcome: Result<()> = (|| {
            match what {
                // a transaction from begin to commit, or one step of one held open
                0..=44 => {
                    if p.open.is_none() {
                        db.sql("BEGIN", &[])?;
                        p.open = Some(Vec::new());
                    }
                    let mut changes = p.open.take().unwrap();
                    let r = stage(db, &mut rng, &model.rows, &mut changes);
                    p.open = Some(changes);
                    r?;
                    if !splitmix(&mut rng).is_multiple_of(3) {
                        db.sql("UPDATE counter SET total = total + 1", &[])?;
                        let changes = p.open.take().unwrap();
                        in_doubt = Some(changes.clone());
                        db.sql("COMMIT", &[])?;
                        in_doubt = None;
                        apply(&mut model.rows, &changes);
                        model.total += 1;
                    }
                }
                45..=49 => {
                    if p.open.take().is_some() {
                        db.sql("ROLLBACK", &[])?;
                    }
                }
                // what every acknowledged commit made, seen by a statement begun now
                50..=74 => {
                    let mut expected = model.rows.clone();
                    if let Some(own) = &p.open {
                        apply(&mut expected, own);
                    }
                    let got = rows(db)?;
                    assert_eq!(got, expected, "seed {seed} step {step}: process {i} reads other rows than were committed");
                    assert_eq!(total(db)?, model.total, "seed {seed} step {step}: process {i} counts other commits than were made");
                    if p.open.is_none() {
                        let word = WORDS[(splitmix(&mut rng) % WORDS.len() as u64) as usize];
                        let want: Vec<i64> = model.rows.iter().filter(|(_, (_, b))| b.split(' ').any(|w| w == word)).map(|(id, _)| *id).collect();
                        assert_eq!(found(db, word)?, want, "seed {seed} step {step}: process {i} finds other rows for {word}");
                        assert_eq!(number(db, "SELECT count(*) FROM kv WHERE (v IS NULL) <> (n % 3 = 0)", &[])?, 0, "seed {seed} step {step}: process {i} misses vectors");
                        let with: Vec<i64> = model.rows.values().map(|(n, _)| *n).filter(|n| n % 3 != 0).collect();
                        if !with.is_empty() {
                            let n = with[(splitmix(&mut rng) % with.len() as u64) as usize];
                            let nearest = "SELECT n FROM retrieve(kv_ri, mode => 'dense', vector => $1) LIMIT 1";
                            assert_eq!(number(db, nearest, &[Value::Vector(vector(n))])?, n, "seed {seed} step {step}: process {i} finds another vector");
                        }
                    }
                }
                75..=82 => {
                    if p.open.is_none() {
                        db.sql("CHECKPOINT", &[])?;
                    }
                }
                83..=86 => {
                    if p.open.is_none() {
                        db.sql("VACUUM", &[])?;
                    }
                }
                87..=91 => {
                    if p.open.is_none() {
                        db.check()?;
                    }
                }
                _ => close = true,
            }
            Ok(())
        })();
        if close && outcome.is_ok() {
            // the process ends (an open transaction goes with it)
            p.open = None;
            count(p.db.as_ref().unwrap());
            p.db = None;
            continue;
        }
        match outcome {
            Ok(()) => {}
            Err(Error::Busy(_)) => {
                busy += 1;
                // a statement that found the file busy did nothing; the transaction is
                // taken back
                if db_in_txn(p) {
                    p.db.as_ref().unwrap().sql("ROLLBACK", &[]).unwrap();
                }
                p.open = None;
                in_doubt = None;
            }
            Err(e) if p.io.dead.load(Ordering::SeqCst) => {
                if trace() {
                    eprintln!("  killed: {e}; in doubt {:?}", in_doubt.as_ref().map(|c| c.len()));
                }
                // killed: whatever it had begun is gone, and what it was committing is in
                // the log or not; the next statement of any process tells which
                let _ = e;
                killed += 1;
                p.open = None;
                // a dead process does nothing more, closing included
                std::mem::forget(p.db.take());
                if let Some(changes) = in_doubt.take() {
                    doubt = settle(&mut procs, &mut model, changes, seed, step);
                }
            }
            Err(e) => panic!("seed {seed} step {step}: process {i}: {e}"),
        }
        if p_dead(&procs[i]) && procs[i].db.is_some() {
            killed += 1;
            procs[i].open = None;
            std::mem::forget(procs[i].db.take());
            if let Some(changes) = in_doubt.take() {
                doubt = settle(&mut procs, &mut model, changes, seed, step);
            }
        }
    }
    if let Some(changes) = doubt.take() {
        let p = m.open(false).unwrap();
        resolve(p.db.as_ref().unwrap(), &mut model, changes, seed, steps);
        procs.push(p);
    }
    // every process that is left agrees with the model and with the others
    for (i, p) in procs.iter_mut().enumerate() {
        if let Some(db) = &p.db {
            if p.open.take().is_some() {
                db.sql("ROLLBACK", &[]).unwrap();
            }
            assert_eq!(rows(db).unwrap(), model.rows, "seed {seed}: process {i} at the end");
            assert_eq!(total(db).unwrap(), model.total, "seed {seed}: process {i} at the end");
            db.check().unwrap();
        }
    }
    let csns: Vec<u64> = procs.iter().filter_map(|p| p.db.as_ref()).map(|db| db.status().csn).collect();
    assert!(csns.windows(2).all(|w| w[0] == w[1]), "seed {seed}: processes at different commits: {csns:?}");
    for p in &procs {
        if let Some(db) = &p.db {
            count(db);
        }
    }
    procs.clear();
    // and a process that opens the file after all of them have closed
    let p = m.open(false).unwrap();
    let db = p.db.as_ref().unwrap();
    assert_eq!(rows(db).unwrap(), model.rows, "seed {seed}: a new open after all closed");
    assert_eq!(total(db).unwrap(), model.total, "seed {seed}: a new open after all closed");
    db.check().unwrap();
    (busy, killed, crashes, done)
}

fn trace() -> bool {
    std::env::var("QSQL_TRACE").is_ok()
}

fn db_in_txn(p: &Process) -> bool {
    p.db.as_ref().is_some_and(|db| db.in_transaction())
}

fn p_dead(p: &Process) -> bool {
    p.io.dead.load(Ordering::SeqCst)
}

/// The commit a killed process had in flight: in the model if the log has it. A survivor
/// that takes the commit lock adopts a frame the dead one wrote and did not publish (here
/// with a checkpoint, by a survivor that is not to die meanwhile); without one, the next
/// process to open the file finds it (returned).
fn settle(procs: &mut [Process], model: &mut Model, changes: Changes, seed: u64, step: usize) -> Option<Changes> {
    let Some(p) = procs.iter_mut().find(|p| !p_dead(p) && p.db.is_some()) else { return Some(changes) };
    p.io.kill_at.store(u64::MAX, Ordering::SeqCst);
    let db = p.db.as_ref().unwrap();
    if p.open.take().is_some() {
        db.sql("ROLLBACK", &[]).unwrap();
    }
    db.checkpoint().unwrap_or_else(|e| panic!("seed {seed} step {step}: a survivor's checkpoint: {e}"));
    resolve(db, model, changes, seed, step);
    None
}

fn resolve(db: &Database, model: &mut Model, changes: Changes, seed: u64, step: usize) {
    let mut with = model.clone();
    apply(&mut with.rows, &changes);
    with.total += 1;
    let got = Model { rows: rows(db).unwrap(), total: total(db).unwrap() };
    if trace() {
        eprintln!("  resolved: committed {}", got == with);
    }
    if got == with {
        *model = with;
    } else {
        assert_eq!(&got, model, "seed {seed} step {step}: after a kill the rows are neither as before nor as committed");
    }
}

fn total(db: &Database) -> Result<i64> {
    match db.sql("SELECT total FROM counter", &[])?.pop().unwrap().rows[0][0] {
        Value::Int(i) => Ok(i),
        ref v => panic!("total: {v:?}"),
    }
}

#[test]
fn processes_take_turns_and_see_every_commit() {
    let (mut busy, mut followed, mut rebases) = (0, 0, 0);
    for seed in 0..12 {
        let (b, _, _, s) = run(seed, 400, false);
        busy += b;
        followed += s.followed;
        rebases += s.rebases;
    }
    eprintln!("busy {busy}, commits of others applied {followed}, re-bases {rebases}");
    assert!(busy > 0, "no process ever found the write transaction busy");
    assert!(followed > 500 && rebases > 20, "followed {followed}, re-based {rebases}");
}

#[test]
fn processes_killed_at_random_writes_leave_the_others_going() {
    let (mut busy, mut killed, mut adopted, mut crashes) = (0, 0, (0, 0), 0);
    let seeds: Vec<u64> = match std::env::var("QSQL_SEED") {
        Ok(s) => vec![s.parse().unwrap()],
        Err(_) => (100..116).collect(),
    };
    for seed in seeds {
        let (b, k, c, s) = run(seed, 400, true);
        busy += b;
        killed += k;
        crashes += c;
        adopted.0 += s.adopted_commits;
        adopted.1 += s.adopted_checkpoints;
    }
    eprintln!("busy {busy}, killed {killed}, machine crashes {crashes}, adopted commits and checkpoints {adopted:?}");
    assert!(killed > 10 && crashes > 5, "{killed} kills, {crashes} crashes");
}

/// The last process to close takes the shared block's name with it, and whoever opens the
/// file next finds a new block under that name. So a process looks for the block once it
/// holds INIT, when nobody can be closing. One that had found it before, while the last
/// process was still closing, has the file alone with a block nobody else finds: every
/// later process is refused for as long as that one stays (what a process on Linux or
/// macOS did until the order was this one).
#[test]
fn the_shared_block_is_looked_for_when_no_process_can_be_closing() {
    let mut m = Machine::new(1);
    let last = m.create();
    // a process is about to open as the last one closes: it has the file alone, and the
    // next one shares it with that one
    let (options, _io) = m.options(false);
    drop(last);
    let a = Database::open_with("shared.qsql", options).unwrap();
    let b = m.open(false).unwrap();
    assert_eq!(a.sharing_counts().unwrap().members, 2);
    drop(b);
    // the same with the block found before the last one closed
    let (options, _io) = m.options(false);
    options.coord.as_ref().unwrap().attach().unwrap();
    drop(a);
    let _alone = Database::open_with("shared.qsql", options).unwrap();
    match m.open(false) {
        Err(Error::Busy(e)) => assert!(e.contains("shares no memory"), "{e}"),
        other => panic!("a process that shares no block with the one that has the file: {:?}", other.map(|_| ())),
    }
}

// ---- real processes: this test binary run again as a child (`child` below) ----

fn shared_options() -> Options {
    Options { processes: Some(true), manual_embedding: true, busy_timeout: Some(Duration::from_secs(20)), ..Options::default() }
}

/// Run this test binary as a child process in `role`.
fn spawn(role: &str, args: &[&str]) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads", "1", "-q"])
        .env("QSQL_CHILD", std::iter::once(role).chain(args.iter().copied()).collect::<Vec<_>>().join("\u{1f}"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap()
}

/// What a child process does: nothing unless it is one.
#[test]
fn child() {
    let Ok(job) = std::env::var("QSQL_CHILD") else { return };
    let args: Vec<&str> = job.split('\u{1f}').collect();
    let path = std::path::Path::new(args[1]);
    let out = |line: String| {
        use std::io::Write;
        let mut o = std::io::stdout().lock();
        // (the test harness of the child writes on the same stream)
        writeln!(o, "@@ {line}").unwrap();
        o.flush().unwrap();
    };
    match args[0] {
        // transactions until killed: each adds a row to `log` and one to the counter, so
        // that the two agree at every commit
        "writer" => {
            let db = Database::open_with(path, shared_options()).unwrap();
            let me: i64 = args[2].parse().unwrap();
            let journal = std::env::var("QSQL_JOURNAL").ok().map(|d| std::fs::File::create(std::path::Path::new(&d).join(format!("w{me}.txt"))).unwrap());
            out("ready".into());
            for i in 0.. {
                let r = (|| -> Result<u64> {
                    db.sql("BEGIN", &[])?;
                    db.sql("INSERT INTO log (who, n) VALUES ($1, $2)", &[Value::Int(me), Value::Int(i)])?;
                    db.sql("UPDATE counter SET total = total + 1", &[])?;
                    db.commit()
                })();
                match r {
                    Ok(csn) => {
                        if let Some(j) = &journal {
                            use std::io::Write;
                            let id = int(&db, "SELECT max(id) FROM log");
                            writeln!(&*j, "{me} {i} {csn} {id}").unwrap();
                        }
                    }
                    Err(Error::Busy(_)) => {
                        let _ = db.sql("ROLLBACK", &[]);
                    }
                    Err(e) => panic!("writer {me}: {e}"),
                }
                if i % 50 == 0 {
                    // the two agree in every state this process sees
                    let off = int(&db, "SELECT (SELECT count(*) FROM log) - (SELECT total FROM counter)");
                    assert_eq!(off, 0, "writer {me} sees rows and a total that do not agree");
                }
                if args.get(3).is_some_and(|n| i + 1 >= n.parse::<i64>().unwrap()) {
                    break;
                }
            }
            out("done".into());
        }
        // a line from the parent names the value it has just committed; the next statement
        // here must see it
        "echo" => {
            let db = Database::open_with(path, shared_options()).unwrap();
            out("ready".into());
            let mut line = String::new();
            while std::io::stdin().read_line(&mut line).unwrap() > 0 {
                let want: i64 = line.trim().parse().unwrap();
                out(int(&db, "SELECT n FROM fresh").to_string());
                let _ = want;
                line.clear();
            }
        }
        // transactions for a while; then how many, and the longest one took
        "steady" => {
            let db = Database::open_with(path, shared_options()).unwrap();
            let me: i64 = args[2].parse().unwrap();
            let secs: u64 = args[3].parse().unwrap();
            out("ready".into());
            let mut line = String::new();
            // all start together
            std::io::stdin().read_line(&mut line).unwrap();
            let start = std::time::Instant::now();
            let (mut commits, mut longest) = (0u64, Duration::ZERO);
            let mut phases = [Duration::ZERO; 3];
            while start.elapsed() < Duration::from_secs(secs) {
                let t = std::time::Instant::now();
                db.sql("BEGIN", &[]).unwrap();
                let t1 = std::time::Instant::now();
                db.sql("INSERT INTO log (who, n) VALUES ($1, $2)", &[Value::Int(me), Value::Int(commits as i64)]).unwrap();
                db.sql("UPDATE counter SET total = total + 1", &[]).unwrap();
                let t2 = std::time::Instant::now();
                db.sql("COMMIT", &[]).unwrap();
                phases[0] += t1 - t;
                phases[1] += t2 - t1;
                phases[2] += t2.elapsed();
                longest = longest.max(t.elapsed());
                commits += 1;
            }
            if std::env::var("QSQL_PHASES").is_ok() {
                eprintln!("writer {me}: begin {:?}, statements {:?}, commit {:?} on average", phases[0] / commits as u32, phases[1] / commits as u32, phases[2] / commits as u32);
            }
            out(format!("{commits} {}", longest.as_millis()));
        }
        // the model of a retrieval index, registered here: how many texts it was sent
        "embedder" => {
            let options = Options { manual_embedding: false, embedders: vec![("m".into(), Arc::new(Counting) as Arc<dyn Embedder>)], ..shared_options() };
            let db = Database::open_with(path, options).unwrap();
            out("ready".into());
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            db.stop_background();
            out(SENT.load(Ordering::SeqCst).to_string());
        }
        // the file opened when the parent says so, and closed when it says so again
        "opener" => {
            out("ready".into());
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            match Database::open_with(path, shared_options()) {
                Ok(db) => {
                    out(format!("opened {}", int(&db, "SELECT count(*) FROM t")));
                    let _ = std::io::stdin().read_line(&mut line);
                    drop(db);
                }
                Err(e) => out(format!("failed: {e}")),
            }
        }
        // what `api_two_processes` of the SQLite comparison does in the second process
        "second" => {
            let db = Database::open_with(path, shared_options()).unwrap_or_else(|e| panic!("open: {e}"));
            out(int(&db, "SELECT count(*) FROM t").to_string());
            db.sql("INSERT INTO t VALUES (2)", &[]).unwrap();
            drop(db);
            out("closed".into());
        }
        other => panic!("no such role {other}"),
    }
    std::process::exit(0);
}

fn int(db: &Database, sql: &str) -> i64 {
    match db.sql(sql, &[]).unwrap().pop().unwrap().rows[0][0] {
        Value::Int(i) => i,
        ref v => panic!("{sql}: {v:?}"),
    }
}

fn line(child: &mut std::process::Child, reader: &mut impl std::io::BufRead) -> String {
    loop {
        let mut s = String::new();
        reader.read_line(&mut s).unwrap();
        assert!(!s.is_empty(), "the child ended: {:?}", child.try_wait());
        if let Some(l) = s.trim().strip_prefix("@@ ") {
            return l.to_string();
        }
    }
}

/// A second process reads and writes while the first has the file open (the SQLite
/// comparison's `api_two_processes`).
#[test]
fn a_second_process_reads_and_writes_while_the_first_has_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.qsql");
    let db = Database::create_with(&path, schema(), shared_options()).unwrap();
    db.sql("CREATE TABLE t (n INTEGER)", &[]).unwrap();
    db.sql("INSERT INTO t VALUES (1)", &[]).unwrap();
    let mut c = spawn("second", &[path.to_str().unwrap()]);
    let mut r = std::io::BufReader::new(c.stdout.take().unwrap());
    assert_eq!(line(&mut c, &mut r), "1");
    assert_eq!(line(&mut c, &mut r), "closed");
    assert!(c.wait().unwrap().success());
    assert_eq!(int(&db, "SELECT count(*) FROM t"), 2);
    // and the first, closing last, leaves a file that opens as it should
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(int(&db, "SELECT count(*) FROM t"), 2);
    db.check().unwrap();
}

/// A commit in one process is seen by the very next statement of another, round after
/// round.
#[test]
fn a_commit_is_seen_by_the_next_statement_of_another_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.qsql");
    let db = Database::create_with(&path, schema(), shared_options()).unwrap();
    db.sql("CREATE TABLE fresh (n INTEGER); INSERT INTO fresh VALUES (0)", &[]).unwrap();
    let mut c = spawn("echo", &[path.to_str().unwrap()]);
    let mut r = std::io::BufReader::new(c.stdout.take().unwrap());
    let mut w = c.stdin.take().unwrap();
    assert_eq!(line(&mut c, &mut r), "ready");
    for n in 1..=2000i64 {
        db.sql("UPDATE fresh SET n = $1", &[Value::Int(n)]).unwrap();
        use std::io::Write;
        writeln!(w, "{n}").unwrap();
        w.flush().unwrap();
        assert_eq!(line(&mut c, &mut r), n.to_string(), "round {n}");
    }
    drop(w);
    assert!(c.wait().unwrap().success());
}

/// Writers in several processes, some of them killed at random moments: the others go on
/// at once, every state any of them sees is whole, and the file is whole at the end.
#[test]
fn writers_killed_at_random_moments_leave_the_others_going() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kills.qsql");
    let p = path.to_str().unwrap();
    {
        let db = Database::create_with(&path, schema(), Options { checkpoint_bytes: Some(256 << 10), ..shared_options() }).unwrap();
        db.sql("CREATE TABLE log (id INTEGER PRIMARY KEY, who INTEGER, n INTEGER); CREATE TABLE counter (total INTEGER); INSERT INTO counter VALUES (0)", &[]).unwrap();
        let mut rng = 0x5EEDu64;
        let mut children: Vec<std::process::Child> = (0..4).map(|i| spawn("writer", &[p, &i.to_string()])).collect();
        let mut kills = 0;
        let start = std::time::Instant::now();
        let mut next = 4;
        while start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50 + splitmix(&mut rng) % 400));
            let k = (splitmix(&mut rng) % children.len() as u64) as usize;
            children[k].kill().unwrap();
            children[k].wait().unwrap();
            kills += 1;
            children[k] = spawn("writer", &[p, &next.to_string()]);
            next += 1;
            // this process reads, checkpoints and compacts meanwhile
            assert_eq!(int(&db, "SELECT (SELECT count(*) FROM log) - (SELECT total FROM counter)"), 0, "after {kills} kills");
            match splitmix(&mut rng) % 4 {
                0 => db.checkpoint().unwrap(),
                1 => {
                    db.vacuum().unwrap();
                }
                _ => {}
            }
        }
        for mut c in children {
            c.kill().unwrap();
            c.wait().unwrap();
        }
        let (rows, total) = (int(&db, "SELECT count(*) FROM log"), int(&db, "SELECT total FROM counter"));
        assert_eq!(rows, total);
        assert!(rows > 100, "{rows} commits in all");
        db.check().unwrap();
        eprintln!("{kills} kills, {rows} commits");
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(int(&db, "SELECT count(*) FROM log"), int(&db, "SELECT total FROM counter"));
    db.check().unwrap();
}

/// Eight processes write as fast as they can: each gets turns, in the order they asked,
/// and none waits anywhere near the busy timeout.
#[test]
fn writers_in_eight_processes_take_turns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fair.qsql");
    let p = path.to_str().unwrap();
    let db = Database::create_with(&path, schema(), shared_options()).unwrap();
    db.sql("CREATE TABLE log (id INTEGER PRIMARY KEY, who INTEGER, n INTEGER); CREATE TABLE counter (total INTEGER); INSERT INTO counter VALUES (0)", &[]).unwrap();
    drop(db);
    let n: usize = std::env::var("QSQL_WRITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
    let mut children: Vec<_> = (0..n)
        .map(|i| {
            let mut c = spawn("steady", &[p, &i.to_string(), "8"]);
            let r = std::io::BufReader::new(c.stdout.take().unwrap());
            (c, r)
        })
        .collect();
    for (c, r) in &mut children {
        assert_eq!(line(c, r), "ready");
    }
    for (c, _) in &mut children {
        use std::io::Write;
        writeln!(c.stdin.as_mut().unwrap()).unwrap();
    }
    let mut results = Vec::new();
    for (mut c, mut r) in children {
        let l = line(&mut c, &mut r);
        let mut parts = l.split(' ').map(|x| x.parse::<u64>().unwrap());
        results.push((parts.next().unwrap(), parts.next().unwrap()));
        assert!(c.wait().unwrap().success());
    }
    eprintln!("commits and longest transaction (ms) per process: {results:?}");
    let all: u64 = results.iter().map(|r| r.0).sum();
    for (commits, longest) in &results {
        assert!(*commits * n as u64 * 3 >= all, "a process got {commits} of {all} commits: {results:?}");
        assert!(*longest < 2_000, "a transaction took {longest} ms: {results:?}");
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(int(&db, "SELECT count(*) FROM log"), all as i64);
    assert_eq!(int(&db, "SELECT total FROM counter"), all as i64);
    db.check().unwrap();
}

/// A process in the role `opener`, waiting to be told to open the file.
fn opener(path: &std::path::Path) -> (std::process::Child, std::io::BufReader<std::process::ChildStdout>) {
    let mut c = spawn("opener", &[path.to_str().unwrap()]);
    let mut r = std::io::BufReader::new(c.stdout.take().unwrap());
    assert_eq!(line(&mut c, &mut r), "ready");
    (c, r)
}

/// Tell an `opener` to go on (to open, then to close). One that has ended is not told.
fn go(c: &mut std::process::Child) {
    use std::io::Write;
    let _ = writeln!(c.stdin.as_mut().unwrap());
}

/// A file nobody has open is opened by eight processes at the same moment, time after
/// time: each of them gets it. (On macOS the block they share is given its length once, by
/// one of them, and another that found it new at the same moment ended with "Invalid
/// argument".)
#[test]
fn processes_that_open_a_file_at_the_same_moment_all_get_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("at-once.qsql");
    let db = Database::create_with(&path, schema(), shared_options()).unwrap();
    db.sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)", &[]).unwrap();
    // (the last process to leave takes the shared block with it: the next ones make it anew)
    drop(db);
    let rounds: usize = std::env::var("QSQL_OPEN_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    for round in 0..rounds {
        let mut children: Vec<_> = (0..8).map(|_| opener(&path)).collect();
        for (c, _) in &mut children {
            go(c);
        }
        let answers: Vec<String> = children.iter_mut().map(|(c, r)| line(c, r)).collect();
        for (c, _) in &mut children {
            go(c);
        }
        for (mut c, _) in children {
            assert!(c.wait().unwrap().success());
        }
        assert!(answers.iter().all(|a| a == "opened 1"), "round {round}: {answers:?}");
    }
    let db = Database::open(&path).unwrap();
    db.check().unwrap();
}

/// A process opens the file while the last one that had it is closing: it has the file
/// alone then, and the next process to open it shares it with that one. (On Linux and
/// macOS the last process to close takes the shared block's name away as it goes. One that
/// had found the block before that was left with a block nobody else could find, and every
/// later process was refused, `shares no memory`, for as long as that one had the file.)
#[test]
fn a_process_that_opens_as_the_last_one_closes_shares_the_file_with_the_next() {
    let dir = tempfile::tempdir().unwrap();
    // how long after the close has begun the other process is told to open, in microseconds
    let after = [0u64, 100, 300, 600, 1_000, 2_000, 4_000];
    let rounds: usize = std::env::var("QSQL_OPEN_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(21);
    for round in 0..rounds {
        let path = dir.path().join(format!("as-it-closes-{round}.qsql"));
        let db = Database::create_with(&path, schema(), shared_options()).unwrap();
        db.sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)", &[]).unwrap();
        // something for the close to do: commits that no checkpoint holds yet
        db.sql("CREATE TABLE filler (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
        for i in 0..200 {
            db.sql("INSERT INTO filler (body) VALUES ($1)", &[Value::Text(format!("{i:0>400}"))]).unwrap();
        }
        let (mut a, mut ra) = opener(&path);
        let closing = std::thread::spawn(move || drop(db));
        std::thread::sleep(Duration::from_micros(after[round % after.len()]));
        go(&mut a);
        closing.join().unwrap();
        assert_eq!(line(&mut a, &mut ra), "opened 1", "round {round}: the one that opened as the file was closed");
        let (mut b, mut rb) = opener(&path);
        go(&mut b);
        let second = line(&mut b, &mut rb);
        go(&mut a);
        go(&mut b);
        assert!(a.wait().unwrap().success() && b.wait().unwrap().success());
        assert_eq!(second, "opened 1", "round {round}: the next one");
    }
}

static SENT: AtomicU64 = AtomicU64::new(0);

/// A model that counts the texts it is sent.
struct Counting;

impl Embedder for Counting {
    fn dim(&self) -> usize {
        4
    }

    fn embed(&self, texts: &[String], _query: bool) -> std::result::Result<Vec<Vec<f32>>, EmbedError> {
        SENT.fetch_add(texts.len() as u64, Ordering::SeqCst);
        // a model that takes its time
        std::thread::sleep(Duration::from_millis(2));
        Ok(texts.iter().map(|t| (0..4).map(|i| (t.len() + i) as f32).collect()).collect())
    }
}

/// Five processes have the model of an asynchronous retrieval index; the rows written by
/// another one are embedded once each, whichever of the five does it.
#[test]
fn a_model_in_five_processes_is_sent_every_text_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("embed.qsql");
    let p = path.to_str().unwrap();
    let db = Database::create_with(&path, schema(), shared_options()).unwrap();
    db.sql("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT); CREATE RETRIEVAL INDEX docs_ri ON docs (body) EMBED WITH 'm' DIMENSION 4 ASYNC", &[]).unwrap();
    let mut children: Vec<_> = (0..5)
        .map(|_| {
            let mut c = spawn("embedder", &[p]);
            let r = std::io::BufReader::new(c.stdout.take().unwrap());
            (c, r)
        })
        .collect();
    for (c, r) in &mut children {
        assert_eq!(line(c, r), "ready");
    }
    let n = 600;
    for i in 0..n {
        db.sql("INSERT INTO docs VALUES ($1, $2)", &[Value::Int(i), Value::Text(format!("文件 {i} 的內容"))]).unwrap();
    }
    let start = std::time::Instant::now();
    loop {
        let st = db.retrieval_status();
        let ri = st.iter().find(|s| s.name == "docs_ri").unwrap();
        if ri.pending == 0 && ri.chunks == n as usize {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "still waiting: {} of {} chunks", ri.pending, ri.chunks);
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut sent = 0;
    for (mut c, mut r) in children {
        use std::io::Write;
        writeln!(c.stdin.as_mut().unwrap()).unwrap();
        sent += line(&mut c, &mut r).parse::<u64>().unwrap();
        assert!(c.wait().unwrap().success());
    }
    assert_eq!(sent, n as u64, "texts sent to the model in all processes");
    let hits = db.sql("SELECT id FROM retrieve(docs_ri, mode => 'dense', vector => $1) LIMIT 5", &[Value::Text("[1,2,3,4]".into())]);
    let _ = hits;
    db.check().unwrap();
}

/// A replica (the server's `--replica-of`) holds its file: another process may read it and
/// not write it, and may write it once the replica is gone.
#[test]
fn another_process_reads_a_replicas_file_and_does_not_write_it() {
    let mut m = Machine::new(7);
    let first = m.create();
    first.db.as_ref().unwrap().sql("INSERT INTO kv (id, n, body) VALUES (1, 1, 'river')", &[]).unwrap();
    drop(first);
    // the primary: a copy of the file, written to elsewhere
    let primary_io = Arc::new(SimIo::from_image(m.file.image()));
    let primary = Database::open_with("primary.qsql", Options { io: Some(primary_io.clone() as Arc<dyn Io>), log_retain_bytes: 8 << 20, manual_embedding: true, ..Options::default() }).unwrap();
    primary.sql("INSERT INTO kv (id, n, body) VALUES (2, 2, 'stone')", &[]).unwrap();
    let (mut replica_options, _io) = m.options(false);
    replica_options.read_only = true;
    let replica = Database::open_with("shared.qsql", replica_options).unwrap();
    let other = m.open(false).unwrap();
    let other = other.db.as_ref().unwrap();
    for (csn, payload) in primary.log_since(replica.status().csn).unwrap().unwrap() {
        replica.apply_log(csn, &payload).unwrap();
    }
    assert_eq!(rows(other).unwrap().len(), 2, "the other process reads what the replica applied");
    let e = other.sql("INSERT INTO kv (id, n, body) VALUES (3, 3, 'ember')", &[]).unwrap_err().to_string();
    assert!(e.contains("replica"), "{e}");
    assert!(other.checkpoint().is_err());
    assert_eq!(rows(other).unwrap().len(), 2);
    drop(replica);
    other.sql("INSERT INTO kv (id, n, body) VALUES (3, 3, 'ember')", &[]).unwrap();
    assert_eq!(rows(other).unwrap().len(), 3);
}

/// A process that keeps the log for its replicas (the server, `--log-retain`) hands out the
/// commits another process made, also across that one's checkpoints.
#[test]
fn the_log_kept_for_replicas_holds_the_commits_of_other_processes() {
    let mut m = Machine::new(9);
    let first = m.create();
    drop(first);
    let (mut options, _io) = m.options(false);
    options.log_retain_bytes = 8 << 20;
    // (a process alone keeps the locks between uses, and lets them go within a round of its
    // follower thread once another comes)
    options.busy_timeout = Some(Duration::from_secs(2));
    let server = Database::open_with("shared.qsql", options).unwrap();
    // a replica bootstrapped from a copy of the file
    let mut image = Vec::new();
    server.backup(&mut image).unwrap();
    let replica_io = Arc::new(SimIo::from_image(image));
    let replica = Database::open_with("replica.qsql", Options { io: Some(replica_io as Arc<dyn Io>), read_only: true, manual_embedding: true, ..Options::default() }).unwrap();
    let (mut options, _io) = m.options(false);
    options.busy_timeout = Some(Duration::from_secs(2));
    let w = Database::open_with("shared.qsql", options).unwrap();
    let w = &w;
    let mut rng = 3u64;
    for round in 0..6 {
        for i in 0..40 {
            let id = round * 40 + i;
            w.sql("INSERT INTO kv (id, n, body) VALUES ($1, $2, $3)", &[Value::Int(id), Value::Int(id), Value::Text(body(&mut rng, id))]).unwrap();
        }
        w.checkpoint().unwrap();
        let frames = server.log_since(replica.status().csn).unwrap().unwrap_or_else(|| panic!("round {round}: the log is not kept"));
        for (csn, payload) in frames {
            replica.apply_log(csn, &payload).unwrap();
        }
        assert_eq!(rows(&replica).unwrap(), rows(w).unwrap(), "round {round}");
    }
    replica.check().unwrap();
}

/// A process that stops (suspended between two statements) keeps the checkpoint it reads:
/// the others commit, checkpoint and VACUUM meanwhile without waiting for it, the file grows
/// by no more than that checkpoint's pages, the stopped one answers right when it goes on,
/// and the room comes back once it has moved on.
#[test]
fn a_stopped_reader_holds_its_checkpoint_and_nobody_waits_for_it() {
    let mut m = Machine::new(11);
    // (VACUUM waits up to the busy timeout for the others to move on: for the stopped one,
    // all of it, five times)
    let (mut options, _io) = m.options(false);
    options.busy_timeout = Some(Duration::from_millis(500));
    let w = Database::create_with("shared.qsql", schema(), options).unwrap();
    w.sql(SETUP, &[]).unwrap();
    let w = &w;
    let mut rng = 5u64;
    for id in 0..300 {
        w.sql("INSERT INTO kv (id, n, body) VALUES ($1, $2, $3)", &[Value::Int(id), Value::Int(id), Value::Text(body(&mut rng, id))]).unwrap();
    }
    w.checkpoint().unwrap();
    let (mut options, _io) = m.options(false);
    options.busy_timeout = Some(Duration::from_secs(2));
    let r = Database::open_with("shared.qsql", options).unwrap();
    let r = &r;
    let before = rows(r).unwrap();
    r.set_following(false);
    let at_pause = m.file.len().unwrap();
    // everything is written again, several times over, with checkpoints and compactions
    for round in 0..5 {
        for id in 0..300 {
            w.sql("UPDATE kv SET n = $2, body = $3 WHERE id = $1", &[Value::Int(id), Value::Int(round * 1000 + id), Value::Text(body(&mut rng, id))]).unwrap();
        }
        w.checkpoint().unwrap();
        w.vacuum().unwrap();
    }
    let grown = m.file.len().unwrap();
    // the writer's own data and the pinned checkpoint's, and not five rounds of it
    assert!(grown < 3 * at_pause, "the file went from {at_pause} to {grown} bytes");
    assert_ne!(before, rows(w).unwrap());
    // the reader goes on: its next statement sees what is committed now
    assert_eq!(rows(r).unwrap(), rows(w).unwrap());
    r.check().unwrap();
    // going on, it has moved to the newest checkpoint (its log was taken again): the room it
    // held comes back
    r.set_following(true);
    assert!(r.sharing_counts().unwrap().rebases > 0);
    w.checkpoint().unwrap();
    w.vacuum().unwrap();
    let after = m.file.len().unwrap();
    assert!(after < grown, "{grown} bytes before, {after} after");
}
