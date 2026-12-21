//! Qsql server mode (milestone E6): the same engine, the same file format, behind HTTP/JSON.
//! Several databases per process (one file each under the data directory), one request at a
//! time per database, write transactions bound to a client session, and log shipping: a
//! primary hands out its committed log frames, a replica process pulls and applies them.
//!
//! ```text
//! qsql-server --data-dir DIR [--host 127.0.0.1] [--port 7433]
//!             [--memory-budget SIZE]         what each database may keep in memory: bytes,
//!                                            512M, 4G, or unlimited. Without it a gibibyte,
//!                                            or a quarter of the machine's memory if less
//!             [--log-retain BYTES] [--checkpoint-bytes BYTES]
//!             [--session-timeout SECONDS]    a session that has sent nothing for this long
//!                                            (60) loses its open transaction when another
//!                                            session writes; 0: never
//!             [--embedder NAME,DIM,URL]...   an embedding model served over http or https
//!                                            in the OpenAI shape, for EMBED WITH 'NAME'.
//!                                            NAME=MODEL asks the endpoint for MODEL. From
//!                                            the environment: QSQL_EMBEDDER_KEY is sent as
//!                                            a bearer token; QSQL_EMBEDDER_CA says whose
//!                                            certificates are believed (system, bundled,
//!                                            or a PEM file); QSQL_EMBEDDER_TIMEOUT and
//!                                            QSQL_EMBEDDER_QUERY_TIMEOUT are the seconds a
//!                                            call may take (120) and the call for a query's
//!                                            text (10); HTTPS_PROXY and NO_PROXY apply
//! qsql-server --data-dir DIR --replica-of http://host:port --db NAME [--pull-ms 500] [--port N]
//!
//! GET  /health                               -> {"ok": true, "open": [...]}
//! GET  /db                                   -> {"databases": [...]}
//! POST /db/NAME       {"dim", "attrs": [["year","int"]], "analyzer", "stats_scope"}  -> create
//! POST /db/NAME/sql   {"sql": "...", "params": [value, ...]}  -> {"results": [Rows, ...]}
//!                     a parameter is null, a boolean, a number, a string, a list of numbers
//!                     (a vector) or {"$blob": "<base64>"}
//!                     header X-Qsql-Session: TOKEN binds BEGIN ... COMMIT to the caller
//! GET  /db/NAME/status
//! GET  /db/NAME/log?after=CSN                -> {"frames": [{"csn", "payload"(base64)}], "retained": bool,
//!                                                "csn": the latest commit, to which the frames lead}
//! POST /powercut      {"seed", "rounds", "crashes"}  -> the power-loss simulation's report
//! ```
//!
//! Errors come back as {"error": "..."} with 400 (bad input, or the session's transaction was
//! rolled back while it was away), 404, 409 (another session holds the write transaction, or
//! the database exists) or 500.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use qsql_core::sql::Session;
use qsql_core::{AttrType, Database, Embedder, Error, HttpEmbedder, HttpOptions, Options, Schema, StatsScope, Trust};
use serde_json::{json, Value};

struct Slot {
    db: Arc<Database>,
    /// The session holding the open write transaction, if any.
    owner: Option<String>,
    /// When that session's last request was answered.
    seen: Instant,
    /// Sessions whose transaction was rolled back while they were away, and how long they had
    /// sent nothing by then (`Server::session_timeout`): each is told at its next request.
    taken_back: VecDeque<(String, Duration)>,
    /// What the sessions set and did last (`PRAGMA foreign_keys`, `last_insert_rowid()`), the
    /// one that sent something last at the end.
    sessions: VecDeque<(String, Arc<Session>)>,
}

/// Sessions whose settings are kept, per database; beyond that the ones away longest start
/// with the settings every session starts with.
const SESSIONS_KEPT: usize = 1024;

