//! The C interface of Qsql. `include/qsql.h` says what every function does, who owns which
//! memory and which thread may call what; this file is how.
//!
//! A handle (`qsql`) is a session: it is a transaction owner of its own to the engine
//! (`qsql_core::acting_as`), whichever thread calls, so a transaction it began may be
//! continued and ended from any thread, as language runtimes move work between threads (a
//! thread pool, Go's goroutines). Calls that may write run one at a time on a handle (the
//! write side of `qsql::db`); reading statements share it. Every handle to one file shares
//! one open `Database` (`OPEN`), because a file has one opener.
//!
//! Nothing may unwind into C: every exported function runs its body under `catch_unwind`.

#![allow(non_camel_case_types)]
#![allow(clippy::missing_safety_doc)]

use std::any::Any;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError, Weak};
use std::thread::ThreadId;
use std::time::Duration;

use qsql_core::sql::{Accumulator, Aggregate, AggregateFn, CollationFn, Rows, Session};
use qsql_core::store::io::{Io, MemIo};
use qsql_core::{Database, Error, HttpEmbedder, HttpOptions, Options, Schema, StatsScope, Trust, Value};

pub const QSQL_OK: c_int = 0;
pub const QSQL_ERROR: c_int = 1;
pub const QSQL_CONSTRAINT: c_int = 2;
pub const QSQL_BUSY: c_int = 3;
pub const QSQL_TRANSACTION: c_int = 4;
pub const QSQL_STORAGE: c_int = 5;
pub const QSQL_CORRUPT: c_int = 6;
pub const QSQL_MISUSE: c_int = 7;
pub const QSQL_RANGE: c_int = 8;
pub const QSQL_INTERNAL: c_int = 9;
pub const QSQL_INTERRUPT: c_int = 10;
/// The kinds of QSQL_CONSTRAINT (`qsql_extended_errcode`): the code with the kind above it.
pub const QSQL_CONSTRAINT_UNIQUE: c_int = QSQL_CONSTRAINT | (1 << 8);
pub const QSQL_CONSTRAINT_NOTNULL: c_int = QSQL_CONSTRAINT | (2 << 8);
pub const QSQL_CONSTRAINT_CHECK: c_int = QSQL_CONSTRAINT | (3 << 8);
pub const QSQL_CONSTRAINT_FOREIGNKEY: c_int = QSQL_CONSTRAINT | (4 << 8);
pub const QSQL_CONSTRAINT_DATATYPE: c_int = QSQL_CONSTRAINT | (5 << 8);
pub const QSQL_ROW: c_int = 100;
pub const QSQL_DONE: c_int = 101;

pub const QSQL_NULL: c_int = 0;
pub const QSQL_INTEGER: c_int = 1;
pub const QSQL_REAL: c_int = 2;
pub const QSQL_TEXT: c_int = 3;
pub const QSQL_BLOB: c_int = 4;
pub const QSQL_VECTOR: c_int = 5;
pub const QSQL_JSON: c_int = 6;
pub const QSQL_BOOLEAN: c_int = 7;

// ---- failures ----

/// Why a call failed, as the caller is told: `code` is the extended code, the result code in
/// its low byte.
struct Fail {
    code: c_int,
    message: String,
}

type Res<T> = Result<T, Fail>;

impl Fail {
    fn new(code: c_int, message: impl Into<String>) -> Fail {
        Fail { code, message: message.into() }
    }

    fn misuse(message: impl Into<String>) -> Fail {
        Fail::new(QSQL_MISUSE, message)
    }

    fn internal(panic: Box<dyn Any + Send>) -> Fail {
        let what = panic.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
        Fail::new(QSQL_INTERNAL, format!("internal error in Qsql (a defect; please report it): {what}"))
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        let code = match &e {
            Error::Busy(_) => QSQL_BUSY,
            Error::Constraint(m) => constraint_kind(m),
            Error::NoTransaction | Error::TransactionActive => QSQL_TRANSACTION,
            Error::Storage(_) => QSQL_STORAGE,
            Error::Corrupt(..) => QSQL_CORRUPT,
            Error::Interrupted => QSQL_INTERRUPT,
            _ => QSQL_ERROR,
        };
        Fail { code, message: e.to_string() }
    }
}

/// The kind of a violated constraint, from its message: the engine gives SQLite's texts. A
/// trigger's RAISE says what it likes, and is QSQL_CONSTRAINT alone.
fn constraint_kind(message: &str) -> c_int {
    const KINDS: [(&str, c_int); 5] = [
        ("UNIQUE constraint failed", QSQL_CONSTRAINT_UNIQUE),
        ("NOT NULL constraint failed", QSQL_CONSTRAINT_NOTNULL),
        ("CHECK constraint failed", QSQL_CONSTRAINT_CHECK),
        ("FOREIGN KEY constraint failed", QSQL_CONSTRAINT_FOREIGNKEY),
        ("cannot store ", QSQL_CONSTRAINT_DATATYPE),
    ];
    if let Some((_, code)) = KINDS.iter().find(|(text, _)| message.starts_with(text)) {
        return *code;
    }
    // "t.c: a vector of 3 dimensions for VECTOR(2)" and the other refusals of a column's type
    let typed = ["a vector of ", "a vector with ", "NaN cannot be stored", "text that is not JSON"];
    match message.split_once(": ") {
        Some((column, why)) if column.contains('.') && !column.contains(' ') && typed.iter().any(|t| why.starts_with(t)) => QSQL_CONSTRAINT_DATATYPE,
        _ => QSQL_CONSTRAINT,
    }
}

/// A message as C reads it: a NUL inside would end it early, so it is left out.
fn c_string(s: String) -> CString {
    CString::new(s).unwrap_or_else(|e| {
        let mut bytes = e.into_vec();
        bytes.retain(|b| *b != 0);
        CString::new(bytes).unwrap_or_default()
    })
}

/// A lock whose holder panicked is still the lock: what it guards is kept consistent by the
/// code that holds it, and a panic is reported as QSQL_INTERNAL already.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

/// Run `f`, and give `default` if it panics: for the functions that cannot report an error.
fn guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(default)
}

/// `n` bytes of UTF-8 at `p`, or up to its NUL when `n` is negative.
unsafe fn text_arg<'a>(p: *const c_char, n: i64, what: &str) -> Res<&'a str> {
    if p.is_null() {
        return if n == 0 { Ok("") } else { Err(Fail::misuse(format!("{what} is NULL"))) };
    }
    let bytes = if n < 0 { CStr::from_ptr(p).to_bytes() } else { std::slice::from_raw_parts(p as *const u8, n as usize) };
    std::str::from_utf8(bytes).map_err(|e| Fail::new(QSQL_ERROR, format!("{what} is not valid UTF-8 ({e})")))
}

unsafe fn opt_text<'a>(p: *const c_char, what: &str) -> Res<Option<&'a str>> {
    if p.is_null() {
        Ok(None)
    } else {
        text_arg(p, -1, what).map(Some)
    }
}

// ---- open databases ----

/// The options that make an open database what it is: a second opener must ask for the same.
#[derive(Clone, Debug, PartialEq)]
struct Opened {
    memory_budget: Option<usize>,
    background: bool,
    keep_free_pages: bool,
}

impl std::fmt::Display for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let budget = self.memory_budget.map_or("unlimited".to_string(), |b| b.to_string());
        write!(f, "memory_budget {budget}, background {}, keep_free_pages {}", self.background as u8, self.keep_free_pages as u8)
    }
}

struct Shared {
    db: Database,
    opened: Opened,
}

/// The files open in this process, by their full path, and their database while a handle to
/// it lives.
static OPEN: Mutex<Vec<(PathBuf, Weak<Shared>)>> = Mutex::new(Vec::new());

/// One entry per file, however its name is written.
fn file_key(path: &Path) -> PathBuf {
    let full = std::fs::canonicalize(path)
        .or_else(|_| {
            let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            std::fs::canonicalize(dir).map(|d| d.join(path.file_name().unwrap_or_default()))
        })
        .unwrap_or_else(|_| path.to_path_buf());
    if cfg!(windows) {
        PathBuf::from(full.to_string_lossy().to_lowercase())
    } else {
        full
    }
}

