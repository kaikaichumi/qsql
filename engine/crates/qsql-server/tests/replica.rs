//! A primary and its replica as two processes: the replica pulls the primary's log and
//! answers as the primary does, also after the primary was stopped and started again.
//!
//! A server is stopped by ending its process, so a primary that comes back has replayed its
//! log since the last checkpoint. Until 0.14.0 it then answered every `GET /db/NAME/log`
//! with `"retained": true` and no frame, for the commits before it was stopped and for
//! every one it made afterwards: its replicas stayed where they were and said nothing.
//! Now it hands out the log since that checkpoint, so a replica that had got that far goes
//! on, and one that had not is told to start over from a copy of the file.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Server {
    child: Child,
    port: u16,
    /// The file that takes what it prints, and how long that file was before it started
    /// (a server that is started again in the same directory writes on in the same file).
    log: (PathBuf, usize),
}

/// One request to a server on this machine, and its status and JSON answer.
fn ask(port: u16, method: &str, path: &str, body: &Value) -> std::io::Result<(u16, Value)> {
    let body = serde_json::to_vec(body).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    let answer = String::from_utf8(answer).expect("an answer in UTF-8");
    let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).expect("a status");
    Ok((status, serde_json::from_str(body).expect("a JSON body")))
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A port nothing listens on, which no other test of this program was given.
///
/// A port is not taken until its server listens, and it is free again whenever that
/// server is stopped: a replica's for as long as its primary is filled, a primary's
/// between its stop and its start. The tests run side by side, and the system may give one
/// of them the port another was given and does not hold at that moment (Linux draws it at
/// random from some 7,000). The server that comes second then cannot listen, its test
/// talks to the other test's server, and fails on whatever that one answers, or on a
/// refused connection once it is stopped.
fn free_port() -> u16 {
    static GIVEN: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    let mut given = GIVEN.lock().unwrap();
    loop {
        let port = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        if !given.contains(&port) {
            given.push(port);
            return port;
        }
    }
}

impl Server {
    /// Start a server on `port` and wait until it listens. A replica listens too.
    fn start(dir: &Path, port: u16, more: &[&str]) -> Server {
        Server::spawn(dir, port, more).listening()
    }

