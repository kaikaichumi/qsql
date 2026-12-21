//! The native half of the Node.js package (`bindings/node`): Node-API functions over the C
//! interface of `qsql-c`, which `bindings/node/lib/index.js` makes into the interface people
//! use. It is built without Node's headers or import library (see `napi`), so building it
//! needs Rust alone.
//!
//! A database is an external holding a `qsql *` handle, a statement one holding a
//! `qsql_stmt *`; their finalizers close and finalize what the program did not, when the
//! garbage collector takes them or the environment (a worker thread) ends. Each JavaScript
//! `Database` is a handle of its own, so a session of its own to the engine; a worker that
//! opens the same file gets another handle to the same open database.

mod napi;

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::ThreadId;

use ::qsql as c;
use napi::*;

/// Handles open and statements not finalized, in the whole process: what the tests of
/// garbage collection look at.
static LIVE_DATABASES: AtomicI64 = AtomicI64::new(0);
static LIVE_STATEMENTS: AtomicI64 = AtomicI64::new(0);

// what `flags` asks of a row
const F_RAW: u32 = 1;
const F_BIGINT: u32 = 2;
const F_PLUCK: u32 = 4;

// what a run returns: 0 what it changed, GET the first row, ALL every row
const GET: u32 = 1;
const ALL: u32 = 2;

/// Integers from here on are not numbers JavaScript holds exactly.
const MAX_SAFE: u64 = (1 << 53) - 1;

/// Why a call failed, until it is thrown (or a promise is rejected with it).
enum Fault {
    /// A JavaScript exception is pending already.
    Pending,
    /// From the engine: a result code and the message.
    Qsql(c_int, String),
    Type(String),
    Range(String),
    Internal(String),
}

type R<T> = Result<T, Fault>;

fn check(env: napi_env, status: napi_status) -> R<()> {
    if status == NAPI_OK {
        return Ok(());
    }
    let mut pending = false;
    unsafe { (api().napi_is_exception_pending)(env, &mut pending) };
    if pending {
        Err(Fault::Pending)
    } else {
        Err(Fault::Internal(format!("a Node-API call failed with status {status}")))
    }
}

macro_rules! call {
    ($env:expr, $f:ident($($a:expr),* $(,)?)) => {
        check($env, unsafe { (api().$f)($env, $($a),*) })
    };
}

/// What one environment (the main thread, each worker) keeps: the functions it calls back
/// and the class of the errors it throws.
struct EnvData {
    json_parse: napi_ref,
    json_stringify: napi_ref,
    json: napi_ref,
    object_prototype: napi_ref,
    error_class: Cell<napi_ref>,
    /// What a JavaScript function given to SQL threw, to be thrown again by the call that ran
    /// the statement (as better-sqlite3 does) instead of the engine's error about it.
    thrown: Cell<napi_ref>,
    /// Whether the environment is still there, for the functions it gave to SQL.
    alive: Arc<AtomicBool>,
}

unsafe extern "C" fn drop_env_data(_env: napi_env, data: *mut c_void, _hint: *mut c_void) {
    // the references go with the environment
    let data = Box::from_raw(data as *mut EnvData);
    data.alive.store(false, Ordering::Release);
}

/// The exception a JavaScript function threw inside the last statement, if any.
fn take_thrown(env: napi_env) -> Option<napi_value> {
    let data = env_data(env).ok()?;
    let r = data.thrown.replace(null_mut());
    if r.is_null() {
        return None;
    }
    let v = reference_value(env, r).ok();
    unsafe { (api().napi_delete_reference)(env, r) };
    v
}

fn env_data<'a>(env: napi_env) -> R<&'a EnvData> {
    let mut data = null_mut();
    call!(env, napi_get_instance_data(&mut data))?;
    unsafe { (data as *const EnvData).as_ref() }.ok_or_else(|| Fault::Internal("the module is not initialized in this environment".into()))
}

// ---- values ----

fn undefined(env: napi_env) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_get_undefined(&mut v))?;
    Ok(v)
}

fn null(env: napi_env) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_get_null(&mut v))?;
    Ok(v)
}

fn boolean(env: napi_env, b: bool) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_get_boolean(b, &mut v))?;
    Ok(v)
}

fn number(env: napi_env, f: f64) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_create_double(f, &mut v))?;
    Ok(v)
}

fn integer(env: napi_env, i: i64, bigint: bool) -> R<napi_value> {
    if bigint || i.unsigned_abs() > MAX_SAFE {
        let mut v = null_mut();
        call!(env, napi_create_bigint_int64(i, &mut v))?;
        Ok(v)
    } else {
        number(env, i as f64)
    }
}

fn string_bytes(env: napi_env, p: *const c_char, n: usize) -> R<napi_value> {
    let mut v = null_mut();
    let p = if p.is_null() { c"".as_ptr() } else { p };
    call!(env, napi_create_string_utf8(p, n, &mut v))?;
    Ok(v)
}

fn string(env: napi_env, s: &str) -> R<napi_value> {
    string_bytes(env, s.as_ptr() as *const c_char, s.len())
}

fn object(env: napi_env) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_create_object(&mut v))?;
    Ok(v)
}

fn array(env: napi_env, n: usize) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_create_array_with_length(n, &mut v))?;
    Ok(v)
}

fn set_named(env: napi_env, obj: napi_value, name: &CStr, v: napi_value) -> R<()> {
    call!(env, napi_set_named_property(obj, name.as_ptr(), v))
}

fn type_of(env: napi_env, v: napi_value) -> R<c_int> {
    let mut t = 0;
    call!(env, napi_typeof(v, &mut t))?;
    Ok(t)
}

/// A property that is there and is neither undefined nor null.
fn prop(env: napi_env, obj: napi_value, name: &CStr) -> R<Option<napi_value>> {
    if type_of(env, obj)? != OBJECT {
        return Ok(None);
    }
    let mut v = null_mut();
    call!(env, napi_get_named_property(obj, name.as_ptr(), &mut v))?;
    Ok(match type_of(env, v)? {
        UNDEFINED | NULL => None,
        _ => Some(v),
    })
}

fn get_string(env: napi_env, v: napi_value, what: &str) -> R<String> {
    if type_of(env, v)? != STRING {
        return Err(Fault::Type(format!("{what} must be a string")));
    }
    let mut n = 0;
    call!(env, napi_get_value_string_utf8(v, null_mut(), 0, &mut n))?;
    let mut buf = vec![0u8; n + 1];
    call!(env, napi_get_value_string_utf8(v, buf.as_mut_ptr() as *mut c_char, n + 1, &mut n))?;
    buf.truncate(n);
    // what V8 writes as UTF-8 is UTF-8 (a lone surrogate becomes U+FFFD)
    String::from_utf8(buf).map_err(|e| Fault::Internal(e.to_string()))
}

fn get_f64(env: napi_env, v: napi_value, what: &str) -> R<f64> {
    if type_of(env, v)? != NUMBER {
        return Err(Fault::Type(format!("{what} must be a number")));
    }
    let mut f = 0.0;
    call!(env, napi_get_value_double(v, &mut f))?;
    Ok(f)
}

