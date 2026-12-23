//! Write transactions over several requests (`X-Qsql-Session`), against the server as it is
//! started: the binary, on a port of its own, asked over HTTP.
//!
//! A session that opens a transaction and is never heard of again (a client that failed
//! between BEGIN and COMMIT) cannot end it, and nobody else can. Every write to the database
//! was answered 409 from then on, until the server was started again. Now such a session
//! loses the transaction when another session writes after `--session-timeout` seconds
//! without a request of it, and is told so if it comes back.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Server {
    child: Child,
    port: u16,
    _dir: tempfile::TempDir,
    /// The file that takes what it prints.
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A port nothing listens on, which no other test of this program was given.
///
/// A port is not taken until its server listens. The tests run side by side, and the
/// system may give one of them the port another was given and does not hold at that
/// moment (Linux draws it at random from some 7,000). The server that comes second then
/// cannot listen, its test talks to the other test's server, and fails on whatever that
/// one answers, or on a refused connection once it is stopped.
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
    /// A server with one database `kb` holding a table `t (id, body)`.
    fn start(session_timeout: Option<&str>) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let log = dir.path().with_extension("log");
        let file = std::fs::File::create(&log).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_qsql-server"));
        command.arg("--data-dir").arg(dir.path()).arg("--port").arg(port.to_string());
        if let Some(t) = session_timeout {
            command.arg("--session-timeout").arg(t);
        }
        let child = command.stdout(Stdio::null()).stderr(file).spawn().unwrap();
        let mut server = Server { child, port, _dir: dir, log };
        // Wait for the line the server prints once it listens. That a connection to its
        // port is accepted does not say as much: whatever listens there accepts it.
        let started = Instant::now();
        while !server.said().contains("qsql-server listening on") {
            if let Some(status) = server.child.try_wait().unwrap() {
                panic!("the server for port {} ended before it listened ({status}); it said:\n{}", server.port, server.said());
            }
            assert!(started.elapsed() < Duration::from_secs(30), "the server for port {} did not start; it said:\n{}", server.port, server.said());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.call("POST", "/db/kb", &json!({ "dim": 0 }), None).0, 201);
        assert_eq!(server.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)", None).0, 200);
        server
    }

    /// What this server has printed so far.
    fn said(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.log).unwrap_or_default()).into_owned()
    }

    fn call(&self, method: &str, path: &str, body: &Value, session: Option<&str>) -> (u16, Value) {
        let body = serde_json::to_vec(body).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let session = session.map(|s| format!("X-Qsql-Session: {s}\r\n")).unwrap_or_default();
        let head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let answer = String::from_utf8(answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
        let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).expect("a status");
        (status, serde_json::from_str(body).expect("a JSON body"))
    }

    fn sql(&self, sql: &str, session: Option<&str>) -> (u16, Value) {
        self.call("POST", "/db/kb/sql", &json!({ "sql": sql }), session)
    }

    /// The ids committed in `t`, as any session reads them.
    fn ids(&self) -> Vec<i64> {
        let (status, answer) = self.sql("SELECT id FROM t ORDER BY id", None);
        assert_eq!(status, 200, "{answer}");
        answer["results"][0]["rows"].as_array().unwrap().iter().map(|r| r[0].as_i64().unwrap()).collect()
    }
}

fn error(answer: &(u16, Value)) -> &str {
    answer.1["error"].as_str().unwrap_or_default()
}

const HELD: &str = "another session holds the write transaction";