    /// Wait for the line the server prints once it listens. That a connection to its port
    /// is accepted does not say as much: whatever listens there accepts it.
    fn listening(mut self) -> Server {
        let started = Instant::now();
        while !self.said().contains("qsql-server listening on") {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("the server for port {} ended before it listened ({status}); it said:\n{}", self.port, self.said());
            }
            assert!(started.elapsed() < Duration::from_secs(30), "the server for port {} did not start; it said:\n{}", self.port, self.said());
            std::thread::sleep(Duration::from_millis(5));
        }
        self
    }

    /// What the server prints goes to a file beside its directory (a pipe would have to be
    /// read while the server runs).
    fn spawn(dir: &Path, port: u16, more: &[&str]) -> Server {
        let log = dir.with_extension("log");
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
        let before = file.metadata().unwrap().len() as usize;
        let child = Command::new(env!("CARGO_BIN_EXE_qsql-server"))
            .arg("--data-dir")
            .arg(dir)
            .arg("--port")
            .arg(port.to_string())
            .args(more)
            .stdout(Stdio::null())
            .stderr(file)
            .spawn()
            .unwrap();
        Server { child, port, log: (log, before) }
    }

    /// What this server has printed so far.
    fn said(&self) -> String {
        let all = std::fs::read(&self.log.0).unwrap_or_default();
        String::from_utf8_lossy(&all[self.log.1.min(all.len())..]).into_owned()
    }

    fn primary(dir: &Path, port: u16) -> Server {
        Server::start(dir, port, &["--log-retain", "67108864"])
    }

    fn replica(dir: &Path, port: u16, primary: u16) -> Server {
        Server::start(dir, port, &Server::replica_of(primary).iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn replica_of(primary: u16) -> Vec<String> {
        ["--replica-of", &format!("http://127.0.0.1:{primary}"), "--db", "kb", "--pull-ms", "50"].map(String::from).to_vec()
    }

    fn call(&self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        match ask(self.port, method, path, body) {
            Ok(answer) => answer,
            Err(e) => panic!("{method} {path} to the server on port {}: {e}; it said:\n{}", self.port, self.said()),
        }
    }

    fn sql(&self, sql: &str) -> Value {
        let (status, answer) = self.call("POST", "/db/kb/sql", &json!({ "sql": sql }));
        assert_eq!(status, 200, "{sql}: {answer}");
        answer["results"].as_array().and_then(|r| r.last()).map(|r| r["rows"].clone()).unwrap_or(Value::Null)
    }

    fn csn(&self) -> u64 {
        self.call("GET", "/db/kb/status", &json!({})).1["csn"].as_u64().expect("a commit number")
    }

    /// Rows of 600 bytes and more, one commit each: a few dozen take the log past its first
    /// segments (one page, then two, then four).
    fn insert(&self, from: u32, to: u32) {
        for i in from..to {
            self.sql(&format!("INSERT INTO t VALUES ({i}, '{}')", "颱風停班停課公告".repeat(25 + i as usize % 9)));
        }
    }

    fn answers(&self) -> Value {
        json!([self.sql("SELECT count(*), sum(id), sum(length(body)) FROM t"), self.sql("SELECT id, length(body) FROM t ORDER BY id DESC LIMIT 5")])
    }
}

/// Stands before a primary and passes on what it is asked, except that it gives the next
/// `lies` answers about the log as a primary before 0.14.0 gives them once it was started
/// again: a commit ahead of whoever asks, and no frame.
struct StandIn {
    port: u16,
    lies: Arc<AtomicUsize>,
    asked: Arc<AtomicUsize>,
}

impl StandIn {
    fn before(primary: u16) -> StandIn {
        let port = free_port();
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let (lies, asked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (left, count) = (lies.clone(), asked.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let Some(path) = head.split_whitespace().nth(1) else { continue };
                // a primary that is gone answers nothing: the connection is closed
                let Ok((status, mut answer)) = ask(primary, "GET", path, &json!({})) else { continue };
                if path.contains("/log?") {
                    count.fetch_add(1, Ordering::SeqCst);
                    if left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                        answer = json!({ "retained": true, "csn": answer["csn"].as_u64().expect("a commit number") + 1, "frames": [] });
                    }
                }
                let body = serde_json::to_vec(&answer).unwrap();
                let _ = stream.write_all(format!("HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        StandIn { port, lies, asked }
    }

    /// Give the next `n` answers about the log as such a primary does, and come back once
    /// they are given and some true ones after them.
    fn lie(&self, n: usize) {
        self.lies.store(n, Ordering::SeqCst);
        let until = self.asked.load(Ordering::SeqCst) + n + 3;
        let started = Instant::now();
        while self.asked.load(Ordering::SeqCst) < until {
            assert!(started.elapsed() < Duration::from_secs(20), "the replica asks no more");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The replica answers as the primary does, within some seconds.
fn follows(primary: &Server, replica: &Server) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        if primary.csn() == replica.csn() && primary.answers() == replica.answers() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A primary with a table of forty rows, checkpointed, and a copy of its file for a replica.
fn primary_and_a_copy(dir: &Path, port: u16) -> Server {
    let primary = Server::primary(&dir.join("p"), port);
    assert_eq!(primary.call("POST", "/db/kb", &json!({ "dim": 0 })).0, 201);
    primary.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)");
    primary.insert(0, 40);
    primary.sql("CHECKPOINT");
    std::fs::create_dir_all(dir.join("r")).unwrap();
    std::fs::copy(dir.join("p").join("kb.qsql"), dir.join("r").join("kb.qsql")).unwrap();
    primary
}

#[test]
fn a_replica_goes_on_after_its_primary_was_stopped_and_started() {
    let dir = tempfile::tempdir().unwrap();
    let (p, r) = (free_port(), free_port());
    let mut primary = primary_and_a_copy(dir.path(), p);
    let replica = Server::replica(&dir.path().join("r"), r, p);
    primary.insert(40, 70);
    assert!(follows(&primary, &replica), "the replica follows a primary that runs");

    let mut next = 70;
    for round in 0..4 {
        let csn = primary.csn();
        drop(primary);
        primary = Server::primary(&dir.path().join("p"), p);
        assert_eq!(primary.csn(), csn, "round {round}: the primary has its commits");
        primary.insert(next, next + 3);
        next += 3;
        assert!(follows(&primary, &replica), "round {round}: the replica has what the primary committed after it was started again");
        if round == 1 {
            // the next stop comes right after a checkpoint
            primary.sql("CHECKPOINT");
        } else if round == 2 {
            // and the one after it with many commits since the last one
            primary.insert(next, next + 40);
            next += 40;
            assert!(follows(&primary, &replica), "round {round}");
        }
    }
    assert_eq!(replica.sql("SELECT check()"), json!([[1]]));
    assert_eq!(replica.call("POST", "/db/kb/sql", &json!({ "sql": "INSERT INTO t VALUES (100000, 'x')" })).0, 400, "a replica takes no writes");
}

#[test]
fn a_replica_that_lacks_what_the_primary_no_longer_has_is_told_to_start_over() {
    let dir = tempfile::tempdir().unwrap();
    let (p, r) = (free_port(), free_port());
    let primary = primary_and_a_copy(dir.path(), p);
    // the primary moves on and checkpoints while no replica runs, then is stopped and started
    primary.insert(40, 60);
    primary.sql("CHECKPOINT");
    primary.insert(60, 65);
    drop(primary);
    let primary = Server::primary(&dir.path().join("p"), p);

    // the copy is from before that checkpoint: the log between is gone with the process
    let mut replica = Server::spawn(&dir.path().join("r"), r, &Server::replica_of(p).iter().map(String::as_str).collect::<Vec<_>>());
    let started = Instant::now();
    let code = loop {
        if let Some(status) = replica.child.try_wait().unwrap() {
            break status.code();
        }
        assert!(started.elapsed() < Duration::from_secs(20), "the replica runs on, behind a primary at commit {} that hands it nothing", primary.csn());
        std::thread::sleep(Duration::from_millis(50));
    };
    let said = replica.said();
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("no longer retains the log") && said.contains("copy the file again"), "{said}");

    // a new copy of the file is a replica again
    std::fs::copy(dir.path().join("p").join("kb.qsql"), dir.path().join("r").join("kb.qsql")).unwrap();
    let replica = Server::replica(&dir.path().join("r"), r, p);
    primary.insert(65, 70);
    assert!(follows(&primary, &replica));
}

/// A replica whose primary is ahead of it and hands it nothing says so, once for every
/// commit it stays at, and goes on when the primary hands out its log again. A single
/// such answer it lets pass: a primary before 0.14.0 gives one whenever a commit falls
/// between its reading the log and its reading the commit number, and has the frame the
/// next time.
#[test]
fn a_replica_says_when_its_primary_is_ahead_and_hands_it_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (p, r) = (free_port(), free_port());
    let primary = primary_and_a_copy(dir.path(), p);
    let stand_in = StandIn::before(p);
    let mut replica = Server::spawn(&dir.path().join("r"), r, &Server::replica_of(stand_in.port).iter().map(String::as_str).collect::<Vec<_>>()).listening();
    primary.insert(40, 50);
    assert!(follows(&primary, &replica));

    // one answer of that kind, and true ones after it
    let passed = primary.csn();
    stand_in.lie(1);
    primary.insert(50, 53);
    assert!(follows(&primary, &replica), "the replica follows after one such answer");

    // six in a row
    let first = primary.csn();
    stand_in.lie(6);
    primary.insert(53, 56);
    assert!(follows(&primary, &replica), "the replica goes on once the primary hands out its log again");

    // and three more, at a later commit
    let second = primary.csn();
    stand_in.lie(3);
    assert!(follows(&primary, &replica));

    replica.child.kill().unwrap();
    replica.child.wait().unwrap();
    let said = replica.said();
    let told: Vec<&str> = said.lines().filter(|l| l.contains("hands out nothing")).collect();
    assert_eq!(told.len(), 2, "{said}");
    assert!(told[0].contains(&format!("is at csn {} and hands out nothing after csn {first};", first + 1)), "{said}");
    assert!(told[1].contains(&format!("is at csn {} and hands out nothing after csn {second};", second + 1)), "{said}");
    assert!(!said.contains(&format!("after csn {passed};")), "{said}");
    assert!(!said.contains("no longer retains"), "{said}");
}

/// A replica whose port is taken ends and says so, as a primary does. (It went on pulling
/// the log and answered nobody: whoever had started it saw a process that ran.)
#[test]
fn a_replica_that_cannot_listen_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (p, r) = (free_port(), free_port());
    let primary = primary_and_a_copy(dir.path(), p);
    let _taken = TcpListener::bind(("127.0.0.1", r)).unwrap();
    let mut replica = Server::spawn(&dir.path().join("r"), r, &Server::replica_of(p).iter().map(String::as_str).collect::<Vec<_>>());
    let started = Instant::now();
    let code = loop {
        if let Some(status) = replica.child.try_wait().unwrap() {
            break status.code();
        }
        assert!(started.elapsed() < Duration::from_secs(20), "the replica runs on without its port; it said:\n{}", replica.said());
        std::thread::sleep(Duration::from_millis(50));
    };
    let said = replica.said();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("serve: "), "{said}");

    // and with the port free it is a replica
    drop(_taken);
    let replica = Server::replica(&dir.path().join("r"), r, p);
    primary.insert(40, 45);
    assert!(follows(&primary, &replica));
}