impl Slot {
    /// The session of a request; one that names none is a session of its own.
    fn session(&mut self, name: Option<&String>) -> Arc<Session> {
        let Some(name) = name else { return Arc::new(Session::new(true)) };
        let known = self.sessions.iter().position(|(n, _)| n == name).and_then(|at| self.sessions.remove(at));
        let (name, session) = known.unwrap_or_else(|| (name.clone(), Arc::new(Session::new(true))));
        if self.sessions.len() >= SESSIONS_KEPT {
            self.sessions.pop_front();
        }
        self.sessions.push_back((name, session.clone()));
        session
    }

    fn new(db: Arc<Database>) -> Self {
        Slot { db, owner: None, seen: Instant::now(), taken_back: VecDeque::new(), sessions: VecDeque::new() }
    }
}

/// Sessions that are still to be told that their transaction was rolled back, per database;
/// beyond that the ones away longest are forgotten (they may never come back).
const TOLD_LATER: usize = 256;

/// See `Server::session_timeout`.
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);

struct Server {
    dir: PathBuf,
    options: Options,
    dbs: Mutex<HashMap<String, Arc<Mutex<Slot>>>>,
    /// A session that holds the write transaction and has sent nothing for this long loses
    /// it when another session writes: its transaction is rolled back and the other's
    /// statement runs. A client that fails between BEGIN and COMMIT cannot end its
    /// transaction and nobody else can; before this, every write to the database was
    /// answered 409 from then on, until the server was started again. None: never.
    session_timeout: Option<Duration>,
}