/// `budget` is None when the opener named none: the default for a file it opens, whatever the
/// open database has for a file that is open already.
fn open_shared(path: &str, budget: Option<Option<usize>>, background: bool, keep_free_pages: bool, create: bool, analyzer: &str, busy_timeout: Option<Duration>) -> Res<Arc<Shared>> {
    let schema = || Schema { dim: 0, attrs: Vec::new(), analyzer: analyzer.to_string(), stats_scope: StatsScope::Tenant };
    if path == ":memory:" {
        // a database of this handle's own, gone when it is closed
        let opened = Opened { memory_budget: budget.unwrap_or_else(|| Some(qsql_core::default_memory_budget())), background, keep_free_pages };
        let io: Arc<dyn Io> = Arc::new(MemIo::new());
        let options = Options { memory_budget: opened.memory_budget, manual_embedding: !background, busy_timeout, keep_free_pages, io: Some(io), ..Options::default() };
        return Ok(Arc::new(Shared { db: Database::create_with(path, schema(), options)?, opened }));
    }
    let file = Path::new(path);
    let key = file_key(file);
    let mut open = lock(&OPEN);
    open.retain(|(_, w)| w.strong_count() > 0);
    if let Some(shared) = open.iter().find(|(k, _)| *k == key).and_then(|(_, w)| w.upgrade()) {
        let opened = Opened { memory_budget: budget.unwrap_or(shared.opened.memory_budget), background, keep_free_pages };
        if shared.opened != opened {
            return Err(Fail::new(QSQL_ERROR, format!("{path} is already open in this process with {}; it cannot also be opened with {opened}", shared.opened)));
        }
        return Ok(shared);
    }
    let opened = Opened { memory_budget: budget.unwrap_or_else(|| Some(qsql_core::default_memory_budget())), background, keep_free_pages };
    let options = Options { memory_budget: opened.memory_budget, manual_embedding: !opened.background, busy_timeout, keep_free_pages: opened.keep_free_pages, ..Options::default() };
    let exists = file.metadata().map(|m| m.len() > 0).unwrap_or(false);
    let db = if exists {
        Database::open_with(file, options)?
    } else if create {
        // the file's own document space holds no vectors: tables and their retrieval indexes
        // bring theirs (as qsql.connect makes a file)
        Database::create_with(file, schema(), options)?
    } else {
        return Err(Fail::new(QSQL_ERROR, format!("{path} does not exist (and create is 0)")));
    };
    let shared = Arc::new(Shared { db, opened });
    open.push((key, Arc::downgrade(&shared)));
    Ok(shared)
}

/// Let go of a handle's share of an open database. The last one closes the file (with a
/// checkpoint) while `OPEN` is held, so that an opener of the same file at that moment waits
/// and then opens it, instead of finding it still held.
fn release(shared: Arc<Shared>) {
    let mut open = lock(&OPEN);
    drop(shared);
    open.retain(|(_, w)| w.strong_count() > 0);
}

// ---- handles ----

thread_local! {
    /// Dropped when the thread ends: what a handle's record of a thread looks at to forget it.
    static ALIVE: Arc<()> = Arc::new(());
}

/// What one thread's calls on a handle left: the last result and the last changes.
struct ThreadState {
    id: ThreadId,
    alive: Weak<()>,
    code: c_int,
    message: Option<CString>,
    changes: i64,
    last_rowid: i64,
}

/// Transaction owners of handles; owners from 2^32 on are the engine's threads.
static OWNERS: AtomicU64 = AtomicU64::new(1 << 24);

/// A database handle (`qsql *`): an `Arc` given out with `Arc::into_raw`, of which every
/// statement holds a share of its own.
pub struct qsql {
    owner: u64,
    /// Its settings (`PRAGMA foreign_keys`, on at first) and counters, as SQL sees them.
    session: Session,
    /// None once the handle is closed. Calls that may write hold it for writing, so that they
    /// run one at a time; reading statements hold it for reading.
    db: RwLock<Option<Arc<Shared>>>,
    threads: Mutex<Vec<ThreadState>>,
    /// Threads whose last call on the handle failed: while there are none, a call that
    /// succeeds has no message to take back and leaves `threads` alone.
    failing: AtomicUsize,
}

static NOT_AN_ERROR: &CStr = c"not an error";

impl qsql {
    fn with_state<T>(&self, f: impl FnOnce(&mut ThreadState) -> T) -> T {
        let id = std::thread::current().id();
        let mut threads = lock(&self.threads);
        let at = match threads.iter().position(|t| t.id == id) {
            Some(at) => at,
            None => {
                threads.retain(|t| {
                    let alive = t.alive.strong_count() > 0;
                    if !alive && t.code != QSQL_OK {
                        self.failing.fetch_sub(1, Ordering::AcqRel);
                    }
                    alive
                });
                let alive = ALIVE.try_with(Arc::downgrade).unwrap_or_default();
                threads.push(ThreadState { id, alive, code: QSQL_OK, message: None, changes: 0, last_rowid: 0 });
                threads.len() - 1
            }
        };
        f(&mut threads[at])
    }

    /// Note the outcome of a call for the calling thread, and return its code.
    fn record(&self, out: Res<c_int>) -> c_int {
        match out {
            Ok(code) => {
                if self.failing.load(Ordering::Acquire) > 0 {
                    self.with_state(|t| {
                        if t.code != QSQL_OK {
                            self.failing.fetch_sub(1, Ordering::AcqRel);
                        }
                        t.code = QSQL_OK;
                        t.message = None;
                    });
                }
                code
            }
            Err(f) => {
                let message = c_string(f.message);
                self.with_state(|t| {
                    if t.code == QSQL_OK {
                        self.failing.fetch_add(1, Ordering::AcqRel);
                    }
                    t.code = f.code;
                    t.message = Some(message);
                });
                f.code & 0xff
            }
        }
    }

    /// Run `f` on the open database as this handle's session: `exclusive` for a call that may
    /// write.
    fn with_db<T>(&self, exclusive: bool, f: impl FnOnce(&Database) -> Res<T>) -> Res<T> {
        let closed = || Fail::misuse("the database handle is closed");
        let _held = Holding::take(self)?;
        if exclusive {
            let g = write(&self.db);
            let shared = g.as_deref().ok_or_else(closed)?;
            qsql_core::acting_as(self.owner, || f(&shared.db))
        } else {
            let g = read(&self.db);
            let shared = g.as_deref().ok_or_else(closed)?;
            qsql_core::acting_as(self.owner, || f(&shared.db))
        }
    }

    /// Run SQL and note for the calling thread what it changed; returns that too.
    fn run(&self, exclusive: bool, text: &str, params: &[Value]) -> Res<(Vec<Rows>, Option<u64>, Option<i64>)> {
        let results = self.with_db(exclusive, |db| Ok(db.sql_in(&self.session, text, params)?))?;
        let changes = results.iter().rev().find_map(|r| r.changes);
        let rowid = results.iter().rev().find_map(|r| r.last_rowid);
        if changes.is_some() || rowid.is_some() {
            self.with_state(|t| {
                if let Some(c) = changes {
                    t.changes = c as i64;
                }
                if let Some(r) = rowid {
                    t.last_rowid = r;
                }
            });
        }
        Ok((results, changes, rowid))
    }
}