#[test]
fn a_session_that_is_gone_loses_its_transaction_when_another_writes() {
    let server = Server::start(Some("3"));
    assert_eq!(server.sql("INSERT INTO t VALUES (1, '先提交的一列')", None).0, 200);
    assert_eq!(server.sql("BEGIN; INSERT INTO t VALUES (2, '沒有人會提交的一列')", Some("gone")).0, 200);
    // it was heard of a moment ago: the others wait for it, as before
    let refused = server.sql("INSERT INTO t VALUES (3, '太早')", Some("other"));
    assert_eq!((refused.0, error(&refused)), (409, HELD));
    assert_eq!(server.ids(), vec![1]);
    // a read of another session is not a sign of life of the one that holds the transaction
    std::thread::sleep(Duration::from_millis(1700));
    assert_eq!(server.sql("SELECT count(*) FROM t", Some("other")).0, 200);
    std::thread::sleep(Duration::from_millis(1700));
    // nothing from it for longer than the timeout: the other session's write goes through
    let written = server.sql("INSERT INTO t VALUES (4, '別的 session 的寫入')", Some("other"));
    assert_eq!(written.0, 200, "{}", written.1);
    assert_eq!(server.ids(), vec![1, 4], "the transaction of the session that was gone is not there");
    // The session comes back. What it sends was meant for its transaction: it is told, and
    // the request is not run (the INSERT would otherwise have committed by itself).
    let told = server.sql("INSERT INTO t VALUES (5, '以為還在交易裡'); COMMIT", Some("gone"));
    assert_eq!(told.0, 400, "{}", told.1);
    assert!(error(&told).starts_with("this session's transaction was rolled back: the session had sent nothing for 3."), "{}", error(&told));
    assert!(error(&told).contains("(--session-timeout is 3.0 s)") && error(&told).ends_with("begin again"), "{}", error(&told));
    assert_eq!(server.ids(), vec![1, 4]);
    // told once; then it is a session like any other
    assert_eq!(server.sql("BEGIN; INSERT INTO t VALUES (6, '重新開始')", Some("gone")).0, 200);
    assert_eq!(server.sql("COMMIT", Some("gone")).0, 200);
    assert_eq!(server.ids(), vec![1, 4, 6]);
    // and a request without a session can take the transaction of a session that is gone too
    assert_eq!(server.sql("BEGIN; INSERT INTO t VALUES (7, '又一個沒有人提交的')", Some("gone again")).0, 200);
    std::thread::sleep(Duration::from_millis(3300));
    assert_eq!(server.sql("INSERT INTO t VALUES (8, '沒有帶 session 的寫入')", None).0, 200);
    assert_eq!(server.ids(), vec![1, 4, 6, 8]);
}

#[test]
fn a_session_that_keeps_asking_keeps_its_transaction() {
    let server = Server::start(Some("3"));
    assert_eq!(server.sql("BEGIN; INSERT INTO t VALUES (1, '慢慢來的交易')", Some("slow")).0, 200);
    // longer than the timeout in all, never that long without a request
    for round in 0..5 {
        std::thread::sleep(Duration::from_millis(1000));
        let own = server.sql("SELECT count(*) FROM t", Some("slow"));
        assert_eq!((own.0, &own.1["results"][0]["rows"]), (200, &json!([[1]])), "round {round}: it reads its own row");
        let refused = server.sql("INSERT INTO t VALUES (2, '等不到')", Some("other"));
        assert_eq!((refused.0, error(&refused)), (409, HELD), "round {round}");
    }
    assert_eq!(server.sql("COMMIT", Some("slow")).0, 200);
    assert_eq!(server.ids(), vec![1]);
    // nobody is told anything afterwards
    assert_eq!(server.sql("INSERT INTO t VALUES (3, '之後')", Some("slow")).0, 200);
    assert_eq!(server.sql("INSERT INTO t VALUES (4, '之後')", Some("other")).0, 200);
    assert_eq!(server.ids(), vec![1, 3, 4]);
}

#[test]
fn with_a_timeout_of_zero_a_transaction_is_never_taken_back() {
    let server = Server::start(Some("0"));
    assert_eq!(server.sql("BEGIN; INSERT INTO t VALUES (1, '一直佔著')", Some("gone")).0, 200);
    std::thread::sleep(Duration::from_millis(1500));
    let refused = server.sql("INSERT INTO t VALUES (2, '等不到')", Some("other"));
    assert_eq!((refused.0, error(&refused)), (409, HELD));
    // the session itself can still end it
    assert_eq!(server.sql("ROLLBACK", Some("gone")).0, 200);
    assert_eq!(server.sql("INSERT INTO t VALUES (2, '現在可以')", Some("other")).0, 200);
    assert_eq!(server.ids(), vec![2]);
}

#[test]
fn a_timeout_that_is_no_number_of_seconds_is_refused_at_the_start() {
    for bad in ["soon", "-1", "", "inf"] {
        let out = Command::new(env!("CARGO_BIN_EXE_qsql-server")).args(["--data-dir", "unused", "--session-timeout", bad]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("--session-timeout") && said.contains("seconds"), "{bad:?}: {said}");
    }
}