fn seconds(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1} s")
    } else {
        format!("{s:.0} s")
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Reply {
    status: u16,
    body: Value,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply { status, body }
}

fn error(status: u16, msg: impl Into<String>) -> Reply {
    reply(status, json!({ "error": msg.into() }))
}

/// The server as an owner of write transactions (`qsql_core::acting_as`).
const SERVER: u64 = 1;

fn status_of(e: &Error) -> u16 {
    match e {
        Error::Invalid(_) | Error::Schema(_) | Error::UnknownAnalyzer(_) | Error::NoTransaction | Error::Constraint(_) | Error::Interrupted => 400,
        Error::TransactionActive | Error::Busy(_) => 409,
        Error::Storage(_) | Error::Corrupt(..) => 500,
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl Server {
    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.qsql"))
    }

    fn slot(&self, name: &str) -> Result<Arc<Mutex<Slot>>, Reply> {
        if !valid_name(name) {
            return Err(error(400, "database names are [A-Za-z0-9_-]{1,64}"));
        }
        let mut dbs = self.dbs.lock().unwrap();
        if let Some(s) = dbs.get(name) {
            return Ok(s.clone());
        }
        let file = self.file(name);
        if !file.exists() {
            return Err(error(404, format!("no database {name}")));
        }
        let db = Database::open_with(&file, self.options.clone()).map_err(|e| error(status_of(&e), e.to_string()))?;
        let slot = Arc::new(Mutex::new(Slot::new(Arc::new(db))));
        dbs.insert(name.to_string(), slot.clone());
        Ok(slot)
    }

    fn create(&self, name: &str, body: &Value) -> Reply {
        if !valid_name(name) {
            return error(400, "database names are [A-Za-z0-9_-]{1,64}");
        }
        let mut dbs = self.dbs.lock().unwrap();
        let file = self.file(name);
        if dbs.contains_key(name) || file.exists() {
            return error(409, format!("database {name} exists"));
        }
        let dim = match body.get("dim").and_then(Value::as_u64) {
            Some(d) => d as usize,
            None => return error(400, "create needs dim"),
        };
        let mut attrs = Vec::new();
        for a in body.get("attrs").and_then(Value::as_array).cloned().unwrap_or_default() {
            let (n, k) = match (a.get(0).and_then(Value::as_str), a.get(1).and_then(Value::as_str)) {
                (Some(n), Some(k)) => (n.to_string(), k),
                _ => return error(400, "attrs is a list of [name, \"int\"|\"text\"]"),
            };
            match AttrType::parse(k) {
                Ok(k) => attrs.push((n, k)),
                Err(e) => return error(400, e.to_string()),
            }
        }
        let analyzer = body.get("analyzer").and_then(Value::as_str).unwrap_or("zh_tw").to_string();
        let stats_scope = match StatsScope::parse(body.get("stats_scope").and_then(Value::as_str).unwrap_or("tenant")) {
            Ok(s) => s,
            Err(e) => return error(400, e.to_string()),
        };
        let schema = Schema { dim, attrs, analyzer, stats_scope };
        match Database::create_with(&file, schema, self.options.clone()) {
            Ok(db) => {
                let st = db.status();
                dbs.insert(name.to_string(), Arc::new(Mutex::new(Slot::new(Arc::new(db)))));
                reply(201, json!({ "ok": true, "database": name, "format": st.format }))
            }
            Err(e) => error(status_of(&e), e.to_string()),
        }
    }

    fn sql(&self, name: &str, req: &Request) -> Reply {
        let slot = match self.slot(name) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let body: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return error(400, format!("bad JSON body: {e}")),
        };
        let Some(sql) = body.get("sql").and_then(Value::as_str) else { return error(400, "body needs \"sql\"") };
        let params: Vec<qsql_core::Value> = match body.get("params") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.iter().map(qsql_core::Value::from_json).collect(),
            // by name: the values go to the places of `:name`
            Some(Value::Object(m)) => {
                let names = match qsql_core::sql::parameters(sql) {
                    Ok(p) => p.names,
                    Err(e) => return error(400, e.to_string()),
                };
                let mut out = Vec::with_capacity(names.len());
                for n in &names {
                    match m.get(n) {
                        Some(v) => out.push(qsql_core::Value::from_json(v)),
                        None if n.is_empty() => return error(400, "params is an object, and the statement has parameters without a name (?, $1)"),
                        None => return error(400, format!("params has no value for :{n}")),
                    }
                }
                out
            }
            Some(_) => return error(400, "params is a list, or an object for :name parameters"),
        };
        let session = req.headers.get("x-qsql-session").cloned();
        // one request at a time per database; the write transaction belongs to one session
        let mut g = slot.lock().unwrap();
        // A session whose transaction was rolled back while it was away is told so before
        // anything of it runs: what it sends now was meant for that transaction, and would
        // otherwise be a statement that commits by itself.
        if let Some(at) = session.as_ref().and_then(|s| g.taken_back.iter().position(|(gone, _)| gone == s)) {
            let (_, idle) = g.taken_back.remove(at).expect("found above");
            return error(
                400,
                format!(
                    "this session's transaction was rolled back: the session had sent nothing for {} when another session wrote (--session-timeout is {}). Nothing of that transaction was written, and this request was not run: begin again",
                    seconds(idle),
                    seconds(self.session_timeout.unwrap_or_default())
                ),
            );
        }
        // To the engine a transaction belongs to the thread that began it. Here a session's
        // requests arrive on a thread each, and which session owns the transaction is kept
        // in `owner`: the server is one owner to the engine, whichever thread it runs on.
        qsql_core::acting_as(SERVER, || {
            // other sessions read the committed state; the owner also sees its own uncommitted rows
            let mut outsider = g.db.in_transaction() && g.owner.is_some() && g.owner != session;
            if outsider {
                match qsql_core::sql::writes(sql) {
                    Ok(true) => {
                        let idle = g.seen.elapsed();
                        if !matches!(self.session_timeout, Some(t) if idle >= t) {
                            return error(409, "another session holds the write transaction");
                        }
                        // the session that holds it is taken for gone (`session_timeout`)
                        let _ = g.db.rollback();
                        let gone = g.owner.take().unwrap_or_default();
                        // told once, of the last time
                        g.taken_back.retain(|(s, _)| *s != gone);
                        if g.taken_back.len() >= TOLD_LATER {
                            g.taken_back.pop_front();
                        }
                        g.taken_back.push_back((gone, idle));
                        outsider = false;
                    }
                    Ok(false) => {}
                    Err(e) => return error(400, e.to_string()),
                }
            }
            let here = g.session(session.as_ref());
            let result = if outsider { g.db.sql_committed_in(&here, sql, &params) } else { g.db.sql_in(&here, sql, &params) };
            // A request without a session cannot continue or end a transaction it leaves
            // open: its next request would be another session. Such a transaction is taken
            // back here. It once stayed, held by no one who could end it, and every write to
            // the database was answered 409 from then on: BEGIN ... COMMIT in one request did
            // that whenever a statement in it failed, or its COMMIT (an embedding model down).
            if session.is_none() && !outsider && g.db.in_transaction() {
                let _ = g.db.rollback();
                g.owner = None;
                const NOW: &str = "the transaction was rolled back (the request names no X-Qsql-Session that could continue it)";
                return match result {
                    Ok(_) => error(400, format!("the request left a transaction open; {NOW}. Nothing was written: send BEGIN ... COMMIT in one request, or X-Qsql-Session with every request of the transaction")),
                    Err(e) => {
                        let (status, said) = (status_of(&e), e.to_string());
                        let after = e.after_rollback(NOW).to_string();
                        error(status, if after == said { format!("{said}; {NOW}") } else { after })
                    }
                };
            }
            // the session that opened the transaction owns it until it ends
            g.owner = if g.db.in_transaction() { g.owner.clone().or(session).or(Some("anonymous".into())) } else { None };
            if !outsider {
                g.seen = Instant::now();
            }
            match result {
                Ok(rows) => reply(200, json!({ "results": rows })),
                Err(e) => error(status_of(&e), e.to_string()),
            }
        })
    }

    fn status(&self, name: &str) -> Reply {
        match self.slot(name) {
            Ok(s) => {
                let g = s.lock().unwrap();
                reply(200, serde_json::to_value(g.db.status()).unwrap_or(Value::Null))
            }
            Err(r) => r,
        }
    }

    fn log(&self, name: &str, req: &Request) -> Reply {
        let slot = match self.slot(name) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let after: u64 = req.query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
        let g = slot.lock().unwrap();
        match g.db.log_since(after) {
            Ok(Some(frames)) => {
                // The commit the frames lead to, which was the latest when they were read.
                // The status asked for afterwards may be later: the thread that embeds in
                // the background commits beside the requests, and the answer then named a
                // commit its frames did not reach (with no frame: "ahead, and nothing to
                // hand out", which is what a replica takes for a primary that is stuck).
                let csn = frames.last().map_or(after, |f| f.0);
                reply(200, json!({ "retained": true, "csn": csn, "frames": frames.into_iter().map(|(csn, p)| json!({ "csn": csn, "payload": base64_encode(&p) })).collect::<Vec<_>>() }))
            }
            Ok(None) => reply(200, json!({ "retained": false, "csn": g.db.status().csn, "frames": [] })),
            Err(e) => error(status_of(&e), e.to_string()),
        }
    }

    fn handle(&self, req: &Request) -> Reply {
        let parts: Vec<&str> = req.path.trim_matches('/').split('/').collect();
        match (req.method.as_str(), parts.as_slice()) {
            ("GET", ["health"]) => {
                let names: Vec<String> = self.dbs.lock().unwrap().keys().cloned().collect();
                reply(200, json!({ "ok": true, "open": names }))
            }
            ("GET", ["db"]) => {
                let mut names: Vec<String> = std::fs::read_dir(&self.dir)
                    .map(|rd| rd.flatten().filter_map(|e| e.path().file_stem().map(|s| s.to_string_lossy().to_string())).collect())
                    .unwrap_or_default();
                names.sort();
                reply(200, json!({ "databases": names }))
            }
            ("POST", ["db", name]) => match serde_json::from_slice::<Value>(if req.body.is_empty() { b"{}" } else { &req.body }) {
                Ok(body) => self.create(name, &body),
                Err(e) => error(400, format!("bad JSON body: {e}")),
            },
            ("POST", ["db", name, "sql"]) => self.sql(name, req),
            ("GET", ["db", name, "status"]) => self.status(name),
            ("GET", ["db", name, "log"]) => self.log(name, req),
            // the deterministic power-loss simulation, in this process (spec AT-1 C2)
            ("POST", ["powercut"]) => match serde_json::from_slice::<Value>(if req.body.is_empty() { b"{}" } else { &req.body }) {
                Ok(body) => {
                    let get = |k: &str, d: u64| body.get(k).and_then(Value::as_u64).unwrap_or(d);
                    let report = qsql_core::dst::simulate(get("seed", 1), get("rounds", 20).min(10_000), get("crashes", 10).min(10_000));
                    reply(200, serde_json::to_value(report).unwrap_or(Value::Null))
                }
                Err(e) => error(400, format!("bad JSON body: {e}")),
            },
            _ => error(404, format!("no route {} {}", req.method, req.path)),
        }
    }
}