thread_local! {
    /// The handles whose lock this thread holds: a function a statement calls runs inside it.
    static HOLDING: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// This thread holds a handle's lock while it lives. A call on the same handle from a function
/// that a statement of it calls would wait for itself; it is refused instead.
struct Holding(usize);

impl Holding {
    fn take(conn: &qsql) -> Res<Holding> {
        let at = conn as *const qsql as usize;
        HOLDING.with(|h| {
            let mut h = h.borrow_mut();
            if h.contains(&at) {
                return Err(Fail::misuse("a function called by a statement cannot use the database handle the statement runs on"));
            }
            h.push(at);
            Ok(Holding(at))
        })
    }

    fn held(conn: &qsql) -> bool {
        HOLDING.with(|h| h.borrow().contains(&(conn as *const qsql as usize)))
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        HOLDING.with(|h| h.borrow_mut().retain(|x| *x != self.0));
    }
}

/// Run a call on a database handle: its outcome is noted for the calling thread.
fn on_db(db: *mut qsql, f: impl FnOnce(&qsql) -> Res<c_int>) -> c_int {
    guard(QSQL_INTERNAL, || {
        let Some(conn) = (unsafe { db.as_ref() }) else { return QSQL_MISUSE };
        let out = catch_unwind(AssertUnwindSafe(|| f(conn))).unwrap_or_else(|p| Err(Fail::internal(p)));
        conn.record(out)
    })
}

// ---- version, strings ----

static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");

#[no_mangle]
pub extern "C" fn qsql_version() -> *const c_char {
    VERSION.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn qsql_version_number() -> c_int {
    let part = |s: &str| s.parse::<c_int>().unwrap_or(0);
    part(env!("CARGO_PKG_VERSION_MAJOR")) * 1_000_000 + part(env!("CARGO_PKG_VERSION_MINOR")) * 1000 + part(env!("CARGO_PKG_VERSION_PATCH"))
}

#[no_mangle]
pub extern "C" fn qsql_errname(code: c_int) -> *const c_char {
    let name: &CStr = match code {
        QSQL_OK => c"QSQL_OK",
        QSQL_ERROR => c"QSQL_ERROR",
        QSQL_CONSTRAINT => c"QSQL_CONSTRAINT",
        QSQL_CONSTRAINT_UNIQUE => c"QSQL_CONSTRAINT_UNIQUE",
        QSQL_CONSTRAINT_NOTNULL => c"QSQL_CONSTRAINT_NOTNULL",
        QSQL_CONSTRAINT_CHECK => c"QSQL_CONSTRAINT_CHECK",
        QSQL_CONSTRAINT_FOREIGNKEY => c"QSQL_CONSTRAINT_FOREIGNKEY",
        QSQL_CONSTRAINT_DATATYPE => c"QSQL_CONSTRAINT_DATATYPE",
        QSQL_BUSY => c"QSQL_BUSY",
        QSQL_TRANSACTION => c"QSQL_TRANSACTION",
        QSQL_STORAGE => c"QSQL_STORAGE",
        QSQL_CORRUPT => c"QSQL_CORRUPT",
        QSQL_MISUSE => c"QSQL_MISUSE",
        QSQL_RANGE => c"QSQL_RANGE",
        QSQL_INTERNAL => c"QSQL_INTERNAL",
        QSQL_INTERRUPT => c"QSQL_INTERRUPT",
        QSQL_ROW => c"QSQL_ROW",
        QSQL_DONE => c"QSQL_DONE",
        _ => c"QSQL_UNKNOWN",
    };
    name.as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn qsql_free(p: *mut std::ffi::c_void) {
    if !p.is_null() {
        guard((), || drop(CString::from_raw(p as *mut c_char)));
    }
}

// ---- open and close ----

#[repr(C)]
pub struct qsql_options {
    pub size: usize,
    pub create: c_int,
    pub memory_budget: *const c_char,
    pub analyzer: *const c_char,
    pub busy_timeout: f64,
    pub background: c_int,
    pub keep_free_pages: c_int,
}

fn default_options() -> qsql_options {
    qsql_options {
        size: std::mem::size_of::<qsql_options>(),
        create: 1,
        memory_budget: std::ptr::null(),
        analyzer: std::ptr::null(),
        busy_timeout: 5.0,
        background: 1,
        keep_free_pages: 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_options_init(options: *mut qsql_options) {
    if !options.is_null() {
        options.write(default_options());
    }
}

/// A structure that starts with its own size, as the caller's header knows it: the fields it
/// has over the defaults, the ones a newer library added left as they are.
unsafe fn sized<T>(p: *const T, defaults: T, what: &str) -> Res<T> {
    let mut out = defaults;
    if !p.is_null() {
        let size = *(p as *const usize);
        if size < std::mem::size_of::<usize>() {
            return Err(Fail::misuse(format!("{what}.size is not set: fill the structure with {what}_init first")));
        }
        std::ptr::copy_nonoverlapping(p as *const u8, &mut out as *mut T as *mut u8, size.min(std::mem::size_of::<T>()));
    }
    Ok(out)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_open(path: *const c_char, options: *const qsql_options, db: *mut *mut qsql, errmsg: *mut *mut c_char) -> c_int {
    guard(QSQL_INTERNAL, || {
        if !db.is_null() {
            *db = std::ptr::null_mut();
        }
        if !errmsg.is_null() {
            *errmsg = std::ptr::null_mut();
        }
        let opened = catch_unwind(AssertUnwindSafe(|| -> Res<*mut qsql> {
            if db.is_null() {
                return Err(Fail::misuse("qsql_open needs somewhere to put the handle"));
            }
            let path = text_arg(path, -1, "the path")?;
            let o = sized(options, default_options(), "qsql_options")?;
            let budget = match opt_text(o.memory_budget, "memory_budget")? {
                None => None,
                Some(t) => Some(qsql_core::parse_memory_budget(t).map_err(|e| Fail::new(QSQL_ERROR, e))?),
            };
            let analyzer = opt_text(o.analyzer, "analyzer")?.unwrap_or("zh_tw");
            let busy_timeout = (o.busy_timeout >= 0.0 && o.busy_timeout.is_finite()).then(|| Duration::from_secs_f64(o.busy_timeout));
            let shared = open_shared(path, budget, o.background != 0, o.keep_free_pages != 0, o.create != 0, analyzer, busy_timeout)?;
            let handle = qsql { owner: OWNERS.fetch_add(1, Ordering::Relaxed), session: Session::new(true), db: RwLock::new(Some(shared)), threads: Mutex::new(Vec::new()), failing: AtomicUsize::new(0) };
            Ok(Arc::into_raw(Arc::new(handle)) as *mut qsql)
        }))
        .unwrap_or_else(|p| Err(Fail::internal(p)));
        match opened {
            Ok(handle) => {
                *db = handle;
                QSQL_OK
            }
            Err(f) => {
                if !errmsg.is_null() {
                    *errmsg = c_string(f.message).into_raw();
                }
                f.code & 0xff
            }
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_close(db: *mut qsql) -> c_int {
    if db.is_null() {
        return QSQL_OK;
    }
    if guard(false, || Holding::held(&*db)) {
        // from a function a statement of this handle calls: closing would wait for itself
        return QSQL_MISUSE;
    }
    // the handle's own share; statements keep theirs
    let conn = Arc::from_raw(db as *const qsql);
    guard((), || {
        let shared = {
            let mut g = write(&conn.db);
            let shared = g.take();
            if let Some(s) = &shared {
                qsql_core::acting_as(conn.owner, || {
                    if s.db.in_transaction() {
                        let _ = s.db.rollback();
                    }
                });
            }
            shared
        };
        if let Some(s) = shared {
            release(s);
        }
        let mut threads = lock(&conn.threads);
        threads.clear();
        conn.failing.store(0, Ordering::Release);
    });
    QSQL_OK
}

// ---- errors ----

#[no_mangle]
pub unsafe extern "C" fn qsql_errcode(db: *mut qsql) -> c_int {
    qsql_extended_errcode(db) & 0xff
}

#[no_mangle]
pub unsafe extern "C" fn qsql_extended_errcode(db: *mut qsql) -> c_int {
    guard(QSQL_INTERNAL, || match db.as_ref() {
        Some(conn) => conn.with_state(|t| t.code),
        None => QSQL_MISUSE,
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_errmsg(db: *mut qsql) -> *const c_char {
    guard(c"internal error in Qsql".as_ptr(), || match db.as_ref() {
        Some(conn) => conn.with_state(|t| t.message.as_ref().map_or(NOT_AN_ERROR.as_ptr(), |m| m.as_ptr())),
        None => c"the database handle is NULL".as_ptr(),
    })
}

// ---- running SQL ----

#[no_mangle]
pub unsafe extern "C" fn qsql_exec(db: *mut qsql, sql: *const c_char) -> c_int {
    on_db(db, |conn| {
        let text = text_arg(sql, -1, "the SQL text")?;
        conn.run(true, text, &[])?;
        Ok(QSQL_OK)
    })
}

/// Stop what the handle runs now, from any thread.
#[no_mangle]
pub unsafe extern "C" fn qsql_interrupt(db: *mut qsql) {
    guard((), || {
        if let Some(conn) = db.as_ref() {
            conn.session.interrupt();
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_total_changes(db: *mut qsql) -> i64 {
    guard(0, || db.as_ref().map_or(0, |c| c.session.total_changes()))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_changes(db: *mut qsql) -> i64 {
    guard(0, || db.as_ref().map_or(0, |c| c.with_state(|t| t.changes)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_last_insert_rowid(db: *mut qsql) -> i64 {
    guard(0, || db.as_ref().map_or(0, |c| c.with_state(|t| t.last_rowid)))
}

// ---- transactions ----

#[no_mangle]
pub unsafe extern "C" fn qsql_begin(db: *mut qsql) -> c_int {
    on_db(db, |c| c.with_db(true, |db| Ok(db.begin().map(|_| QSQL_OK)?)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_commit(db: *mut qsql) -> c_int {
    on_db(db, |c| c.with_db(true, |db| Ok(db.commit().map(|_| QSQL_OK)?)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_rollback(db: *mut qsql) -> c_int {
    on_db(db, |c| c.with_db(true, |db| Ok(db.rollback().map(|_| QSQL_OK)?)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_commit_or_rollback(db: *mut qsql) -> c_int {
    on_db(db, |c| c.with_db(true, |db| Ok(db.commit_or_rollback("the transaction was rolled back").map(|_| QSQL_OK)?)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_in_transaction(db: *mut qsql) -> c_int {
    guard(0, || match db.as_ref() {
        Some(c) => c.with_db(false, |db| Ok(db.in_transaction() as c_int)).unwrap_or(0),
        None => 0,
    })
}

// ---- statements ----

enum Phase {
    /// Not run since it was prepared or reset: parameters may be bound.
    Ready,
    /// Run; `Inner::rows` holds the rows after the current one.
    Rows,
    /// Every row was read, or the run failed: reset before stepping again.
    Over,
}

/// The parts of a statement that its calls change, behind a lock that tells a second thread
/// calling at the same time that the statement is in use.
struct Inner {
    values: Vec<Value>,
    bound: Vec<bool>,
    phase: Phase,
    columns: Vec<CString>,
    rows: std::vec::IntoIter<Vec<Value>>,
    row: Vec<Value>,
    /// Per column of the current row: whether its TEXT value has had a NUL appended for C.
    terminated: Vec<bool>,
    /// Per column of the current row: its JSON text, once asked for.
    json: Vec<Option<CString>>,
    info: Option<CString>,
    error: Option<(c_int, CString)>,
    /// What the last run changed, and the row id of the last row it added.
    changes: i64,
    last_rowid: i64,
}

/// A statement handle (`qsql_stmt *`): a `Box` given out with `Box::into_raw`.
pub struct qsql_stmt {
    conn: Arc<qsql>,
    text: Box<str>,
    c_text: CString,
    writes: bool,
    /// The names of named parameters, by index from 0.
    names: Vec<Option<CString>>,
    inner: Mutex<Inner>,
}

impl qsql_stmt {
    fn label(&self, i: usize) -> String {
        match &self.names[i] {
            Some(n) => format!(":{}", n.to_string_lossy()),
            None => format!("{}", i + 1),
        }
    }

    fn step(&self, inner: &mut Inner) -> Res<c_int> {
        match inner.phase {
            Phase::Ready => {
                if let Some(i) = inner.bound.iter().position(|b| !b) {
                    return Err(Fail::new(QSQL_ERROR, format!("parameter {} is not bound ({} of {} are)", self.label(i), inner.bound.iter().filter(|b| **b).count(), inner.bound.len())));
                }
                inner.changes = 0;
                inner.last_rowid = 0;
                let mut results = match self.conn.run(self.writes, &self.text, &inner.values) {
                    Ok((r, changes, rowid)) => {
                        inner.changes = changes.unwrap_or(0) as i64;
                        inner.last_rowid = rowid.unwrap_or(0);
                        r
                    }
                    Err(e) => {
                        inner.phase = Phase::Over;
                        return Err(e);
                    }
                };
                let mut last = results.pop().unwrap_or_default();
                if counted_only(&last) {
                    // as in SQLite, a write without RETURNING gives no rows: its count is in
                    // qsql_changes and qsql_stmt_changes
                    last.columns.clear();
                    last.rows.clear();
                }
                inner.info = info_of(&last);
                inner.columns = last.columns.into_iter().map(c_string).collect();
                inner.rows = last.rows.into_iter();
                inner.phase = Phase::Rows;
                Ok(advance(inner))
            }
            Phase::Rows => Ok(advance(inner)),
            Phase::Over => Err(Fail::misuse("the statement has no more rows: qsql_reset it before stepping again")),
        }
    }
}

/// Whether a result is only the count of the rows a write without RETURNING changed, which the
/// engine gives as a row of its own (for its Python package and server).
fn counted_only(r: &Rows) -> bool {
    match (r.changes, r.columns.as_slice(), r.rows.as_slice()) {
        (Some(n), [c], [row]) => c == "rows_affected" && row.as_slice() == [Value::Int(n as i64)],
        _ => false,
    }
}

fn advance(inner: &mut Inner) -> c_int {
    inner.terminated.clear();
    inner.json.clear();
    match inner.rows.next() {
        Some(row) => {
            inner.row = row;
            QSQL_ROW
        }
        None => {
            inner.row = Vec::new();
            inner.phase = Phase::Over;
            QSQL_DONE
        }
    }
}

fn info_of(r: &Rows) -> Option<CString> {
    if r.strategy.is_none() && r.plan.is_none() && r.fallback.is_none() {
        return None;
    }
    let mut m = serde_json::Map::new();
    m.insert("strategy".into(), r.strategy.clone().into());
    m.insert("plan".into(), r.plan.as_ref().and_then(|p| serde_json::to_value(p).ok()).unwrap_or_default());
    m.insert("eligible".into(), r.eligible.into());
    m.insert("estimated_recall".into(), r.estimated_recall.into());
    if let Some(f) = &r.fallback {
        m.insert("fallback".into(), f.clone().into());
    }
    Some(c_string(serde_json::Value::Object(m).to_string()))
}

fn stmt_lock(s: &qsql_stmt) -> Res<MutexGuard<'_, Inner>> {
    match s.inner.try_lock() {
        Ok(g) => Ok(g),
        Err(TryLockError::Poisoned(p)) => Ok(p.into_inner()),
        Err(TryLockError::WouldBlock) => Err(Fail::misuse("the statement is in use by another thread (a statement is used by one thread at a time)")),
    }
}

/// Run a call on a statement: its outcome is noted on the statement and, for the calling
/// thread, on its database handle.
fn on_stmt(stmt: *mut qsql_stmt, f: impl FnOnce(&qsql_stmt, &mut Inner) -> Res<c_int>) -> c_int {
    guard(QSQL_INTERNAL, || {
        let Some(s) = (unsafe { stmt.as_ref() }) else { return QSQL_MISUSE };
        let out = catch_unwind(AssertUnwindSafe(|| {
            let mut inner = stmt_lock(s)?;
            let out = f(s, &mut inner);
            inner.error = match &out {
                Ok(_) => None,
                Err(e) => Some((e.code, c_string(e.message.clone()))),
            };
            out
        }))
        .unwrap_or_else(|p| Err(Fail::internal(p)));
        s.conn.record(out)
    })
}

/// Read the current row of a statement, for the getters that cannot fail.
fn on_row<T>(stmt: *mut qsql_stmt, default: T, f: impl FnOnce(&mut Inner) -> T) -> T {
    guard(None, || {
        let s = unsafe { stmt.as_ref() }?;
        let mut inner = stmt_lock(s).ok()?;
        Some(f(&mut inner))
    })
    .unwrap_or(default)
}

fn strip_prefix(name: &str) -> &str {
    name.strip_prefix([':', '@', '$']).unwrap_or(name)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_prepare(db: *mut qsql, sql: *const c_char, nbytes: i64, stmt: *mut *mut qsql_stmt) -> c_int {
    if !stmt.is_null() {
        *stmt = std::ptr::null_mut();
    }
    on_db(db, |conn| {
        if stmt.is_null() {
            return Err(Fail::misuse("qsql_prepare needs somewhere to put the statement"));
        }
        let text = text_arg(sql, nbytes, "the SQL text")?;
        let c_text = CString::new(text).map_err(|_| Fail::new(QSQL_ERROR, "the SQL text holds a NUL byte"))?;
        conn.with_db(false, |_| Ok(()))?;
        let params = qsql_core::sql::parameters(text)?;
        let writes = qsql_core::sql::writes(text)?;
        let names = (0..params.count).map(|i| params.names.get(i).filter(|n| !n.is_empty()).map(|n| c_string(strip_prefix(n).to_string()))).collect();
        // the statement's own share of the handle
        Arc::increment_strong_count(db as *const qsql);
        let inner = Inner {
            values: vec![Value::Null; params.count],
            bound: vec![false; params.count],
            phase: Phase::Ready,
            columns: Vec::new(),
            rows: Vec::new().into_iter(),
            row: Vec::new(),
            terminated: Vec::new(),
            json: Vec::new(),
            info: None,
            error: None,
            changes: 0,
            last_rowid: 0,
        };
        let s = qsql_stmt { conn: Arc::from_raw(db as *const qsql), text: text.into(), c_text, writes, names, inner: Mutex::new(inner) };
        *stmt = Box::into_raw(Box::new(s));
        Ok(QSQL_OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_finalize(stmt: *mut qsql_stmt) -> c_int {
    if !stmt.is_null() {
        guard((), || drop(Box::from_raw(stmt)));
    }
    QSQL_OK
}

#[no_mangle]
pub unsafe extern "C" fn qsql_sql(stmt: *mut qsql_stmt) -> *const c_char {
    stmt.as_ref().map_or(std::ptr::null(), |s| s.c_text.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_readonly(stmt: *mut qsql_stmt) -> c_int {
    stmt.as_ref().map_or(0, |s| !s.writes as c_int)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_errcode(stmt: *mut qsql_stmt) -> c_int {
    qsql_stmt_extended_errcode(stmt) & 0xff
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_extended_errcode(stmt: *mut qsql_stmt) -> c_int {
    if stmt.is_null() {
        return QSQL_MISUSE;
    }
    on_row(stmt, QSQL_MISUSE, |inner| inner.error.as_ref().map_or(QSQL_OK, |e| e.0))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_errmsg(stmt: *mut qsql_stmt) -> *const c_char {
    if stmt.is_null() {
        return c"the statement handle is NULL".as_ptr();
    }
    on_row(stmt, c"the statement is in use by another thread".as_ptr(), |inner| inner.error.as_ref().map_or(NOT_AN_ERROR.as_ptr(), |e| e.1.as_ptr()))
}

// ---- parameters ----

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_parameter_count(stmt: *mut qsql_stmt) -> c_int {
    stmt.as_ref().map_or(0, |s| s.names.len() as c_int)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_parameter_name(stmt: *mut qsql_stmt, index: c_int) -> *const c_char {
    let Some(s) = stmt.as_ref() else { return std::ptr::null() };
    match index.checked_sub(1).and_then(|i| s.names.get(i as usize)) {
        Some(Some(n)) => n.as_ptr(),
        _ => std::ptr::null(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_parameter_index(stmt: *mut qsql_stmt, name: *const c_char) -> c_int {
    guard(0, || {
        let (Some(s), false) = (stmt.as_ref(), name.is_null()) else { return 0 };
        let want = strip_prefix(CStr::from_ptr(name).to_str().unwrap_or(""));
        s.names.iter().position(|n| n.as_ref().is_some_and(|n| n.to_bytes() == want.as_bytes())).map_or(0, |i| i as c_int + 1)
    })
}

/// Bind the value `make` gives to parameter `index` (from 1).
fn bind(stmt: *mut qsql_stmt, index: c_int, make: impl FnOnce() -> Res<Value>) -> c_int {
    on_stmt(stmt, |_, inner| {
        if !matches!(inner.phase, Phase::Ready) {
            return Err(Fail::misuse("a statement is bound before its first qsql_step or after qsql_reset"));
        }
        let n = inner.values.len();
        if index < 1 || index as usize > n {
            return Err(Fail::new(QSQL_RANGE, format!("parameter index {index} is out of range: the statement has {n} parameter{}", if n == 1 { "" } else { "s" })));
        }
        inner.values[index as usize - 1] = make()?;
        inner.bound[index as usize - 1] = true;
        Ok(QSQL_OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_null(stmt: *mut qsql_stmt, index: c_int) -> c_int {
    bind(stmt, index, || Ok(Value::Null))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_int64(stmt: *mut qsql_stmt, index: c_int, value: i64) -> c_int {
    bind(stmt, index, || Ok(Value::Int(value)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_double(stmt: *mut qsql_stmt, index: c_int, value: f64) -> c_int {
    bind(stmt, index, || Ok(Value::Float(value)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_bool(stmt: *mut qsql_stmt, index: c_int, value: c_int) -> c_int {
    bind(stmt, index, || Ok(Value::Bool(value != 0)))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_text(stmt: *mut qsql_stmt, index: c_int, text: *const c_char, nbytes: i64) -> c_int {
    bind(stmt, index, || Ok(Value::Text(text_arg(text, nbytes, "the text")?.to_string())))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_blob(stmt: *mut qsql_stmt, index: c_int, data: *const std::ffi::c_void, nbytes: usize) -> c_int {
    bind(stmt, index, || match (data.is_null(), nbytes) {
        (_, 0) => Ok(Value::Blob(Vec::new())),
        (true, _) => Err(Fail::misuse("the blob is NULL")),
        (false, n) => Ok(Value::Blob(std::slice::from_raw_parts(data as *const u8, n).to_vec())),
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_vector(stmt: *mut qsql_stmt, index: c_int, values: *const f32, dim: usize) -> c_int {
    bind(stmt, index, || match (values.is_null(), dim) {
        (_, 0) => Ok(Value::Vector(Vec::new())),
        (true, _) => Err(Fail::misuse("the vector is NULL")),
        (false, n) => Ok(Value::Vector(std::slice::from_raw_parts(values, n).to_vec())),
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_bind_json(stmt: *mut qsql_stmt, index: c_int, json: *const c_char, nbytes: i64) -> c_int {
    bind(stmt, index, || {
        let text = text_arg(json, nbytes, "the JSON text")?;
        serde_json::from_str(text).map(Value::Json).map_err(|e| Fail::new(QSQL_ERROR, format!("the text is not JSON ({e})")))
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_clear_bindings(stmt: *mut qsql_stmt) -> c_int {
    on_stmt(stmt, |_, inner| {
        if !matches!(inner.phase, Phase::Ready) {
            return Err(Fail::misuse("bindings are cleared before the first qsql_step or after qsql_reset"));
        }
        inner.values.iter_mut().for_each(|v| *v = Value::Null);
        inner.bound.iter_mut().for_each(|b| *b = false);
        Ok(QSQL_OK)
    })
}

// ---- stepping ----

#[no_mangle]
pub unsafe extern "C" fn qsql_step(stmt: *mut qsql_stmt) -> c_int {
    on_stmt(stmt, |s, inner| s.step(inner))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_reset(stmt: *mut qsql_stmt) -> c_int {
    on_stmt(stmt, |_, inner| {
        inner.phase = Phase::Ready;
        inner.columns = Vec::new();
        inner.rows = Vec::new().into_iter();
        inner.row = Vec::new();
        inner.terminated.clear();
        inner.json.clear();
        inner.info = None;
        Ok(QSQL_OK)
    })
}

// ---- columns ----

#[no_mangle]
pub unsafe extern "C" fn qsql_column_count(stmt: *mut qsql_stmt) -> c_int {
    on_row(stmt, 0, |inner| inner.columns.len() as c_int)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_name(stmt: *mut qsql_stmt, col: c_int) -> *const c_char {
    on_row(stmt, std::ptr::null(), |inner| usize::try_from(col).ok().and_then(|c| inner.columns.get(c)).map_or(std::ptr::null(), |n| n.as_ptr()))
}

fn cell(inner: &Inner, col: c_int) -> Option<&Value> {
    inner.row.get(usize::try_from(col).ok()?)
}

/// A TEXT cell's length without the NUL that `qsql_column_text` may have appended.
fn text_len(inner: &Inner, col: usize, s: &str) -> usize {
    s.len() - inner.terminated.get(col).copied().unwrap_or(false) as usize
}

fn type_code(v: &Value) -> c_int {
    match v {
        Value::Null => QSQL_NULL,
        Value::Int(_) => QSQL_INTEGER,
        Value::Float(_) => QSQL_REAL,
        Value::Text(_) => QSQL_TEXT,
        Value::Blob(_) => QSQL_BLOB,
        Value::Vector(_) => QSQL_VECTOR,
        Value::Json(_) => QSQL_JSON,
        Value::Bool(_) => QSQL_BOOLEAN,
    }
}

fn int_of(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        Value::Bool(b) => *b as i64,
        // `as` cuts toward zero and holds the result within i64 (NaN gives 0)
        Value::Float(f) => *f as i64,
        _ => 0,
    }
}

fn double_of(v: &Value) -> f64 {
    match v {
        Value::Float(f) => *f,
        Value::Int(i) => *i as f64,
        Value::Bool(b) => *b as u8 as f64,
        _ => 0.0,
    }
}

fn bool_of(v: &Value) -> c_int {
    match v {
        Value::Bool(b) => *b as c_int,
        Value::Int(i) => (*i != 0) as c_int,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_type(stmt: *mut qsql_stmt, col: c_int) -> c_int {
    on_row(stmt, QSQL_NULL, |inner| cell(inner, col).map_or(QSQL_NULL, type_code))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_int64(stmt: *mut qsql_stmt, col: c_int) -> i64 {
    on_row(stmt, 0, |inner| cell(inner, col).map_or(0, int_of))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_double(stmt: *mut qsql_stmt, col: c_int) -> f64 {
    on_row(stmt, 0.0, |inner| cell(inner, col).map_or(0.0, double_of))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_bool(stmt: *mut qsql_stmt, col: c_int) -> c_int {
    on_row(stmt, 0, |inner| cell(inner, col).map_or(0, bool_of))
}

unsafe fn put_len(out: *mut usize, n: usize) {
    if !out.is_null() {
        *out = n;
    }
}

/// The JSON text of a cell, made once per row.
fn json_text(inner: &mut Inner, col: usize) -> Option<(*const c_char, usize)> {
    if inner.json.len() <= col {
        inner.json.resize_with(inner.row.len().max(col + 1), || None);
    }
    if inner.json[col].is_none() {
        let text = match inner.row.get(col)? {
            Value::Text(s) => serde_json::to_string(&s[..text_len(inner, col, s)]).unwrap_or_default(),
            v => serde_json::to_string(v).unwrap_or_default(),
        };
        inner.json[col] = Some(c_string(text));
    }
    inner.json[col].as_ref().map(|j| (j.as_ptr(), j.to_bytes().len()))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_text(stmt: *mut qsql_stmt, col: c_int, nbytes: *mut usize) -> *const c_char {
    put_len(nbytes, 0);
    let (p, n) = on_row(stmt, (std::ptr::null(), 0), |inner| {
        let Ok(c) = usize::try_from(col) else { return (std::ptr::null(), 0) };
        match inner.row.get(c) {
            Some(Value::Text(_)) => {
                if inner.terminated.len() <= c {
                    inner.terminated.resize(inner.row.len().max(c + 1), false);
                }
                let Some(Value::Text(s)) = inner.row.get_mut(c) else { return (std::ptr::null(), 0) };
                if !inner.terminated[c] {
                    s.push('\0');
                    inner.terminated[c] = true;
                }
                (s.as_ptr() as *const c_char, s.len() - 1)
            }
            Some(Value::Json(_)) => json_text(inner, c).unwrap_or((std::ptr::null(), 0)),
            _ => (std::ptr::null(), 0),
        }
    });
    put_len(nbytes, n);
    p
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_blob(stmt: *mut qsql_stmt, col: c_int, nbytes: *mut usize) -> *const std::ffi::c_void {
    put_len(nbytes, 0);
    let (p, n) = on_row(stmt, (std::ptr::null(), 0), |inner| match cell(inner, col) {
        Some(Value::Blob(b)) => (b.as_ptr(), b.len()),
        Some(Value::Text(s)) => (s.as_ptr(), text_len(inner, col as usize, s)),
        _ => (std::ptr::null(), 0),
    });
    put_len(nbytes, n);
    p as *const std::ffi::c_void
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_vector(stmt: *mut qsql_stmt, col: c_int, dim: *mut usize) -> *const f32 {
    put_len(dim, 0);
    let (p, n) = on_row(stmt, (std::ptr::null(), 0), |inner| match cell(inner, col) {
        Some(Value::Vector(v)) => (v.as_ptr(), v.len()),
        _ => (std::ptr::null(), 0),
    });
    put_len(dim, n);
    p
}

#[no_mangle]
pub unsafe extern "C" fn qsql_column_json(stmt: *mut qsql_stmt, col: c_int, nbytes: *mut usize) -> *const c_char {
    put_len(nbytes, 0);
    let (p, n) = on_row(stmt, (std::ptr::null(), 0), |inner| match usize::try_from(col) {
        Ok(c) if c < inner.row.len() => json_text(inner, c).unwrap_or((std::ptr::null(), 0)),
        _ => (std::ptr::null(), 0),
    });
    put_len(nbytes, n);
    p
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_changes(stmt: *mut qsql_stmt) -> i64 {
    on_row(stmt, 0, |inner| inner.changes)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_last_insert_rowid(stmt: *mut qsql_stmt) -> i64 {
    on_row(stmt, 0, |inner| inner.last_rowid)
}

#[no_mangle]
pub unsafe extern "C" fn qsql_stmt_info(stmt: *mut qsql_stmt) -> *const c_char {
    on_row(stmt, std::ptr::null(), |inner| inner.info.as_ref().map_or(std::ptr::null(), |i| i.as_ptr()))
}

// ---- embedding models ----

#[repr(C)]
pub struct qsql_http_options {
    pub size: usize,
    pub model: *const c_char,
    pub api_key: *const c_char,
    pub header_names: *const *const c_char,
    pub header_values: *const *const c_char,
    pub header_count: usize,
    pub ca: *const c_char,
    pub timeout: f64,
    pub query_timeout: f64,
}

fn default_http_options() -> qsql_http_options {
    qsql_http_options {
        size: std::mem::size_of::<qsql_http_options>(),
        model: std::ptr::null(),
        api_key: std::ptr::null(),
        header_names: std::ptr::null(),
        header_values: std::ptr::null(),
        header_count: 0,
        ca: std::ptr::null(),
        timeout: 0.0,
        query_timeout: 0.0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_http_options_init(options: *mut qsql_http_options) {
    if !options.is_null() {
        options.write(default_http_options());
    }
}

fn seconds(s: f64, what: &str) -> Res<Option<Duration>> {
    match s {
        0.0 => Ok(None),
        s if s > 0.0 && s.is_finite() => Ok(Some(Duration::from_secs_f64(s))),
        _ => Err(Fail::new(QSQL_ERROR, format!("{what} is a positive number of seconds, or 0 for the default"))),
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_register_http_embedder(db: *mut qsql, name: *const c_char, dim: c_int, url: *const c_char, options: *const qsql_http_options) -> c_int {
    on_db(db, |conn| {
        let name = text_arg(name, -1, "the model name")?;
        let url = text_arg(url, -1, "the URL")?;
        if dim < 1 {
            return Err(Fail::new(QSQL_ERROR, format!("a model has a dimension of 1 or more, not {dim}")));
        }
        let o = sized(options, default_http_options(), "qsql_http_options")?;
        let mut headers = Vec::with_capacity(o.header_count);
        for i in 0..o.header_count {
            if o.header_names.is_null() || o.header_values.is_null() {
                return Err(Fail::misuse("header_count is set and header_names or header_values is NULL"));
            }
            headers.push((text_arg(*o.header_names.add(i), -1, "a header name")?.to_string(), text_arg(*o.header_values.add(i), -1, "a header value")?.to_string()));
        }
        let http = HttpOptions {
            api_key: opt_text(o.api_key, "api_key")?.map(str::to_string),
            headers,
            trust: Trust::parse(opt_text(o.ca, "ca")?.unwrap_or("system")),
            timeout: seconds(o.timeout, "timeout")?,
            query_timeout: seconds(o.query_timeout, "query_timeout")?,
        };
        let model = opt_text(o.model, "model")?.unwrap_or(name);
        let embedder = HttpEmbedder::with_options(url, model, dim as usize, http)?;
        conn.with_db(false, |db| {
            db.register_embedder(name, Arc::new(embedder));
            Ok(QSQL_OK)
        })
    })
}

// ---- functions given to SQL ----

/// An argument of a function given to SQL (`qsql_value *`): one of the statement's values,
/// and its text for C once that is asked for.
pub struct qsql_value {
    value: *const Value,
    text: std::cell::OnceCell<CString>,
    json: std::cell::OnceCell<CString>,
}

/// What a call of a function given to SQL returns (`qsql_context *`).
pub struct qsql_context {
    user_data: *mut c_void,
    result: Option<Result<Value, String>>,
    /// For an aggregate, the memory of its group (`qsql_aggregate_context`); null for a function.
    memory: *mut Option<Vec<u128>>,
}

pub type qsql_function = unsafe extern "C" fn(*mut qsql_context, c_int, *mut *mut qsql_value);
pub type qsql_final = unsafe extern "C" fn(*mut qsql_context);
pub type qsql_destroy = unsafe extern "C" fn(*mut c_void);
pub type qsql_compare = unsafe extern "C" fn(*mut c_void, *const c_char, usize, *const c_char, usize) -> c_int;

/// Call a function from C with the values as its arguments: what it set (`qsql_result_*`) is
/// the result, NULL if nothing.
fn call_c(data: *mut c_void, memory: *mut Option<Vec<u128>>, args: &[Value], f: impl FnOnce(*mut qsql_context, c_int, *mut *mut qsql_value)) -> qsql_core::Result<Value> {
    let cells: Vec<qsql_value> = args.iter().map(|v| qsql_value { value: v, text: std::cell::OnceCell::new(), json: std::cell::OnceCell::new() }).collect();
    let mut pointers: Vec<*mut qsql_value> = cells.iter().map(|c| c as *const qsql_value as *mut qsql_value).collect();
    let mut cx = qsql_context { user_data: data, result: None, memory };
    let called = catch_unwind(AssertUnwindSafe(|| f(&mut cx, pointers.len() as c_int, pointers.as_mut_ptr())));
    // (the engine reports it as "sql: name(): " and the error's text; Constraint is the
    // error whose text is the message alone)
    if let Err(p) = called {
        return Err(Error::Constraint(Fail::internal(p).message));
    }
    match cx.result {
        None => Ok(Value::Null),
        Some(Ok(v)) => Ok(v),
        Some(Err(message)) => Err(Error::Constraint(message)),
    }
}

/// A function from C, and what is done with its data once it is not used any more.
struct UserFunction {
    call: qsql_function,
    data: *mut c_void,
    destroy: Option<qsql_destroy>,
}

// the caller makes its function and data safe to use from any thread (qsql.h says so)
unsafe impl Send for UserFunction {}
unsafe impl Sync for UserFunction {}

impl Drop for UserFunction {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            unsafe { destroy(self.data) };
        }
    }
}

impl UserFunction {
    fn call(&self, args: &[Value]) -> qsql_core::Result<Value> {
        call_c(self.data, std::ptr::null_mut(), args, |cx, n, argv| unsafe { (self.call)(cx, n, argv) })
    }
}

/// An aggregate from C: its functions, and its data as a function's.
struct UserAggregate {
    step: qsql_function,
    /// Never None in one that is registered (`qsql_create_aggregate` refuses it).
    last: Option<qsql_final>,
    /// Both or neither: a window function.
    window: Option<(qsql_final, qsql_function)>,
    data: *mut c_void,
    destroy: Option<qsql_destroy>,
}

// the caller makes its functions and data safe to use from any thread (qsql.h says so)
unsafe impl Send for UserAggregate {}
unsafe impl Sync for UserAggregate {}

impl Drop for UserAggregate {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            unsafe { destroy(self.data) };
        }
    }
}

/// One group of an aggregate from C: the memory `qsql_aggregate_context` gives it.
struct UserGroup {
    agg: Arc<UserAggregate>,
    memory: Option<Vec<u128>>,
    finished: bool,
}

/// What the engine holds of an aggregate from C; its groups hold it too (its data is not
/// destroyed while one runs).
struct Groups(Arc<UserAggregate>);

impl Aggregate for Groups {
    fn start(&self) -> Box<dyn Accumulator> {
        Box::new(UserGroup { agg: self.0.clone(), memory: None, finished: false })
    }

    fn window(&self) -> bool {
        self.0.window.is_some()
    }
}

impl UserGroup {
    fn call(&mut self, args: &[Value], f: impl FnOnce(*mut qsql_context, c_int, *mut *mut qsql_value)) -> qsql_core::Result<Value> {
        call_c(self.agg.data, &mut self.memory, args, f)
    }
}

impl Accumulator for UserGroup {
    fn step(&mut self, args: &[Value]) -> qsql_core::Result<()> {
        let step = self.agg.step;
        self.call(args, |cx, n, argv| unsafe { step(cx, n, argv) }).map(drop)
    }

    fn inverse(&mut self, args: &[Value]) -> qsql_core::Result<()> {
        let (_, inverse) = self.agg.window.expect("only a window function is run over a window");
        self.call(args, |cx, n, argv| unsafe { inverse(cx, n, argv) }).map(drop)
    }

    fn value(&mut self) -> qsql_core::Result<Value> {
        let (value, _) = self.agg.window.expect("only a window function is run over a window");
        self.call(&[], |cx, _, _| unsafe { value(cx) })
    }

    fn finish(&mut self) -> qsql_core::Result<Value> {
        self.finished = true;
        let Some(last) = self.agg.last else { return Ok(Value::Null) };
        self.call(&[], |cx, _, _| unsafe { last(cx) })
    }
}

impl Drop for UserGroup {
    fn drop(&mut self) {
        // a group a failed statement left: its final function frees what the group holds, as
        // in SQLite (what it returns is not wanted)
        if !self.finished {
            let _ = self.finish();
        }
    }
}

/// A collation from C.
struct UserCollation {
    compare: qsql_compare,
    data: *mut c_void,
    destroy: Option<qsql_destroy>,
}

// the caller makes its function and data safe to use from any thread (qsql.h says so)
unsafe impl Send for UserCollation {}
unsafe impl Sync for UserCollation {}

impl Drop for UserCollation {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            unsafe { destroy(self.data) };
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_create_function(db: *mut qsql, name: *const c_char, nargs: c_int, function: Option<qsql_function>, user_data: *mut c_void, destroy: Option<qsql_destroy>) -> c_int {
    // made first, so that its data is destroyed on every way out but the one that keeps it
    let made = function.map(|call| Arc::new(UserFunction { call, data: user_data, destroy }));
    on_db(db, |conn| {
        let name = text_arg(name, -1, "the function name")?;
        if name.is_empty() {
            return Err(Fail::new(QSQL_ERROR, "a function needs a name"));
        }
        let nargs = usize::try_from(nargs).ok();
        let f = made.map(|u| Arc::new(move |args: &[Value]| u.call(args)) as qsql_core::sql::ScalarFn);
        conn.with_db(false, |db| Ok(db.create_function(name, nargs, f).map(|_| QSQL_OK)?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_create_aggregate(
    db: *mut qsql,
    name: *const c_char,
    nargs: c_int,
    step: Option<qsql_function>,
    last: Option<qsql_final>,
    value: Option<qsql_final>,
    inverse: Option<qsql_function>,
    user_data: *mut c_void,
    destroy: Option<qsql_destroy>,
) -> c_int {
    // made first, so that its data is destroyed on every way out but the one that keeps it
    let made = step.map(|step| Arc::new(UserAggregate { step, last, window: value.zip(inverse), data: user_data, destroy }));
    on_db(db, |conn| {
        let name = text_arg(name, -1, "the aggregate name")?;
        if name.is_empty() {
            return Err(Fail::new(QSQL_ERROR, "an aggregate needs a name"));
        }
        if step.is_some() && last.is_none() {
            return Err(Fail::new(QSQL_MISUSE, "an aggregate needs a final function"));
        }
        if value.is_some() != inverse.is_some() {
            return Err(Fail::new(QSQL_MISUSE, "a window function needs both value and inverse"));
        }
        let nargs = usize::try_from(nargs).ok();
        let f = made.map(|a| Arc::new(Groups(a)) as AggregateFn);
        conn.with_db(false, |db| Ok(db.create_aggregate(name, nargs, f).map(|_| QSQL_OK)?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_aggregate_context(cx: *mut qsql_context, nbytes: usize) -> *mut c_void {
    guard(std::ptr::null_mut(), || {
        let Some(memory) = cx.as_ref().and_then(|c| c.memory.as_mut()) else { return std::ptr::null_mut() };
        if memory.is_none() && nbytes > 0 {
            *memory = Some(vec![0u128; nbytes.div_ceil(16)]);
        }
        memory.as_mut().map_or(std::ptr::null_mut(), |m| m.as_mut_ptr() as *mut c_void)
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_create_collation(db: *mut qsql, name: *const c_char, compare: Option<qsql_compare>, user_data: *mut c_void, destroy: Option<qsql_destroy>) -> c_int {
    // made first, so that its data is destroyed on every way out but the one that keeps it
    let made = compare.map(|compare| Arc::new(UserCollation { compare, data: user_data, destroy }));
    on_db(db, |conn| {
        let name = text_arg(name, -1, "the collation name")?;
        let f = made.map(|c| {
            Arc::new(move |a: &str, b: &str| {
                let compared = catch_unwind(AssertUnwindSafe(|| unsafe { (c.compare)(c.data, a.as_ptr() as *const c_char, a.len(), b.as_ptr() as *const c_char, b.len()) }));
                compared.map(|n| n.cmp(&0)).map_err(|p| Error::Constraint(Fail::internal(p).message))
            }) as CollationFn
        });
        conn.with_db(false, |db| Ok(db.create_collation(name, f).map(|_| QSQL_OK)?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn qsql_user_data(cx: *mut qsql_context) -> *mut c_void {
    cx.as_ref().map_or(std::ptr::null_mut(), |c| c.user_data)
}

fn arg<'a>(v: *mut qsql_value) -> Option<&'a Value> {
    unsafe { v.as_ref().and_then(|v| v.value.as_ref()) }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_type(v: *mut qsql_value) -> c_int {
    guard(QSQL_NULL, || arg(v).map_or(QSQL_NULL, type_code))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_int64(v: *mut qsql_value) -> i64 {
    guard(0, || arg(v).map_or(0, int_of))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_double(v: *mut qsql_value) -> f64 {
    guard(0.0, || arg(v).map_or(0.0, double_of))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_bool(v: *mut qsql_value) -> c_int {
    guard(0, || arg(v).map_or(0, bool_of))
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_text(v: *mut qsql_value, nbytes: *mut usize) -> *const c_char {
    put_len(nbytes, 0);
    let Some(cell) = v.as_ref() else { return std::ptr::null() };
    let text = guard(None, || {
        let made = match arg(v)? {
            Value::Text(s) => s.as_bytes().to_vec(),
            Value::Json(j) => j.to_string().into_bytes(),
            _ => return None,
        };
        // a text may hold NUL bytes: keep them, and one more at the end
        let c = cell.text.get_or_init(|| unsafe { CString::from_vec_unchecked(made) });
        Some((c.as_ptr(), c.as_bytes().len()))
    });
    match text {
        Some((p, n)) => {
            put_len(nbytes, n);
            p
        }
        None => std::ptr::null(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_blob(v: *mut qsql_value, nbytes: *mut usize) -> *const c_void {
    put_len(nbytes, 0);
    let (p, n) = guard((std::ptr::null(), 0), || match arg(v) {
        Some(Value::Blob(b)) => (b.as_ptr(), b.len()),
        Some(Value::Text(s)) => (s.as_ptr(), s.len()),
        _ => (std::ptr::null(), 0),
    });
    put_len(nbytes, n);
    p as *const c_void
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_vector(v: *mut qsql_value, dim: *mut usize) -> *const f32 {
    put_len(dim, 0);
    let (p, n) = guard((std::ptr::null(), 0), || match arg(v) {
        Some(Value::Vector(x)) => (x.as_ptr(), x.len()),
        _ => (std::ptr::null(), 0),
    });
    put_len(dim, n);
    p
}

#[no_mangle]
pub unsafe extern "C" fn qsql_value_json(v: *mut qsql_value, nbytes: *mut usize) -> *const c_char {
    put_len(nbytes, 0);
    let Some(cell) = v.as_ref() else { return std::ptr::null() };
    let Some(value) = arg(v) else { return std::ptr::null() };
    let c = guard(None, || Some(cell.json.get_or_init(|| c_string(serde_json::to_string(value).unwrap_or_default()))));
    match c {
        Some(c) => {
            put_len(nbytes, c.as_bytes().len());
            c.as_ptr()
        }
        None => std::ptr::null(),
    }
}

fn set_result(cx: *mut qsql_context, r: Result<Value, String>) {
    if let Some(cx) = unsafe { cx.as_mut() } {
        cx.result = Some(r);
    }
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_null(cx: *mut qsql_context) {
    set_result(cx, Ok(Value::Null));
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_int64(cx: *mut qsql_context, value: i64) {
    set_result(cx, Ok(Value::Int(value)));
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_double(cx: *mut qsql_context, value: f64) {
    set_result(cx, Ok(Value::Float(value)));
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_bool(cx: *mut qsql_context, value: c_int) {
    set_result(cx, Ok(Value::Bool(value != 0)));
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_text(cx: *mut qsql_context, text: *const c_char, nbytes: i64) {
    guard((), || set_result(cx, text_arg(text, nbytes, "the result").map(|t| Value::Text(t.to_string())).map_err(|f| f.message)));
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_blob(cx: *mut qsql_context, data: *const c_void, nbytes: usize) {
    guard((), || {
        let bytes = if nbytes == 0 || data.is_null() { Vec::new() } else { std::slice::from_raw_parts(data as *const u8, nbytes).to_vec() };
        set_result(cx, Ok(Value::Blob(bytes)))
    });
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_vector(cx: *mut qsql_context, values: *const f32, dim: usize) {
    guard((), || {
        let x = if dim == 0 || values.is_null() { Vec::new() } else { std::slice::from_raw_parts(values, dim).to_vec() };
        set_result(cx, Ok(Value::Vector(x)))
    });
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_json(cx: *mut qsql_context, json: *const c_char, nbytes: i64) {
    guard((), || {
        let r = text_arg(json, nbytes, "the result").map_err(|f| f.message).and_then(|t| serde_json::from_str(t).map(Value::Json).map_err(|e| format!("the result is not JSON ({e})")));
        set_result(cx, r)
    });
}

#[no_mangle]
pub unsafe extern "C" fn qsql_result_error(cx: *mut qsql_context, message: *const c_char, nbytes: i64) {
    guard((), || {
        let m = text_arg(message, nbytes, "the message").map(str::to_string).unwrap_or_else(|f| f.message);
        set_result(cx, Err(m))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(dir: &tempfile::TempDir) -> *mut qsql {
        let path = CString::new(dir.path().join("t.qsql").to_str().unwrap()).unwrap();
        let mut db = std::ptr::null_mut();
        assert_eq!(unsafe { qsql_open(path.as_ptr(), std::ptr::null(), &mut db, std::ptr::null_mut()) }, QSQL_OK);
        db
    }

    #[test]
    fn a_panic_is_an_error_and_the_handle_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let code = on_db(db, |_| panic!("on purpose"));
        assert_eq!(code, QSQL_INTERNAL);
        let message = unsafe { CStr::from_ptr(qsql_errmsg(db)) }.to_string_lossy().into_owned();
        assert!(message.contains("on purpose"), "{message}");
        assert_eq!(unsafe { qsql_exec(db, c"CREATE TABLE t (a INTEGER)".as_ptr()) }, QSQL_OK);
        unsafe { qsql_close(db) };
    }

    #[test]
    fn what_threads_that_ended_left_on_a_handle_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        struct P(*mut qsql);
        unsafe impl Send for P {}
        for _ in 0..50 {
            let p = P(db);
            std::thread::spawn(move || {
                let p = p;
                assert_eq!(unsafe { qsql_exec(p.0, c"SELEC".as_ptr()) }, QSQL_ERROR);
            })
            .join()
            .unwrap();
        }
        assert_eq!(unsafe { qsql_exec(db, c"SELECT 1".as_ptr()) }, QSQL_OK);
        assert!(lock(&unsafe { &*db }.threads).len() <= 2);
        unsafe { qsql_close(db) };
    }

    #[test]
    fn a_statement_in_use_is_refused_to_a_second_caller() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir);
        let mut st = std::ptr::null_mut();
        assert_eq!(unsafe { qsql_prepare(db, c"SELECT ?".as_ptr(), -1, &mut st) }, QSQL_OK);
        let held = unsafe { &*st }.inner.lock().unwrap();
        assert_eq!(unsafe { qsql_bind_int64(st, 1, 1) }, QSQL_MISUSE);
        assert_eq!(unsafe { qsql_step(st) }, QSQL_MISUSE);
        assert!(unsafe { CStr::from_ptr(qsql_errmsg(db)) }.to_string_lossy().contains("in use by another thread"));
        drop(held);
        assert_eq!(unsafe { qsql_bind_int64(st, 1, 1) }, QSQL_OK);
        assert_eq!(unsafe { qsql_step(st) }, QSQL_ROW);
        unsafe {
            qsql_finalize(st);
            qsql_close(db);
        }
    }
}