fn get_bool(env: napi_env, v: napi_value) -> R<bool> {
    let mut b = false;
    if type_of(env, v)? == BOOLEAN {
        call!(env, napi_get_value_bool(v, &mut b))?;
    }
    Ok(b)
}

fn get_u32(env: napi_env, v: napi_value) -> R<u32> {
    Ok(get_f64(env, v, "a flag")? as u32)
}

fn c_text(s: String, what: &str) -> R<CString> {
    CString::new(s).map_err(|_| Fault::Type(format!("{what} must not hold a NUL character")))
}

fn reference_value(env: napi_env, r: napi_ref) -> R<napi_value> {
    let mut v = null_mut();
    call!(env, napi_get_reference_value(r, &mut v))?;
    Ok(v)
}

/// `JSON.parse(text)` or `JSON.stringify(value)`.
fn json_call(env: napi_env, stringify: bool, arg: napi_value) -> R<napi_value> {
    let data = env_data(env)?;
    let f = reference_value(env, if stringify { data.json_stringify } else { data.json_parse })?;
    let json = reference_value(env, data.json)?;
    let mut out = null_mut();
    call!(env, napi_call_function(json, f, 1, &arg, &mut out))?;
    Ok(out)
}

// ---- errors ----

unsafe fn error_value(env: napi_env, fault: Fault) -> napi_value {
    let a = api();
    let mut out = null_mut();
    let text = |s: &str| string(env, s).unwrap_or(null_mut());
    match fault {
        Fault::Pending => {
            (a.napi_get_and_clear_last_exception)(env, &mut out);
        }
        Fault::Qsql(code, message) => {
            let name = CStr::from_ptr(c::qsql_errname(code)).to_str().unwrap_or("QSQL_UNKNOWN");
            let class = env_data(env).ok().map(|d| d.error_class.get()).filter(|r| !r.is_null()).and_then(|r| reference_value(env, r).ok());
            match class {
                Some(class) => {
                    let args = [text(&message), text(name), number(env, code as f64).unwrap_or(null_mut())];
                    (a.napi_new_instance)(env, class, 3, args.as_ptr(), &mut out);
                }
                None => {
                    (a.napi_create_error)(env, text(name), text(&message), &mut out);
                }
            }
        }
        Fault::Type(m) => {
            (a.napi_create_type_error)(env, null_mut(), text(&m), &mut out);
        }
        Fault::Range(m) => {
            (a.napi_create_range_error)(env, null_mut(), text(&m), &mut out);
        }
        Fault::Internal(m) => {
            (a.napi_create_error)(env, null_mut(), text(&m), &mut out);
        }
    }
    out
}

unsafe fn throw(env: napi_env, fault: Fault) {
    if matches!(fault, Fault::Pending) {
        return;
    }
    let e = error_value(env, fault);
    if !e.is_null() {
        (api().napi_throw)(env, e);
    }
}

fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    let what = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
    format!("internal error in Qsql's Node addon (a defect; please report it): {what}")
}

/// Run a function called from JavaScript: what fails is thrown, a panic included.
fn entry(env: napi_env, info: napi_callback_info, f: fn(napi_env, &[napi_value]) -> R<napi_value>) -> napi_value {
    let out = catch_unwind(AssertUnwindSafe(|| {
        let mut argc = 6usize;
        let mut argv = [null_mut(); 6];
        call!(env, napi_get_cb_info(info, &mut argc, argv.as_mut_ptr(), null_mut(), null_mut()))?;
        // missing arguments read as undefined
        let undef = undefined(env)?;
        for a in argv.iter_mut().skip(argc) {
            *a = undef;
        }
        // (one a statement before this call left would be thrown for the wrong call)
        let _ = take_thrown(env);
        f(env, &argv)
    }));
    match out {
        Ok(Ok(v)) => v,
        Ok(Err(fault)) => {
            match (&fault, take_thrown(env)) {
                (Fault::Qsql(..), Some(e)) => unsafe {
                    (api().napi_throw)(env, e);
                },
                _ => unsafe { throw(env, fault) },
            }
            null_mut()
        }
        Err(p) => {
            unsafe { throw(env, Fault::Internal(panic_text(p))) };
            null_mut()
        }
    }
}

/// The engine's error after a call on a database: its extended code (the kind of a constraint)
/// and message.
fn db_fault(db: *mut c::qsql, _rc: c_int) -> Fault {
    unsafe { Fault::Qsql(c::qsql_extended_errcode(db), CStr::from_ptr(c::qsql_errmsg(db)).to_string_lossy().into_owned()) }
}

fn stmt_fault(st: *mut c::qsql_stmt, _rc: c_int) -> Fault {
    unsafe { Fault::Qsql(c::qsql_stmt_extended_errcode(st), CStr::from_ptr(c::qsql_stmt_errmsg(st)).to_string_lossy().into_owned()) }
}

// ---- handles ----

struct DbBox {
    ptr: Cell<*mut c::qsql>,
    /// The runs on the thread pool not yet started: `interrupt` stops them before they start.
    pending: RefCell<Vec<Weak<AtomicBool>>>,
}

struct StmtBox {
    ptr: Cell<*mut c::qsql_stmt>,
    /// How its last run's retrieve() was answered (`qsql_stmt_info`).
    info: RefCell<Option<String>>,
}