// ---- HTTP/1.1, the little that is needed ----

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut it = line.split_whitespace();
    let method = it.next().unwrap_or("").to_string();
    let target = it.next().unwrap_or("/").to_string();
    let (path, query_str) = target.split_once('?').map_or((target.as_str(), ""), |(p, q)| (p, q));
    let mut query = HashMap::new();
    for kv in query_str.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        query.insert(k.to_string(), v.to_string());
    }
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(Request { method, path: path.to_string(), query, headers, body }))
}

fn write_reply(stream: &mut TcpStream, r: Reply) -> std::io::Result<()> {
    let body = serde_json::to_vec(&r.body).unwrap_or_default();
    let reason = match r.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Internal Server Error",
    };
    let head = format!("HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", r.status, body.len());
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn serve(server: Arc<Server>, host: &str, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind((host, port))?;
    let budget = server.options.memory_budget.map_or("unlimited".to_string(), |b| format!("{} MiB", b >> 20));
    eprintln!("qsql-server listening on http://{host}:{port}, data in {}, memory budget of a database {budget}", server.dir.display());
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("accept: {e}");
                continue;
            }
        };
        let server = server.clone();
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
            match read_request(&mut stream) {
                Ok(Some(req)) => {
                    let r = server.handle(&req);
                    let _ = write_reply(&mut stream, r);
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = write_reply(&mut stream, error(400, format!("bad request: {e}")));
                }
            }
        });
    }
    Ok(())
}

