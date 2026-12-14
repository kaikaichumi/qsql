//! `--memory-budget`, against the server as it is started: what a database of the server may
//! keep in memory, read back from `GET /db/NAME/status`.
//!
//! A server started without it used to give its databases no budget at all: each kept
//! everything it had read, and the process grew with the data. Now a database gets a
//! gibibyte (a quarter of the machine's memory where that is less) unless the operator
//! names a size, or `unlimited`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Server {
    child: Child,
    port: u16,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(budget: Option<&str>) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let port = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_qsql-server"));
        command.arg("--data-dir").arg(dir.path()).arg("--port").arg(port.to_string());
        if let Some(b) = budget {
            command.arg("--memory-budget").arg(b);
        }
        let child = command.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let server = Server { child, port, _dir: dir };
        let started = Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(started.elapsed() < Duration::from_secs(30), "the server did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }

    fn call(&self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        let body = serde_json::to_vec(body).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let answer = String::from_utf8(answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").expect("an HTTP answer");
        let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).expect("a status");
        (status, serde_json::from_str(body).expect("a JSON body"))
    }

    /// The budget of a database the server makes, and of one more: every database has its own.
    fn budgets(&self) -> Vec<Value> {
        ["kb", "other"]
            .iter()
            .map(|name| {
                assert_eq!(self.call("POST", &format!("/db/{name}"), &json!({ "dim": 0 })).0, 201);
                assert_eq!(self.call("POST", &format!("/db/{name}/sql"), &json!({ "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)" })).0, 200);
                let (status, answer) = self.call("GET", &format!("/db/{name}/status"), &json!({}));
                assert_eq!(status, 200, "{answer}");
                answer["storage"]["memory_budget"].clone()
            })
            .collect()
    }
}

#[test]
fn a_database_of_the_server_has_a_budget_unless_the_operator_says_otherwise() {
    let default = qsql_core::default_memory_budget();
    assert!((32 << 20..=1 << 30).contains(&default), "{default}");
    assert_eq!(Server::start(None).budgets(), vec![json!(default), json!(default)]);
    for (given, bytes) in [("64M", json!(64 << 20)), ("268435456", json!(268_435_456)), ("1.5G", json!(3u64 << 29)), ("unlimited", Value::Null)] {
        assert_eq!(Server::start(Some(given)).budgets(), vec![bytes.clone(), bytes], "{given}");
    }
}

#[test]
fn a_budget_that_is_no_size_is_refused_at_the_start() {
    for bad in ["lots", "-1", "", "2T", "1.5"] {
        let out = Command::new(env!("CARGO_BIN_EXE_qsql-server")).args(["--data-dir", "unused", "--memory-budget", bad]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("--memory-budget") && said.contains("unlimited") && said.contains("512M"), "{bad:?}: {said}");
    }
}
