//! `VACUUM` over HTTP, against the server as it is started. The server's files are never
//! closed in order (it is stopped by ending the process), so nothing makes them smaller
//! but this statement.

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
    dir: tempfile::TempDir,
    /// The file that takes what it prints, and how long that file was before it started
    /// (a server that is started again in the same directory writes on in the same file).
    log: (PathBuf, usize),
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A port nothing listens on, which no other test of this program was given.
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
    fn start(dir: tempfile::TempDir) -> Server {
        let port = free_port();
        let log = dir.path().with_extension("log");
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
        let before = file.metadata().unwrap().len() as usize;
        let child = Command::new(env!("CARGO_BIN_EXE_qsql-server"))
            .arg("--data-dir")
            .arg(dir.path())
            .arg("--port")
            .arg(port.to_string())
            .stdout(Stdio::null())
            .stderr(file)
            .spawn()
            .unwrap();
        let mut server = Server { child, port, dir, log: (log, before) };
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
        server
    }

    /// What this server has printed so far.
    fn said(&self) -> String {
        let all = std::fs::read(&self.log.0).unwrap_or_default();
        String::from_utf8_lossy(&all[self.log.1.min(all.len())..]).into_owned()
    }

    /// End the process as an operator would, and start another on the same files.
    fn restart(mut self) -> Server {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let dir = std::mem::replace(&mut self.dir, tempfile::tempdir().unwrap());
        Server::start(dir)
    }

    fn call(&self, method: &str, path: &str, body: &Value, session: Option<&str>) -> (u16, Value) {
        let body = serde_json::to_vec(body).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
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

    fn sql(&self, sql: &str, params: Value, session: Option<&str>) -> Value {
        let (status, answer) = self.call("POST", "/db/kb/sql", &json!({ "sql": sql, "params": params }), session);
        assert_eq!(status, 200, "{sql}: {answer}");
        answer
    }

    fn size(&self) -> u64 {
        std::fs::metadata(self.dir.path().join("kb.qsql")).unwrap().len()
    }

    fn sums(&self) -> Value {
        self.sql("SELECT count(*), sum(id), sum(length(body)) FROM t", json!([]), None)["results"][0]["rows"].clone()
    }
}

#[test]
fn vacuum_makes_a_file_of_the_server_smaller() {
    let server = Server::start(tempfile::tempdir().unwrap());
    assert_eq!(server.call("POST", "/db/kb", &json!({ "dim": 0 }), None).0, 201);
    server.sql("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)", json!([]), None);
    for batch in 0..10 {
        let mut sql = String::from("BEGIN;");
        let mut params = Vec::new();
        for i in 0..50 {
            sql.push_str(&format!("INSERT INTO t VALUES (${}, ${});", params.len() + 1, params.len() + 2));
            params.push(json!(batch * 50 + i));
            params.push(json!("長文".repeat(2000 + i)));
        }
        sql.push_str("COMMIT");
        server.sql(&sql, Value::Array(params), None);
    }
    server.sql("CHECKPOINT", json!([]), None);
    server.sql("DELETE FROM t WHERE id % 5 > 0", json!([]), None);
    server.sql("CHECKPOINT", json!([]), None);
    let (before, sums) = (server.size(), server.sums());

    // a session holds a transaction meanwhile: what is committed is packed, and the
    // transaction goes on as if nothing had happened
    server.sql("BEGIN; INSERT INTO t VALUES (100000, 'x')", json!([]), Some("a"));
    let answer = server.sql("VACUUM", json!([]), None);
    assert_eq!(answer["results"][0]["columns"], json!(["freed_bytes"]));
    let freed = answer["results"][0]["rows"][0][0].as_u64().unwrap();
    let after = server.size();
    assert_eq!(freed, before - after);
    assert!(after < before / 2, "{before} bytes before, {after} after");
    assert_eq!(server.sums(), sums);
    assert_eq!(server.sql("SELECT count(*) FROM t WHERE id = 100000", json!([]), Some("a"))["results"][0]["rows"], json!([[1]]));
    // its own session may ask for it as well
    let again = server.sql("VACUUM", json!([]), Some("a"))["results"][0]["rows"][0][0].as_u64().unwrap();
    assert!(again < 1 << 20, "{again} bytes the second time");
    let after = server.size();
    server.sql("ROLLBACK", json!([]), Some("a"));
    assert_eq!(server.sums(), sums);

    // the process ends without closing the file; the next one finds it small and whole
    let server = server.restart();
    assert_eq!(server.size(), after);
    assert_eq!(server.sums(), sums);
    server.sql("INSERT INTO t VALUES (100001, 'more')", json!([]), None);
    assert_eq!(server.sql("SELECT body FROM t WHERE id = 100001", json!([]), None)["results"][0]["rows"], json!([["more"]]));
}