// ---- the replica: pull the primary's log and apply it ----

fn http_get(url: &str) -> Result<Value, String> {
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs")?;
    let (hostport, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let mut stream = TcpStream::connect(hostport).map_err(|e| format!("connect {hostport}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let status: u16 = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).map_err(|e| e.to_string())? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| format!("bad JSON from the primary: {e}"))?;
    if status != 200 {
        return Err(format!("primary answered {status}: {v}"));
    }
    Ok(v)
}

fn replicate(db: Arc<Database>, name: &str, primary: &str, pull_ms: u64) -> i32 {
    eprintln!("replica of {primary}/db/{name} at csn {}", db.status().csn);
    // the commit at which the primary was ahead and handed out nothing, and how many
    // answers in a row said so
    let mut stalled = (0u64, 0u32);
    loop {
        let csn = db.status().csn;
        match http_get(&format!("{primary}/db/{name}/log?after={csn}")) {
            Ok(v) => {
                if v.get("retained") == Some(&Value::Bool(false)) {
                    eprintln!("replica: the primary no longer retains the log after csn {csn}; copy the file again");
                    return 2;
                }
                let frames = v.get("frames").and_then(Value::as_array).cloned().unwrap_or_default();
                // A primary of this version hands out the frames up to its latest commit or
                // says that it cannot. One before 0.14.0 that was started again hands out
                // nothing and says nothing: said here, once for every commit this replica
                // stays at, so that it is not the replica that stays behind without a word.
                // One such answer is no sign of it: a primary before 0.14.0 read its commit
                // number after its log, and a commit between the two gives that answer from
                // a primary that hands out the frame the next time. The second in a row is.
                let ahead = v.get("csn").and_then(Value::as_u64).filter(|at| *at > csn);
                match ahead {
                    Some(at) if frames.is_empty() => {
                        stalled = if stalled.0 == csn { (csn, stalled.1.saturating_add(1)) } else { (csn, 1) };
                        if stalled.1 == 2 {
                            eprintln!("replica: the primary is at csn {at} and hands out nothing after csn {csn}; a primary before 0.14.0 does that once it was started again: run the same version on both sides, and copy the file again");
                        }
                    }
                    _ => stalled = (csn, 0),
                }
                for f in frames {
                    let (Some(csn), Some(p)) = (f.get("csn").and_then(Value::as_u64), f.get("payload").and_then(Value::as_str)) else { continue };
                    let payload = match base64_decode(p) {
                        Some(p) => p,
                        None => {
                            eprintln!("replica: bad payload at csn {csn}");
                            return 2;
                        }
                    };
                    if let Err(e) = db.apply_log(csn, &payload) {
                        eprintln!("replica: apply csn {csn}: {e}");
                        return 2;
                    }
                }
            }
            Err(e) => eprintln!("replica: pull: {e}"),
        }
        std::thread::sleep(Duration::from_millis(pull_ms));
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (c.get(1).copied().unwrap_or(0) as u32) << 8 | c.get(2).copied().unwrap_or(0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| B64.iter().position(|&x| x == c).map(|p| p as u32);
    let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=' && !c.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for c in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &b) in c.iter().enumerate() {
            n |= val(b)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if c.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if c.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut dir = PathBuf::from("qsql-data");
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 7433;
    let mut replica_of: Option<String> = None;
    let mut db_name: Option<String> = None;
    let mut pull_ms = 500u64;
    let mut session_timeout = Some(SESSION_TIMEOUT);
    // a database of the server is bounded unless the operator says otherwise
    let mut options = Options { memory_budget: Some(qsql_core::default_memory_budget()), ..Options::default() };
    let mut i = 0;
    while i < args.len() {
        let next = |i: &mut usize| -> String {
            *i += 1;
            args.get(*i).cloned().unwrap_or_default()
        };
        match args[i].as_str() {
            "--data-dir" => dir = PathBuf::from(next(&mut i)),
            "--host" => host = next(&mut i),
            "--port" => port = next(&mut i).parse().expect("--port"),
            "--memory-budget" => {
                let given = next(&mut i);
                options.memory_budget = match qsql_core::parse_memory_budget(&given) {
                    Ok(budget) => budget,
                    Err(e) => {
                        eprintln!("--memory-budget: {e}");
                        std::process::exit(2);
                    }
                };
            }
            "--log-retain" => options.log_retain_bytes = next(&mut i).parse().expect("--log-retain"),
            "--checkpoint-bytes" => options.checkpoint_bytes = Some(next(&mut i).parse().expect("--checkpoint-bytes")),
            "--replica-of" => replica_of = Some(next(&mut i).trim_end_matches('/').to_string()),
            "--db" => db_name = Some(next(&mut i)),
            "--pull-ms" => pull_ms = next(&mut i).parse().expect("--pull-ms"),
            "--session-timeout" => {
                let given = next(&mut i);
                session_timeout = match given.trim().parse::<f64>().ok().filter(|t| *t >= 0.0 && t.is_finite()) {
                    // 0: never
                    Some(t) => (t > 0.0).then(|| Duration::from_secs_f64(t)),
                    None => {
                        eprintln!("--session-timeout {given}: a number of seconds is expected, 0 for never");
                        std::process::exit(2);
                    }
                };
            }
            "--embedder" => {
                let spec = next(&mut i);
                let mut parts = spec.splitn(3, ',');
                let made = match (parts.next(), parts.next().and_then(|d| d.parse::<usize>().ok()), parts.next()) {
                    (Some(name), Some(dim), Some(url)) if !name.is_empty() => {
                        // NAME=MODEL: the index says NAME, the endpoint is asked for MODEL
                        let (name, model) = name.split_once('=').unwrap_or((name, name));
                        // seconds from the environment; Err names the variable that holds no positive number
                        let seconds = |var: &'static str| match std::env::var(var) {
                            Err(_) => Ok(None),
                            // set to nothing is not set, as for QSQL_EMBEDDER_CA
                            Ok(s) if s.trim().is_empty() => Ok(None),
                            Ok(s) => match s.trim().parse::<f64>() {
                                Ok(t) if t > 0.0 && t.is_finite() => Ok(Some(Duration::from_secs_f64(t))),
                                _ => Err(Error::Invalid(format!("{var}={s}: a positive number of seconds is expected"))),
                            },
                        };
                        if name.is_empty() || model.is_empty() {
                            Err(Error::Invalid("--embedder NAME=MODEL,DIM,URL: neither NAME nor MODEL may be empty".into()))
                        } else {
                            seconds("QSQL_EMBEDDER_TIMEOUT").and_then(|timeout| Ok((timeout, seconds("QSQL_EMBEDDER_QUERY_TIMEOUT")?))).and_then(|(timeout, query_timeout)| {
                                let http = HttpOptions {
                                    api_key: std::env::var("QSQL_EMBEDDER_KEY").ok(),
                                    trust: Trust::parse(&std::env::var("QSQL_EMBEDDER_CA").unwrap_or_default()),
                                    timeout,
                                    query_timeout,
                                    ..HttpOptions::default()
                                };
                                HttpEmbedder::with_options(url, model, dim, http).map(|e| (name.to_string(), e))
                            })
                        }
                    }
                    _ => Err(Error::Invalid("--embedder takes NAME,DIM,URL (or NAME=MODEL,DIM,URL), DIM a whole number".into())),
                };
                match made {
                    Ok((name, e)) => options.embedders.push((name, Arc::new(e) as Arc<dyn Embedder>)),
                    Err(e) => {
                        eprintln!("--embedder {spec}: {e}");
                        std::process::exit(2);
                    }
                }
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("data dir {}: {e}", dir.display());
        std::process::exit(2);
    }
    if let Some(primary) = replica_of {
        let Some(name) = db_name else {
            eprintln!("--replica-of needs --db NAME");
            std::process::exit(2);
        };
        let file = dir.join(format!("{name}.qsql"));
        if !file.exists() {
            eprintln!("replica: {} does not exist; bootstrap it with a copy of the primary's file", file.display());
            std::process::exit(2);
        }
        let options = Options { read_only: true, ..options };
        let db = match Database::open_with(&file, options.clone()) {
            Ok(db) => Arc::new(db),
            Err(e) => {
                eprintln!("replica: open: {e}");
                std::process::exit(2);
            }
        };
        // the replica also serves reads on its port, from the same open database
        let server = Arc::new(Server { dir: dir.clone(), options, dbs: Mutex::new(HashMap::new()), session_timeout });
        server.dbs.lock().unwrap().insert(name.clone(), Arc::new(Mutex::new(Slot::new(db.clone()))));
        let (h, p) = (host.clone(), port);
        std::thread::spawn(move || {
            if let Err(e) = serve(server, &h, p) {
                // as a primary: a replica that cannot listen (its port is taken) ends, and
                // does not go on pulling the log where nobody can ask it anything
                eprintln!("serve: {e}");
                std::process::exit(1);
            }
        });
        std::process::exit(replicate(db, &name, &primary, pull_ms));
    }
    let server = Arc::new(Server { dir, options, dbs: Mutex::new(HashMap::new()), session_timeout });
    if let Err(e) = serve(server, &host, port) {
        eprintln!("serve: {e}");
        std::process::exit(1);
    }
}