unsafe extern "C" fn finalize_db(_env: napi_env, data: *mut c_void, _hint: *mut c_void) {
    let b = Box::from_raw(data as *mut DbBox);
    if !b.ptr.get().is_null() {
        c::qsql_close(b.ptr.get());
        LIVE_DATABASES.fetch_sub(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn finalize_stmt(_env: napi_env, data: *mut c_void, _hint: *mut c_void) {
    let b = Box::from_raw(data as *mut StmtBox);
    if !b.ptr.get().is_null() {
        c::qsql_finalize(b.ptr.get());
        LIVE_STATEMENTS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn external<'a, T>(env: napi_env, v: napi_value, what: &str) -> R<&'a T> {
    if type_of(env, v)? != EXTERNAL {
        return Err(Fault::Type(format!("not a {what}")));
    }
    let mut p = null_mut();
    call!(env, napi_get_value_external(v, &mut p))?;
    Ok(unsafe { &*(p as *const T) })
}

fn db_of(env: napi_env, v: napi_value) -> R<*mut c::qsql> {
    let b: &DbBox = external(env, v, "database")?;
    let p = b.ptr.get();
    if p.is_null() {
        return Err(Fault::Qsql(c::QSQL_MISUSE, "the database is closed".into()));
    }
    Ok(p)
}

fn stmt_of<'a>(env: napi_env, v: napi_value) -> R<(&'a StmtBox, *mut c::qsql_stmt)> {
    let b: &StmtBox = external(env, v, "statement")?;
    let p = b.ptr.get();
    if p.is_null() {
        return Err(Fault::Qsql(c::QSQL_MISUSE, "the statement is finalized".into()));
    }
    Ok((b, p))
}

// ---- the functions ----

/// init(QsqlError): the class of the errors the engine reports.
fn init(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let data = env_data(env)?;
    let mut r = null_mut();
    call!(env, napi_create_reference(args[0], 1, &mut r))?;
    let old = data.error_class.replace(r);
    if !old.is_null() {
        call!(env, napi_delete_reference(old))?;
    }
    undefined(env)
}

fn version(env: napi_env, _: &[napi_value]) -> R<napi_value> {
    string(env, unsafe { CStr::from_ptr(c::qsql_version()) }.to_str().unwrap_or(""))
}

fn live_objects(env: napi_env, _: &[napi_value]) -> R<napi_value> {
    let o = object(env)?;
    set_named(env, o, c"databases", number(env, LIVE_DATABASES.load(Ordering::Relaxed) as f64)?)?;
    set_named(env, o, c"statements", number(env, LIVE_STATEMENTS.load(Ordering::Relaxed) as f64)?)?;
    Ok(o)
}

/// open(path, {memoryBudget, analyzer, busyTimeout (seconds), background, keepFreePages, create}).
fn open(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let path = c_text(get_string(env, args[0], "the path")?, "the path")?;
    let o = args[1];
    let text = |name: &CStr| -> R<Option<CString>> {
        match prop(env, o, name)? {
            Some(v) => Ok(Some(c_text(get_string(env, v, name.to_str().unwrap_or(""))?, "an option")?)),
            None => Ok(None),
        }
    };
    let flag = |name: &CStr, default: bool| -> R<bool> { prop(env, o, name)?.map_or(Ok(default), |v| get_bool(env, v)) };
    let budget = text(c"memoryBudget")?;
    let analyzer = text(c"analyzer")?;
    let mut options = std::mem::MaybeUninit::<c::qsql_options>::uninit();
    let mut options = unsafe {
        c::qsql_options_init(options.as_mut_ptr());
        options.assume_init()
    };
    options.memory_budget = budget.as_ref().map_or(std::ptr::null(), |b| b.as_ptr());
    options.analyzer = analyzer.as_ref().map_or(std::ptr::null(), |a| a.as_ptr());
    if let Some(t) = prop(env, o, c"busyTimeout")? {
        options.busy_timeout = get_f64(env, t, "busyTimeout")?;
    }
    options.background = flag(c"background", true)? as c_int;
    options.keep_free_pages = flag(c"keepFreePages", false)? as c_int;
    options.create = flag(c"create", true)? as c_int;
    let mut db = null_mut();
    let mut err: *mut c_char = null_mut();
    let rc = unsafe { c::qsql_open(path.as_ptr(), &options, &mut db, &mut err) };
    if rc != c::QSQL_OK {
        let message = if err.is_null() { String::new() } else { unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned() };
        unsafe { c::qsql_free(err as *mut c_void) };
        return Err(Fault::Qsql(rc, message));
    }
    LIVE_DATABASES.fetch_add(1, Ordering::Relaxed);
    let b = Box::into_raw(Box::new(DbBox { ptr: Cell::new(db), pending: RefCell::new(Vec::new()) }));
    let mut v = null_mut();
    if let Err(e) = call!(env, napi_create_external(b as *mut c_void, Some(finalize_db), null_mut(), &mut v)) {
        unsafe { finalize_db(env, b as *mut c_void, null_mut()) };
        return Err(e);
    }
    Ok(v)
}

fn close(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let b: &DbBox = external(env, args[0], "database")?;
    let p = b.ptr.get();
    if !p.is_null() {
        if unsafe { c::qsql_close(p) } != c::QSQL_OK {
            return Err(Fault::Qsql(c::QSQL_MISUSE, "a function given to SQL cannot close the database its statement runs on".into()));
        }
        b.ptr.set(null_mut());
        LIVE_DATABASES.fetch_sub(1, Ordering::Relaxed);
    }
    undefined(env)
}

/// interrupt(db): stop what the connection runs now, and its runs on the thread pool that
/// have not started.
fn interrupt(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let b: &DbBox = external(env, args[0], "database")?;
    for job in b.pending.borrow_mut().drain(..) {
        if let Some(cancelled) = job.upgrade() {
            cancelled.store(true, Ordering::Release);
        }
    }
    if !b.ptr.get().is_null() {
        unsafe { c::qsql_interrupt(b.ptr.get()) };
    }
    undefined(env)
}

fn exec(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    let sql = c_text(get_string(env, args[1], "the SQL text")?, "the SQL text")?;
    let rc = unsafe { c::qsql_exec(db, sql.as_ptr()) };
    if rc != c::QSQL_OK {
        return Err(db_fault(db, rc));
    }
    undefined(env)
}

/// A call on the database that only says whether it worked: begin, commit, ...
fn db_call(env: napi_env, args: &[napi_value], f: unsafe extern "C" fn(*mut c::qsql) -> c_int) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    let rc = unsafe { f(db) };
    if rc != c::QSQL_OK {
        return Err(db_fault(db, rc));
    }
    undefined(env)
}

fn begin(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    db_call(env, args, c::qsql_begin)
}

fn commit(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    db_call(env, args, c::qsql_commit)
}

fn rollback(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    db_call(env, args, c::qsql_rollback)
}

fn commit_or_rollback(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    db_call(env, args, c::qsql_commit_or_rollback)
}

fn in_transaction(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    boolean(env, unsafe { c::qsql_in_transaction(db) } == 1)
}

/// prepare(db, sql) -> [statement, parameter count, names (null for unnamed), read-only]
fn prepare(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    let sql = get_string(env, args[1], "the SQL text")?;
    let mut st = null_mut();
    let rc = unsafe { c::qsql_prepare(db, sql.as_ptr() as *const c_char, sql.len() as i64, &mut st) };
    if rc != c::QSQL_OK {
        return Err(db_fault(db, rc));
    }
    LIVE_STATEMENTS.fetch_add(1, Ordering::Relaxed);
    let b = Box::into_raw(Box::new(StmtBox { ptr: Cell::new(st), info: RefCell::new(None) }));
    let mut handle = null_mut();
    if let Err(e) = call!(env, napi_create_external(b as *mut c_void, Some(finalize_stmt), null_mut(), &mut handle)) {
        unsafe { finalize_stmt(env, b as *mut c_void, null_mut()) };
        return Err(e);
    }
    let count = unsafe { c::qsql_bind_parameter_count(st) };
    let names = array(env, count as usize)?;
    for i in 0..count {
        let n = unsafe { c::qsql_bind_parameter_name(st, i + 1) };
        let v = if n.is_null() { null(env)? } else { string(env, unsafe { CStr::from_ptr(n) }.to_str().unwrap_or(""))? };
        call!(env, napi_set_element(names, i as u32, v))?;
    }
    let out = array(env, 4)?;
    let readonly = unsafe { c::qsql_stmt_readonly(st) } == 1;
    for (i, v) in [handle, number(env, count as f64)?, names, boolean(env, readonly)?].into_iter().enumerate() {
        call!(env, napi_set_element(out, i as u32, v))?;
    }
    Ok(out)
}

fn finalize(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let b: &StmtBox = external(env, args[0], "statement")?;
    let p = b.ptr.replace(null_mut());
    if !p.is_null() {
        unsafe { c::qsql_finalize(p) };
        LIVE_STATEMENTS.fetch_sub(1, Ordering::Relaxed);
    }
    undefined(env)
}

/// Where a JavaScript value goes: a statement's parameter, or what a function given to SQL
/// returns.
#[derive(Clone, Copy)]
enum Sink {
    Param(*mut c::qsql_stmt, c_int),
    Result(*mut c::qsql_context),
}

impl Sink {
    fn label(self) -> String {
        match self {
            Sink::Param(_, i) => format!("parameter {i}"),
            Sink::Result(_) => "the function's result".into(),
        }
    }

    /// Each call gives the C call's result code (a result cannot fail here).
    fn put(self, null: bool, b: Option<bool>, i: Option<i64>, f: Option<f64>) -> c_int {
        unsafe {
            match self {
                Sink::Param(st, at) => match (null, b, i, f) {
                    (true, ..) => c::qsql_bind_null(st, at),
                    (_, Some(b), ..) => c::qsql_bind_bool(st, at, b as c_int),
                    (_, _, Some(i), _) => c::qsql_bind_int64(st, at, i),
                    (_, _, _, Some(f)) => c::qsql_bind_double(st, at, f),
                    _ => c::QSQL_MISUSE,
                },
                Sink::Result(cx) => {
                    match (null, b, i, f) {
                        (true, ..) => c::qsql_result_null(cx),
                        (_, Some(b), ..) => c::qsql_result_bool(cx, b as c_int),
                        (_, _, Some(i), _) => c::qsql_result_int64(cx, i),
                        (_, _, _, Some(f)) => c::qsql_result_double(cx, f),
                        _ => {}
                    }
                    c::QSQL_OK
                }
            }
        }
    }

    fn text(self, s: &str, json: bool) -> c_int {
        let (p, n) = (s.as_ptr() as *const c_char, s.len() as i64);
        unsafe {
            match (self, json) {
                (Sink::Param(st, at), false) => c::qsql_bind_text(st, at, p, n),
                (Sink::Param(st, at), true) => c::qsql_bind_json(st, at, p, n),
                (Sink::Result(cx), false) => {
                    c::qsql_result_text(cx, p, n);
                    c::QSQL_OK
                }
                (Sink::Result(cx), true) => {
                    c::qsql_result_json(cx, p, n);
                    c::QSQL_OK
                }
            }
        }
    }

    fn blob(self, data: *const c_void, n: usize) -> c_int {
        unsafe {
            match self {
                Sink::Param(st, at) => c::qsql_bind_blob(st, at, data, n),
                Sink::Result(cx) => {
                    c::qsql_result_blob(cx, data, n);
                    c::QSQL_OK
                }
            }
        }
    }

    fn vector(self, x: *const f32, n: usize) -> c_int {
        unsafe {
            match self {
                Sink::Param(st, at) => c::qsql_bind_vector(st, at, x, n),
                Sink::Result(cx) => {
                    c::qsql_result_vector(cx, x, n);
                    c::QSQL_OK
                }
            }
        }
    }
}

/// Put one JavaScript value where `to` says; the C call's result code.
fn put_value(env: napi_env, to: Sink, v: napi_value) -> R<c_int> {
    Ok(match type_of(env, v)? {
        UNDEFINED | NULL => to.put(true, None, None, None),
        BOOLEAN => to.put(false, Some(get_bool(env, v)?), None, None),
        NUMBER => {
            let f = get_f64(env, v, "a number")?;
            // a whole number is an INTEGER (a REAL column takes it as a REAL)
            if f.fract() == 0.0 && f.abs() < 9.2e18 {
                to.put(false, None, Some(f as i64), None)
            } else {
                to.put(false, None, None, Some(f))
            }
        }
        BIGINT => {
            let (mut i, mut lossless) = (0i64, false);
            call!(env, napi_get_value_bigint_int64(v, &mut i, &mut lossless))?;
            if !lossless {
                return Err(Fault::Range(format!("{}: a BigInt beyond 64 bits", to.label())));
            }
            to.put(false, None, Some(i), None)
        }
        STRING => to.text(&get_string(env, v, "a string")?, false),
        OBJECT => {
            let mut typed = false;
            call!(env, napi_is_typedarray(v, &mut typed))?;
            if typed {
                let (mut kind, mut len, mut data) = (0, 0usize, null_mut());
                call!(env, napi_get_typedarray_info(v, &mut kind, &mut len, &mut data, null_mut(), null_mut()))?;
                match kind {
                    // a Buffer is a Uint8Array
                    UINT8_ARRAY | UINT8_CLAMPED_ARRAY | INT8_ARRAY => to.blob(data, len),
                    FLOAT32_ARRAY => to.vector(data as *const f32, len),
                    FLOAT64_ARRAY => {
                        let x: Vec<f32> = unsafe { std::slice::from_raw_parts(data as *const f64, len) }.iter().map(|d| *d as f32).collect();
                        to.vector(x.as_ptr(), x.len())
                    }
                    _ => return Err(Fault::Type(format!("{}: a typed array is a BLOB (Uint8Array, Buffer) or a VECTOR (Float32Array, Float64Array), not this kind", to.label()))),
                }
            } else {
                let mut buffer = false;
                call!(env, napi_is_arraybuffer(v, &mut buffer))?;
                if buffer {
                    let (mut data, mut len) = (null_mut(), 0usize);
                    call!(env, napi_get_arraybuffer_info(v, &mut data, &mut len))?;
                    to.blob(data, len)
                } else if plain(env, v)? {
                    let text = json_call(env, true, v)?;
                    to.text(&get_string(env, text, "JSON")?, true)
                } else {
                    return Err(Fault::Type(format!("{}: an object is JSON when it is a plain object or an array; this one is neither (a Date, a Map, a class instance): convert it first", to.label())));
                }
            }
        }
        _ => return Err(Fault::Type(format!("{}: a symbol or a function cannot be stored", to.label()))),
    })
}

/// Bind one JavaScript value to parameter `index` (from 1).
fn bind_one(env: napi_env, st: *mut c::qsql_stmt, index: c_int, v: napi_value) -> R<()> {
    let rc = put_value(env, Sink::Param(st, index), v)?;
    if rc != c::QSQL_OK {
        return Err(stmt_fault(st, rc));
    }
    Ok(())
}

/// An array, or an object made by `{}` or `Object.create(null)`.
fn plain(env: napi_env, v: napi_value) -> R<bool> {
    let mut is_array = false;
    call!(env, napi_is_array(v, &mut is_array))?;
    if is_array {
        return Ok(true);
    }
    let mut proto = null_mut();
    call!(env, napi_get_prototype(v, &mut proto))?;
    if type_of(env, proto)? == NULL {
        return Ok(true);
    }
    let object_prototype = reference_value(env, env_data(env)?.object_prototype)?;
    let mut same = false;
    call!(env, napi_strict_equals(proto, object_prototype, &mut same))?;
    Ok(same)
}

/// Bind every parameter from a JavaScript array, after making the statement ready.
fn bind_all(env: napi_env, st: *mut c::qsql_stmt, params: napi_value) -> R<()> {
    unsafe { c::qsql_reset(st) };
    let mut n = 0u32;
    call!(env, napi_get_array_length(params, &mut n))?;
    let count = unsafe { c::qsql_bind_parameter_count(st) } as u32;
    if n != count {
        return Err(Fault::Range(format!("the statement takes {count} parameter{}, {n} given", if count == 1 { "" } else { "s" })));
    }
    for i in 0..n {
        let mut v = null_mut();
        call!(env, napi_get_element(params, i, &mut v))?;
        bind_one(env, st, i as c_int + 1, v)?;
    }
    Ok(())
}

/// Where a value comes from: a column of a statement's current row, or an argument of a
/// function given to SQL. The two are read alike.
#[derive(Clone, Copy)]
enum Source {
    Column(*mut c::qsql_stmt, c_int),
    Arg(*mut c::qsql_value),
}

/// A value as JavaScript gets it.
fn get_value(env: napi_env, from: Source, flags: u32) -> R<napi_value> {
    let mut n = 0usize;
    macro_rules! read {
        ($col:ident, $arg:ident $(, $out:expr)?) => {
            unsafe {
                match from {
                    Source::Column(st, i) => c::$col(st, i $(, $out)?),
                    Source::Arg(v) => c::$arg(v $(, $out)?),
                }
            }
        };
    }
    match read!(qsql_column_type, qsql_value_type) {
        c::QSQL_INTEGER => integer(env, read!(qsql_column_int64, qsql_value_int64), flags & F_BIGINT != 0),
        c::QSQL_REAL => number(env, read!(qsql_column_double, qsql_value_double)),
        c::QSQL_BOOLEAN => boolean(env, read!(qsql_column_bool, qsql_value_bool) != 0),
        c::QSQL_TEXT => {
            let p = read!(qsql_column_text, qsql_value_text, &mut n);
            string_bytes(env, p, n)
        }
        c::QSQL_BLOB => {
            static EMPTY: [u8; 1] = [0];
            let p = read!(qsql_column_blob, qsql_value_blob, &mut n);
            let p = if p.is_null() { EMPTY.as_ptr() as *const c_void } else { p };
            let mut v = null_mut();
            call!(env, napi_create_buffer_copy(n, p, null_mut(), &mut v))?;
            Ok(v)
        }
        c::QSQL_VECTOR => {
            let p = read!(qsql_column_vector, qsql_value_vector, &mut n);
            let (mut data, mut buffer, mut v) = (null_mut(), null_mut(), null_mut());
            call!(env, napi_create_arraybuffer(n * 4, &mut data, &mut buffer))?;
            if n > 0 {
                unsafe { std::ptr::copy_nonoverlapping(p, data as *mut f32, n) };
            }
            call!(env, napi_create_typedarray(FLOAT32_ARRAY, n, buffer, 0, &mut v))?;
            Ok(v)
        }
        c::QSQL_JSON => {
            let p = read!(qsql_column_json, qsql_value_json, &mut n);
            json_call(env, false, string_bytes(env, p, n)?)
        }
        _ => null(env),
    }
}

/// The value of column `i` of the current row.
fn column(env: napi_env, st: *mut c::qsql_stmt, i: c_int, flags: u32) -> R<napi_value> {
    get_value(env, Source::Column(st, i), flags)
}

/// The current row as an object by column name (or as `flags` asks), with the names made once
/// for every row of one call in `keys`.
fn row(env: napi_env, st: *mut c::qsql_stmt, flags: u32, keys: &mut Vec<napi_value>) -> R<napi_value> {
    let n = unsafe { c::qsql_column_count(st) };
    if flags & F_PLUCK != 0 {
        return column(env, st, 0, flags);
    }
    if flags & F_RAW != 0 {
        let out = array(env, n as usize)?;
        for i in 0..n {
            call!(env, napi_set_element(out, i as u32, column(env, st, i, flags)?))?;
        }
        return Ok(out);
    }
    if keys.len() != n as usize {
        keys.clear();
        for i in 0..n {
            let name = unsafe { c::qsql_column_name(st, i) };
            keys.push(string(env, unsafe { CStr::from_ptr(name) }.to_str().unwrap_or(""))?);
        }
    }
    let out = object(env)?;
    for i in 0..n {
        call!(env, napi_set_property(out, keys[i as usize], column(env, st, i, flags)?))?;
    }
    Ok(out)
}

/// What a run gives, from the result code of its first step on: rows, a row, or what it changed.
fn collect(env: napi_env, b: &StmtBox, st: *mut c::qsql_stmt, mode: u32, flags: u32, first: c_int) -> R<napi_value> {
    let mut rc = first;
    let mut keys = Vec::new();
    let out = match mode {
        GET => match rc {
            c::QSQL_ROW => row(env, st, flags, &mut keys)?,
            c::QSQL_DONE => undefined(env)?,
            _ => return Err(stmt_fault(st, rc)),
        },
        ALL => {
            let out = array(env, 0)?;
            let mut i = 0;
            while rc == c::QSQL_ROW {
                call!(env, napi_set_element(out, i, row(env, st, flags, &mut keys)?))?;
                i += 1;
                rc = unsafe { c::qsql_step(st) };
            }
            if rc != c::QSQL_DONE {
                return Err(stmt_fault(st, rc));
            }
            out
        }
        _ => {
            while rc == c::QSQL_ROW {
                rc = unsafe { c::qsql_step(st) };
            }
            if rc != c::QSQL_DONE {
                return Err(stmt_fault(st, rc));
            }
            let out = object(env)?;
            set_named(env, out, c"changes", number(env, unsafe { c::qsql_stmt_changes(st) } as f64)?)?;
            set_named(env, out, c"lastInsertRowid", integer(env, unsafe { c::qsql_stmt_last_insert_rowid(st) }, flags & F_BIGINT != 0)?)?;
            out
        }
    };
    let info = unsafe { c::qsql_stmt_info(st) };
    *b.info.borrow_mut() = (!info.is_null()).then(|| unsafe { CStr::from_ptr(info) }.to_string_lossy().into_owned());
    Ok(out)
}

/// run(statement, params, mode, flags): bind, run, read, reset.
fn run(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let (b, st) = stmt_of(env, args[0])?;
    let (mode, flags) = (get_u32(env, args[2])?, get_u32(env, args[3])?);
    bind_all(env, st, args[1])?;
    let first = unsafe { c::qsql_step(st) };
    let out = collect(env, b, st, mode, flags, first);
    unsafe { c::qsql_reset(st) };
    out
}

/// bind(statement, params): for step-by-step reading.
fn bind(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let (_, st) = stmt_of(env, args[0])?;
    bind_all(env, st, args[1])?;
    undefined(env)
}

/// step(statement, flags): the next row, or undefined after the last.
fn step(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let (_, st) = stmt_of(env, args[0])?;
    let flags = get_u32(env, args[1])?;
    match unsafe { c::qsql_step(st) } {
        c::QSQL_ROW => row(env, st, flags, &mut Vec::new()),
        c::QSQL_DONE => undefined(env),
        rc => Err(stmt_fault(st, rc)),
    }
}

fn reset(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let (_, st) = stmt_of(env, args[0])?;
    unsafe { c::qsql_reset(st) };
    undefined(env)
}

fn info(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let b: &StmtBox = external(env, args[0], "statement")?;
    let info = b.info.borrow().clone();
    match info {
        Some(s) => string(env, &s),
        None => null(env),
    }
}

/// A run on the thread pool: the statement's first step there, the rest here when it is done.
struct Job {
    statement: napi_ref,
    b: *const StmtBox,
    st: *mut c::qsql_stmt,
    mode: u32,
    flags: u32,
    deferred: napi_deferred,
    work: napi_async_work,
    rc: c_int,
    /// Set by `interrupt` while the run waits for its turn on the thread pool.
    cancelled: Arc<AtomicBool>,
    /// Whether it was stopped before it began.
    skipped: bool,
}

unsafe extern "C" fn job_execute(_env: napi_env, data: *mut c_void) {
    let job = &mut *(data as *mut Job);
    if job.cancelled.load(Ordering::Acquire) {
        job.skipped = true;
        return;
    }
    // nothing here may call into JavaScript; qsql_step catches its own panics
    job.rc = c::qsql_step(job.st);
}

unsafe extern "C" fn job_complete(env: napi_env, _status: napi_status, data: *mut c_void) {
    let job = Box::from_raw(data as *mut Job);
    let out = catch_unwind(AssertUnwindSafe(|| {
        if job.skipped {
            return Err(Fault::Qsql(c::QSQL_INTERRUPT, "interrupted".into()));
        }
        let out = collect(env, &*job.b, job.st, job.mode, job.flags, job.rc);
        c::qsql_reset(job.st);
        out
    }))
    .unwrap_or_else(|p| Err(Fault::Internal(panic_text(p))));
    let a = api();
    match out {
        Ok(v) => {
            (a.napi_resolve_deferred)(env, job.deferred, v);
        }
        Err(fault) => {
            let e = error_value(env, fault);
            (a.napi_reject_deferred)(env, job.deferred, e);
        }
    }
    (a.napi_delete_reference)(env, job.statement);
    (a.napi_delete_async_work)(env, job.work);
}

/// runAsync(db, statement, params, mode, flags) -> a promise of what run gives. The statement
/// is kept from the garbage collector until it is settled.
fn run_async(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db: &DbBox = external(env, args[0], "database")?;
    let (b, st) = stmt_of(env, args[1])?;
    let (mode, flags) = (get_u32(env, args[3])?, get_u32(env, args[4])?);
    bind_all(env, st, args[2])?;
    let mut statement = null_mut();
    call!(env, napi_create_reference(args[1], 1, &mut statement))?;
    let (mut deferred, mut promise) = (null_mut(), null_mut());
    call!(env, napi_create_promise(&mut deferred, &mut promise))?;
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut pending = db.pending.borrow_mut();
        pending.retain(|w| w.strong_count() > 0);
        pending.push(Arc::downgrade(&cancelled));
    }
    let job = Box::into_raw(Box::new(Job { statement, b, st, mode, flags, deferred, work: null_mut(), rc: 0, cancelled, skipped: false }));
    let name = string(env, "qsql")?;
    let mut work = null_mut();
    call!(env, napi_create_async_work(null_mut(), name, job_execute, job_complete, job as *mut c_void, &mut work))?;
    unsafe { (*job).work = work };
    call!(env, napi_queue_async_work(work))?;
    Ok(promise)
}

/// A JavaScript function given to SQL. It can only be called on the thread of the
/// environment that gave it, while that thread runs a statement for it (a synchronous call):
/// anywhere else (a run on the thread pool, another worker's connection to the database, the
/// engine's own threads) the call fails instead of waiting for a thread that will not come.
struct JsFunction {
    env: napi_env,
    function: napi_ref,
    thread: ThreadId,
    alive: Arc<AtomicBool>,
    name: String,
    flags: u32,
}

/// Run `f`, a call SQL makes of the JavaScript function `name` (`part` says which of an
/// aggregate's), on the thread of the environment and inside a handle scope. Anywhere else, or
/// if `f` throws, the call fails; what it threw is kept, to be thrown by the call that ran the
/// statement.
unsafe fn call_js(cx: *mut c::qsql_context, env: napi_env, thread: ThreadId, alive: &AtomicBool, name: &str, part: &str, f: impl FnOnce() -> R<()>) {
    if !alive.load(Ordering::Acquire) || std::thread::current().id() != thread {
        let m = format!("the JavaScript function {name}(){part} can only run in a synchronous call on the thread that gave it to SQL: not in runAsync, getAsync or allAsync, nor for another worker's connection");
        c::qsql_result_error(cx, m.as_ptr() as *const c_char, m.len() as i64);
        return;
    }
    let mut scope = null_mut();
    if (api().napi_open_handle_scope)(env, &mut scope) != NAPI_OK {
        let m = "the function could not be called";
        c::qsql_result_error(cx, m.as_ptr() as *const c_char, m.len() as i64);
        return;
    }
    let called = catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|p| Err(Fault::Internal(panic_text(p))));
    if let Err(fault) = called {
        let e = error_value(env, fault);
        let message = format!("the JavaScript function {name}(){part} threw");
        if let Ok(data) = env_data(env) {
            let mut r = null_mut();
            if !e.is_null() && (api().napi_create_reference)(env, e, 1, &mut r) == NAPI_OK {
                let old = data.thrown.replace(r);
                if !old.is_null() {
                    (api().napi_delete_reference)(env, old);
                }
            }
        }
        c::qsql_result_error(cx, message.as_ptr() as *const c_char, message.len() as i64);
    }
    (api().napi_close_handle_scope)(env, scope);
}

/// The arguments of a call from SQL as JavaScript values.
unsafe fn js_args(env: napi_env, argc: c_int, argv: *mut *mut c::qsql_value, flags: u32) -> R<Vec<napi_value>> {
    (0..argc.max(0) as usize).map(|i| get_value(env, Source::Arg(*argv.add(i)), flags)).collect()
}

unsafe extern "C" fn js_function_call(cx: *mut c::qsql_context, argc: c_int, argv: *mut *mut c::qsql_value) {
    let f = &*(c::qsql_user_data(cx) as *const JsFunction);
    let env = f.env;
    call_js(cx, env, f.thread, &f.alive, &f.name, "", || {
        let args = js_args(env, argc, argv, f.flags)?;
        let function = reference_value(env, f.function)?;
        let this = undefined(env)?;
        let mut out = null_mut();
        call!(env, napi_call_function(this, function, args.len(), args.as_ptr(), &mut out))?;
        put_value(env, Sink::Result(cx), out)?;
        Ok(())
    });
}

unsafe extern "C" fn js_function_drop(data: *mut c_void) {
    let f = Box::from_raw(data as *mut JsFunction);
    // the reference can only be let go of where it was made, while that is there
    if f.alive.load(Ordering::Acquire) && std::thread::current().id() == f.thread {
        (api().napi_delete_reference)(f.env, f.function);
    }
}

/// function(db, name, nargs, fn or null, flags): give SQL a JavaScript function (nargs -1:
/// any number), or take one back.
fn function(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    let name = get_string(env, args[1], "the function name")?;
    let cname = c_text(name.clone(), "the function name")?;
    let nargs = get_f64(env, args[2], "the number of arguments")? as c_int;
    if type_of(env, args[3])? != FUNCTION {
        let rc = unsafe { c::qsql_create_function(db, cname.as_ptr(), nargs, None, null_mut(), None) };
        return if rc == c::QSQL_OK { undefined(env) } else { Err(db_fault(db, rc)) };
    }
    let mut function = null_mut();
    call!(env, napi_create_reference(args[3], 1, &mut function))?;
    let data = env_data(env)?;
    let f = Box::new(JsFunction { env, function, thread: std::thread::current().id(), alive: data.alive.clone(), name, flags: get_u32(env, args[4])? });
    let rc = unsafe { c::qsql_create_function(db, cname.as_ptr(), nargs, Some(js_function_call), Box::into_raw(f) as *mut c_void, Some(js_function_drop)) };
    if rc != c::QSQL_OK {
        return Err(db_fault(db, rc));
    }
    undefined(env)
}

/// A JavaScript aggregate given to SQL, as better-sqlite3's `aggregate` takes it: each group's
/// total begins as `start` (or what `start()` returns), `step(total, ...args)` returns the next
/// one (undefined keeps it), `inverse(total, ...args)` takes a row back over a window, and the
/// result is `result(total)`, or the total. It runs where a JavaScript function does.
struct JsAggregate {
    env: napi_env,
    /// [start, step, inverse, result]
    fns: napi_ref,
    thread: ThreadId,
    alive: Arc<AtomicBool>,
    name: String,
    flags: u32,
}

/// A group's state, in the memory the C interface keeps for it (zero at first).
#[repr(C)]
struct JsGroup {
    /// An array of one element, the total (a reference holds no number in Node-API 8).
    total: napi_ref,
    /// A window's value was asked for: its final result is not wanted (better-sqlite3).
    window: bool,
}

impl JsAggregate {
    fn function(&self, i: u32) -> R<napi_value> {
        let fns = reference_value(self.env, self.fns)?;
        let mut v = null_mut();
        call!(self.env, napi_get_element(fns, i, &mut v))?;
        Ok(v)
    }

    /// The array holding the group's total, made with the start value for a group that has
    /// none yet.
    unsafe fn total(&self, cx: *mut c::qsql_context) -> R<napi_value> {
        let env = self.env;
        let group = c::qsql_aggregate_context(cx, std::mem::size_of::<JsGroup>()) as *mut JsGroup;
        let group = group.as_mut().ok_or_else(|| Fault::Internal("no memory for the group".into()))?;
        if !group.total.is_null() {
            return reference_value(env, group.total);
        }
        let mut start = self.function(0)?;
        if type_of(env, start)? == FUNCTION {
            let this = undefined(env)?;
            let mut out = null_mut();
            call!(env, napi_call_function(this, start, 0, null_mut(), &mut out))?;
            start = out;
        }
        let holder = array(env, 1)?;
        call!(env, napi_set_element(holder, 0, start))?;
        call!(env, napi_create_reference(holder, 1, &mut group.total))?;
        Ok(holder)
    }

    /// `step` or `inverse` (1 or 2) with the total and the arguments: the next total.
    unsafe fn fold(&self, cx: *mut c::qsql_context, which: u32, argc: c_int, argv: *mut *mut c::qsql_value) -> R<()> {
        let env = self.env;
        let holder = self.total(cx)?;
        let mut args = vec![null_mut()];
        call!(env, napi_get_element(holder, 0, &mut args[0]))?;
        args.extend(js_args(env, argc, argv, self.flags)?);
        let (f, this) = (self.function(which)?, undefined(env)?);
        let mut out = null_mut();
        call!(env, napi_call_function(this, f, args.len(), args.as_ptr(), &mut out))?;
        if type_of(env, out)? != UNDEFINED {
            call!(env, napi_set_element(holder, 0, out))?;
        }
        Ok(())
    }

    /// The result of the total so far, set as the call's.
    unsafe fn result(&self, cx: *mut c::qsql_context) -> R<()> {
        let env = self.env;
        let holder = self.total(cx)?;
        let mut total = null_mut();
        call!(env, napi_get_element(holder, 0, &mut total))?;
        let result = self.function(3)?;
        let out = if type_of(env, result)? == FUNCTION {
            let this = undefined(env)?;
            let mut out = null_mut();
            call!(env, napi_call_function(this, result, 1, &total, &mut out))?;
            out
        } else {
            total
        };
        put_value(env, Sink::Result(cx), out)?;
        Ok(())
    }
}

unsafe extern "C" fn js_aggregate_step(cx: *mut c::qsql_context, argc: c_int, argv: *mut *mut c::qsql_value) {
    let a = &*(c::qsql_user_data(cx) as *const JsAggregate);
    call_js(cx, a.env, a.thread, &a.alive, &a.name, " (step)", || a.fold(cx, 1, argc, argv));
}

unsafe extern "C" fn js_aggregate_inverse(cx: *mut c::qsql_context, argc: c_int, argv: *mut *mut c::qsql_value) {
    let a = &*(c::qsql_user_data(cx) as *const JsAggregate);
    call_js(cx, a.env, a.thread, &a.alive, &a.name, " (inverse)", || a.fold(cx, 2, argc, argv));
}

unsafe extern "C" fn js_aggregate_value(cx: *mut c::qsql_context) {
    let a = &*(c::qsql_user_data(cx) as *const JsAggregate);
    call_js(cx, a.env, a.thread, &a.alive, &a.name, " (result)", || {
        a.result(cx)?;
        if let Some(group) = (c::qsql_aggregate_context(cx, 0) as *mut JsGroup).as_mut() {
            group.window = true;
        }
        Ok(())
    });
}

unsafe extern "C" fn js_aggregate_final(cx: *mut c::qsql_context) {
    let a = &*(c::qsql_user_data(cx) as *const JsAggregate);
    call_js(cx, a.env, a.thread, &a.alive, &a.name, " (result)", || {
        let window = (c::qsql_aggregate_context(cx, 0) as *const JsGroup).as_ref().is_some_and(|g| g.window);
        let out = if window { Ok(()) } else { a.result(cx) };
        // the group is over: its total goes
        if let Some(group) = (c::qsql_aggregate_context(cx, 0) as *mut JsGroup).as_mut() {
            if !group.total.is_null() {
                (api().napi_delete_reference)(a.env, group.total);
                group.total = null_mut();
            }
        }
        out
    });
}

unsafe extern "C" fn js_aggregate_drop(data: *mut c_void) {
    let a = Box::from_raw(data as *mut JsAggregate);
    // the reference can only be let go of where it was made, while that is there
    if a.alive.load(Ordering::Acquire) && std::thread::current().id() == a.thread {
        (api().napi_delete_reference)(a.env, a.fns);
    }
}

/// aggregate(db, name, nargs, [start, step, inverse or null, result or null], flags): give SQL
/// a JavaScript aggregate (nargs -1: any number); with `inverse` also a window function.
fn aggregate(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    let name = get_string(env, args[1], "the aggregate name")?;
    let cname = c_text(name.clone(), "the aggregate name")?;
    let nargs = get_f64(env, args[2], "the number of arguments")? as c_int;
    let mut inverse = null_mut();
    call!(env, napi_get_element(args[3], 2, &mut inverse))?;
    let window = type_of(env, inverse)? == FUNCTION;
    let mut r = null_mut();
    call!(env, napi_create_reference(args[3], 1, &mut r))?;
    let data = env_data(env)?;
    let a = Box::new(JsAggregate { env, fns: r, thread: std::thread::current().id(), alive: data.alive.clone(), name, flags: get_u32(env, args[4])? });
    let (value, inverse): (Option<c::qsql_final>, Option<c::qsql_function>) = if window { (Some(js_aggregate_value), Some(js_aggregate_inverse)) } else { (None, None) };
    let rc = unsafe { c::qsql_create_aggregate(db, cname.as_ptr(), nargs, Some(js_aggregate_step), Some(js_aggregate_final), value, inverse, Box::into_raw(a) as *mut c_void, Some(js_aggregate_drop)) };
    if rc != c::QSQL_OK {
        return Err(db_fault(db, rc));
    }
    undefined(env)
}

/// registerHttpEmbedder(db, name, dim, url, {model, apiKey, headerNames, headerValues, ca,
/// timeout, queryTimeout}): times in seconds.
fn register_http_embedder(env: napi_env, args: &[napi_value]) -> R<napi_value> {
    let db = db_of(env, args[0])?;
    let name = c_text(get_string(env, args[1], "the model name")?, "the model name")?;
    let dim = get_f64(env, args[2], "the dimension")?;
    let url = c_text(get_string(env, args[3], "the URL")?, "the URL")?;
    let o = args[4];
    let text = |key: &CStr| -> R<Option<CString>> {
        match prop(env, o, key)? {
            Some(v) => Ok(Some(c_text(get_string(env, v, key.to_str().unwrap_or(""))?, "an option")?)),
            None => Ok(None),
        }
    };
    let strings = |key: &CStr| -> R<Vec<CString>> {
        let Some(list) = prop(env, o, key)? else { return Ok(Vec::new()) };
        let mut n = 0u32;
        call!(env, napi_get_array_length(list, &mut n))?;
        (0..n)
            .map(|i| {
                let mut v = null_mut();
                call!(env, napi_get_element(list, i, &mut v))?;
                c_text(get_string(env, v, "a header")?, "a header")
            })
            .collect()
    };
    let (model, api_key, ca) = (text(c"model")?, text(c"apiKey")?, text(c"ca")?);
    let (names, values) = (strings(c"headerNames")?, strings(c"headerValues")?);
    if names.len() != values.len() {
        return Err(Fault::Type("headerNames and headerValues differ in length".into()));
    }
    let names: Vec<*const c_char> = names.iter().map(|s| s.as_ptr()).collect();
    let values: Vec<*const c_char> = values.iter().map(|s| s.as_ptr()).collect();
    let mut options = std::mem::MaybeUninit::<c::qsql_http_options>::uninit();
    let mut options = unsafe {
        c::qsql_http_options_init(options.as_mut_ptr());
        options.assume_init()
    };
    let p = |s: &Option<CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    options.model = p(&model);
    options.api_key = p(&api_key);
    options.ca = p(&ca);
    options.header_names = names.as_ptr();
    options.header_values = values.as_ptr();
    options.header_count = names.len();
    if let Some(t) = prop(env, o, c"timeout")? {
        options.timeout = get_f64(env, t, "timeout")?;
    }
    if let Some(t) = prop(env, o, c"queryTimeout")? {
        options.query_timeout = get_f64(env, t, "queryTimeout")?;
    }
    let rc = unsafe { c::qsql_register_http_embedder(db, name.as_ptr(), dim as c_int, url.as_ptr(), &options) };
    if rc != c::QSQL_OK {
        return Err(db_fault(db, rc));
    }
    undefined(env)
}

// ---- registration ----

macro_rules! functions {
    ($($js:literal => $f:ident),* $(,)?) => {
        pub(super) fn define(env: napi_env, exports: napi_value) -> R<()> {
            $(
                unsafe extern "C" fn $f(env: napi_env, info: napi_callback_info) -> napi_value {
                    entry(env, info, super::$f)
                }
            )*
            $(
                let mut v = null_mut();
                call!(env, napi_create_function(concat!($js, "\0").as_ptr() as *const c_char, NAPI_AUTO_LENGTH, $f, null_mut(), &mut v))?;
                call!(env, napi_set_named_property(exports, concat!($js, "\0").as_ptr() as *const c_char, v))?;
            )*
            Ok(())
        }
    };
}

mod exported {
    use super::*;
    functions! {
        "init" => init,
        "version" => version,
        "liveObjects" => live_objects,
        "open" => open,
        "close" => close,
        "exec" => exec,
        "begin" => begin,
        "commit" => commit,
        "rollback" => rollback,
        "commitOrRollback" => commit_or_rollback,
        "interrupt" => interrupt,
        "function" => function,
        "aggregate" => aggregate,
        "inTransaction" => in_transaction,
        "prepare" => prepare,
        "finalize" => finalize,
        "run" => run,
        "runAsync" => run_async,
        "bind" => bind,
        "step" => step,
        "reset" => reset,
        "info" => info,
        "registerHttpEmbedder" => register_http_embedder,
    }
}

/// The references an environment keeps: JSON.parse, JSON.stringify, JSON, Object.prototype.
fn setup(env: napi_env, exports: napi_value) -> R<napi_value> {
    let mut global = null_mut();
    call!(env, napi_get_global(&mut global))?;
    let get = |obj: napi_value, name: &CStr| -> R<napi_value> {
        let mut v = null_mut();
        call!(env, napi_get_named_property(obj, name.as_ptr(), &mut v))?;
        Ok(v)
    };
    let keep = |v: napi_value| -> R<napi_ref> {
        let mut r = null_mut();
        call!(env, napi_create_reference(v, 1, &mut r))?;
        Ok(r)
    };
    let json = get(global, c"JSON")?;
    let data = EnvData {
        json_parse: keep(get(json, c"parse")?)?,
        json_stringify: keep(get(json, c"stringify")?)?,
        json: keep(json)?,
        object_prototype: keep(get(get(global, c"Object")?, c"prototype")?)?,
        error_class: Cell::new(null_mut()),
        thrown: Cell::new(null_mut()),
        alive: Arc::new(AtomicBool::new(true)),
    };
    call!(env, napi_set_instance_data(Box::into_raw(Box::new(data)) as *mut c_void, Some(drop_env_data), null_mut()))?;
    exported::define(env, exports)?;
    Ok(exports)
}

/// What Node calls once per environment that loads the addon.
///
/// # Safety
/// Called by Node with a valid environment and exports object.
#[no_mangle]
pub unsafe extern "C" fn napi_register_module_v1(env: napi_env, exports: napi_value) -> napi_value {
    if napi::load().is_err() {
        // nothing can be thrown without Node-API: Node reports that the module did not register
        return null_mut();
    }
    match catch_unwind(AssertUnwindSafe(|| setup(env, exports))) {
        Ok(Ok(v)) => v,
        Ok(Err(fault)) => {
            throw(env, fault);
            null_mut()
        }
        Err(p) => {
            throw(env, Fault::Internal(panic_text(p)));
            null_mut()
        }
    }
}

/// The Node-API version the addon is written against (8: Node 12.22, 14.17, 16 and later).
#[no_mangle]
pub extern "C" fn node_api_module_get_api_version_v1() -> i32 {
    8
}
