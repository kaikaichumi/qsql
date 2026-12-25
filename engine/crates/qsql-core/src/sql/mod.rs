//! The SQL surface. E6 gave the engine's retrieval contract a SQL shape; E7 adds ordinary
//! tables in the same file and the same transactions, and lets a retrieval join them; E8 lets
//! a table be searched itself, through a retrieval index the engine derives from its rows.
//!
//! ```text
//! -- tables
//! CREATE TABLE [IF NOT EXISTS] t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL DEFAULT 0,
//!                                 tags JSON, emb VECTOR(4), UNIQUE (name), PRIMARY KEY (a, b))
//! CREATE [UNIQUE] INDEX [IF NOT EXISTS] ix ON t (a, b) | DROP INDEX [IF EXISTS] ix
//! ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'x' | DROP TABLE [IF EXISTS] t
//! INSERT INTO t [(a, b)] VALUES (1, 'x'), (2, $1) | INSERT INTO t SELECT ...
//!     [ON CONFLICT DO NOTHING | ON CONFLICT (a) DO UPDATE SET b = excluded.b [WHERE ...]]
//!     [RETURNING ...]            -- also INSERT OR REPLACE / INSERT OR IGNORE
//! UPDATE t SET a = a + 1 [WHERE ...] [RETURNING ...] | DELETE FROM t [WHERE ...] [RETURNING ...]
//! [WITH c AS (SELECT ...)] SELECT [DISTINCT] ... FROM a [JOIN b ON ...] [LEFT JOIN c ON ...]
//!     [WHERE ...] [GROUP BY ...] [HAVING ...] [UNION [ALL] | EXCEPT | INTERSECT SELECT ...]
//!     [ORDER BY ... [DESC] [NULLS FIRST|LAST]] [LIMIT n | FETCH FIRST n ROWS ONLY] [OFFSET m]
//! BEGIN | COMMIT | ROLLBACK | CHECKPOINT | VACUUM
//!
//! -- retrieval indexes over tables: every row is a document the engine chunks, analyzes and
//! -- (with a model) embeds in the transaction that writes the row
//! CREATE RETRIEVAL INDEX [IF NOT EXISTS] ix ON t (title, body)        -- TEXT columns
//!     [CHUNK 400 [OVERLAP 50]]              -- characters; default: the row is one chunk
//!     [VECTOR emb [MODEL 'm']               -- the row brings its vector (NULL: not yet)
//!      | EMBED WITH 'm' [DIMENSION n] [ASYNC]]   -- a registered model, in the commit or after it
//!     [FILTER (dept, year)] [TENANT org] [ACL groups] [ANALYZER 'zh_tw']
//! DROP RETRIEVAL INDEX [IF EXISTS] ix | REFRESH RETRIEVAL INDEX ix    -- failed chunks try again
//! SELECT id, title, score, text FROM retrieve(ix, text => '颱風假')
//!   WHERE dept = 'hr' AND price < 100 AS PRINCIPAL 'user' LIMIT 5
//! SELECT r.id FROM retrieve(ix, vector => $1, model => 'm') r JOIN authors a ON a.id = r.author WHERE a.country = 'TW'
//! WHY NOT ROW (42) [CHUNK 0] <select from retrieve(ix, ...)>          -- by the row's primary key
//! SET FUSION PROFILE '{...}' ON ix
//! SELECT retrieval_indexes() | embeddings('ix') | embed_pending() | scan('lexical', 'ix')
//!      | chunk_text('chunk id', 'ix') | fusion_profile('ix')
//!
//! -- documents and retrieval
//! PUT DOCUMENT 'd1' VERSION 2 TENANT 't' [ACL ('g1', 'g2')] [ATTRS (year => 2024, source => 'x')]
//!     CHUNKS ((0, '文字', $1), (1, '更多', [0.1, 0.2, ...]))
//! DELETE DOCUMENT 'd1' | GRANT 'g' ON DOCUMENT 'd1' | REVOKE 'g' ON DOCUMENT 'd1'
//! SET MEMBERSHIP 'user' GROUPS ('g1', 'g2') | SET FUSION PROFILE '{...}' | SET FUSION PROFILE NONE
//! SELECT r.rank, r.chunk_id, r.score, d.title
//!   FROM retrieve(mode => 'hybrid', text => '颱風', vector => $1, fusion => linear(0.5), window => 50) AS r
//!   JOIN docs d ON d.id = r.doc_id            -- decides eligibility before the top k
//!   WHERE r.year >= 2020 AND d.category = 'news'
//!   AS PRINCIPAL 'user'
//!   FETCH [APPROX [(0.95)]] FIRST 10 ROWS ONLY
//! EXPLAIN <select>                       -- how it was answered
//! WHY NOT 'chunk_id' <select>            -- the first stage that excludes the chunk
//! SELECT status() | tables() | chunk_text('id') | scan('lexical') | acl_pairs() | analyzers()
//!      | analyze('zh_tw', '文字') | fusion_profile() | check()
//! ```
//!
//! Contracts the dialect enforces. A retrieval without `FETCH APPROX` is exact. In a block
//! with `retrieve(...)`, `WHERE`, inner joins and the principal decide which chunks are
//! eligible before the top k is taken, so k rows come back whenever k eligible chunks exist;
//! a condition that cannot be applied before the top k is an error, never a silent filter
//! afterwards (a LEFT JOIN only decorates the k results). Types are strict: a value of the
//! wrong type is an error on write and in comparisons. A statement that fails changes
//! nothing; inside `BEGIN ... COMMIT` the transaction's own statements see its changes and
//! nobody else does; outside, each writing statement commits by itself. Parameters `$1`,
//! `$2`, ... take any value. Several statements may follow each other separated by `;`.
//!
//! A retrieval over a table's index returns the retrieval's own columns (rank, chunk_id,
//! doc_id, version, score, details, text, tenant, ordinal, pending) and the table's columns;
//! a table column with one of those names is written `table.column`, and `*` is the table's
//! row plus the score. Every condition on the table's columns restricts the candidates before
//! the top k: FILTER columns and the tenant column as a column filter, any other column by
//! reading the table once, an inner join through a column by the joined values. The index
//! always reflects the committed rows: a row is found by its text from the commit that wrote
//! it, by its vector from then too (a column, or a model in the commit) or as soon as an
//! asynchronous model has embedded it; until then `pending` is true and the dense channel
//! does not see it. A text alone is embedded by the index's model when that model is
//! registered in this process; a vector of one's own for an index with a declared model must
//! say `model => '...'`, because vectors of different models are never compared.

mod date;
mod eval;
mod exec;
mod json;
mod parse;
mod printf;
mod schema;
mod user;
mod window;
mod write;
mod zone;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::model::{AttrValue, ChunkInput, DocumentInput};
use crate::db::Core as Database;
use crate::state::State;
use crate::table::{Overlay, View};
use crate::Plan;
use exec::Ctx;
use parse::{Expr, STORED_SETTINGS};

pub(crate) use exec::KeptPlan;
pub(crate) use parse::{Action, OnFail, Stmt};
pub(crate) use schema::Compiled;
pub use user::{Accumulator, Aggregate, AggregateFn, CollationFn};

pub use crate::value::Value;

/// One statement's result.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// (Apart from the result: the plan of a `retrieve()` is some 400 bytes, and every
    /// statement hands its result on, also the one that writes a row and says how many.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Box<Plan>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eligible: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_recall: Option<f64>,
    /// Set when a `retrieve()` was answered by less than its default: a query by text over
    /// an index with a model, no mode given, whose text the model failed to embed (down,
    /// rate-limited, rejecting it) is answered from the text alone, and this says why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// For a statement that changes rows: how many it inserted, changed or deleted.
    #[serde(skip)]
    pub changes: Option<u64>,
    /// For an INSERT: the row number of the last row it wrote.
    #[serde(skip)]
    pub last_rowid: Option<i64>,
    /// How each column was declared, where it is a table's column: only for a session that
    /// asks for it (`Session::set_decltypes`).
    #[serde(skip)]
    pub decltypes: Option<Vec<Option<String>>>,
}

/// A function a program gives to SQL.
pub type ScalarFn = Arc<dyn Fn(&[Value]) -> Result<Value> + Send + Sync>;

/// The parameters of a text of SQL.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parameters {
    /// The names of `:name`, `@name` and `$name` in the order of their places, "" for a
    /// place without one.
    pub names: Vec<String>,
    pub count: usize,
}

/// What parameters a text of SQL takes: the places `?`, `?2`, `$1` and the names.
pub fn parameters(text: &str) -> Result<Parameters> {
    let (count, names) = parse::parameters(text)?;
    Ok(Parameters { names: if names.is_empty() { vec![String::new(); count] } else { names }, count })
}

/// What holds for the statements of one connection.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Settings {
    /// The references between tables are kept whole (`PRAGMA foreign_keys`).
    pub foreign_keys: bool,
    /// A trigger may set itself off.
    pub recursive_triggers: bool,
    /// Every reference is looked at when the transaction ends (until then).
    pub defer_foreign_keys: bool,
    /// Nothing is written.
    pub query_only: bool,
    /// Say how the columns of a result were declared (`Rows::decltypes`).
    pub decltypes: bool,
}

impl Settings {
    fn bits(self) -> u8 {
        [self.foreign_keys, self.recursive_triggers, self.defer_foreign_keys, self.query_only, self.decltypes].iter().enumerate().map(|(i, b)| (*b as u8) << i).sum()
    }

    fn of(bits: u8) -> Settings {
        let b = |i: u8| bits & (1 << i) != 0;
        Settings { foreign_keys: b(0), recursive_triggers: b(1), defer_foreign_keys: b(2), query_only: b(3), decltypes: b(4) }
    }
}

/// One connection to a database as SQL sees it: its settings (`PRAGMA foreign_keys`) and what
/// its statements did last (`changes()`, `last_insert_rowid()`). A host that gives every
/// connection a session of its own runs its statements with `Database::sql_in`.
pub struct Session {
    settings: AtomicU8,
    /// Rows changed by the last statement and by all, and the last row number given.
    counts: Mutex<(i64, i64, i64)>,
    watch: Arc<Watch>,
}

/// What a program asks while a statement runs: whether to go on (true).
pub type Watcher = Arc<dyn Fn() -> bool + Send + Sync>;

/// How the statements of a session are stopped while they run.
#[derive(Default)]
struct Watch {
    /// How often it was asked for: a statement that began before the last time ends.
    stops: AtomicU64,
    /// The number of rows read between two calls, and what is called.
    ask: Mutex<Option<(u32, Watcher)>>,
}

impl Session {
    /// A session that keeps the references between tables whole, or (as SQLite does until it
    /// is told to) not.
    pub fn new(foreign_keys: bool) -> Session {
        Session { settings: AtomicU8::new(Settings { foreign_keys, ..Settings::default() }.bits()), counts: Mutex::new((0, 0, 0)), watch: Arc::default() }
    }

    /// Stop the statements of this session that run now, on whatever threads: each ends with
    /// `Error::Interrupted`, and what it wrote is taken back. One that begins later runs.
    pub fn interrupt(&self) {
        self.watch.stops.fetch_add(1, Ordering::Relaxed);
    }

    /// While a statement runs, call `f` about every `rows` rows it reads; when that says
    /// false, the statement is stopped as by `interrupt`.
    pub fn watch(&self, rows: u32, f: Option<Watcher>) {
        *self.watch.ask.lock().unwrap() = f.map(|f| (rows.max(1), f));
    }

    /// Whether results say how their columns were declared (`Rows::decltypes`).
    pub fn set_decltypes(&self, on: bool) {
        let s = Settings::of(self.settings.load(Ordering::Relaxed));
        self.settings.store(Settings { decltypes: on, ..s }.bits(), Ordering::Relaxed);
    }

    pub fn changes(&self) -> i64 {
        self.counts.lock().unwrap().0
    }

    pub fn total_changes(&self) -> i64 {
        self.counts.lock().unwrap().1
    }

    pub fn last_insert_rowid(&self) -> i64 {
        self.counts.lock().unwrap().2
    }
}

thread_local! {
    /// The settings of the session whose statement runs on this thread.
    static SETTINGS: Cell<Settings> = const { Cell::new(Settings { foreign_keys: true, recursive_triggers: false, defer_foreign_keys: false, query_only: false, decltypes: false }) };
    /// What RAISE said should become of the statement, on the way up.
    static RAISED: Cell<Option<OnFail>> = const { Cell::new(None) };
    /// The counters of statements run without a session, for each database this thread has
    /// used lately.
    static KEPT: RefCell<Vec<(u64, (i64, i64, i64))>> = const { RefCell::new(Vec::new()) };
    /// Rows until the watch is looked at again; the watch, how often it had stopped
    /// statements when this one began, and rows until its program is asked.
    static ROWS: Cell<u32> = const { Cell::new(0) };
    static WATCHED: RefCell<Option<(Arc<Watch>, u64, u32)>> = const { RefCell::new(None) };
    /// The database of which a statement waits for a program's function on this thread.
    static INSIDE: Cell<u64> = const { Cell::new(0) };
}

/// So many rows are read between two looks at the watch.
const LOOK: u32 = 256;

/// One row more was read: whether the statement is to go on.
#[inline]
pub(crate) fn row_read() -> Result<()> {
    ROWS.with(|r| match r.get() {
        0 => look(),
        n => {
            r.set(n - 1);
            Ok(())
        }
    })
}

#[cold]
fn look() -> Result<()> {
    ROWS.with(|r| r.set(LOOK - 1));
    let asked = WATCHED.with(|w| {
        let mut w = w.borrow_mut();
        let Some((watch, stops, left)) = &mut *w else { return Ok(None) };
        if watch.stops.load(Ordering::Relaxed) != *stops {
            return Err(Error::Interrupted);
        }
        let ask = watch.ask.lock().unwrap().clone();
        let Some((every, f)) = ask else { return Ok(None) };
        if *left > LOOK {
            *left -= LOOK;
            return Ok(None);
        }
        *left = every;
        Ok(Some(f))
    })?;
    match asked {
        // (called without holding anything here: it may look at the session)
        Some(f) if !f() => Err(Error::Interrupted),
        _ => Ok(()),
    }
}

/// Run a program's function from inside a statement of a database. It may use any other
/// database, not this one: the statement holds it.
pub(crate) fn inside<T>(db: &Database, f: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            INSIDE.with(|i| i.set(self.0));
        }
    }
    let _restore = Restore(INSIDE.with(|i| i.replace(db.id)));
    f()
}

/// Refuse what would wait for the statement that waits for it.
pub(crate) fn not_inside(db: &Database) -> Result<()> {
    if INSIDE.with(Cell::get) == db.id {
        return Err(Error::Invalid("sql: a function that a statement calls cannot use the database the statement runs on".into()));
    }
    Ok(())
}

pub(crate) fn settings() -> Settings {
    SETTINGS.with(Cell::get)
}

fn set_settings(s: Settings) {
    SETTINGS.with(|c| c.set(s));
}

/// While it lives, the statements of this thread are those of a session.
struct Within<'s> {
    session: &'s Session,
    /// The database, if its counters are kept for the thread and not in the session.
    kept: Option<u64>,
    /// The settings and the counters of the session around it, and its watch.
    before: (Settings, (i64, i64, i64), Option<(Arc<Watch>, u64, u32)>),
    /// The settings of its session when it began.
    began: u8,
}

impl<'s> Within<'s> {
    fn new(session: &'s Session, kept: Option<u64>) -> Self {
        let (settings_before, counts) = (settings(), eval::changes());
        crate::alloc::keep_blocks();
        let began = session.settings.load(Ordering::Relaxed);
        set_settings(Settings::of(began));
        eval::set_changes(match kept {
            Some(id) => KEPT.with(|k| k.borrow().iter().find(|(i, _)| *i == id).map_or((0, 0, 0), |(_, c)| *c)),
            None => *session.counts.lock().unwrap(),
        });
        let stops = session.watch.stops.load(Ordering::Relaxed);
        let every = session.watch.ask.lock().unwrap().as_ref().map_or(0, |(n, _)| *n);
        let watch = WATCHED.with(|w| w.borrow_mut().replace((session.watch.clone(), stops, every)));
        ROWS.with(|r| r.set(every.min(LOOK)));
        Within { session, kept, before: (settings_before, counts, watch), began }
    }
}

impl Drop for Within<'_> {
    fn drop(&mut self) {
        let now = settings().bits();
        // (a PRAGMA of this text, not one that another thread's statement ran meanwhile)
        if self.began != now {
            self.session.settings.store(now, Ordering::Relaxed);
        }
        let counts = eval::changes();
        match self.kept {
            Some(id) => KEPT.with(|k| {
                let mut k = k.borrow_mut();
                match k.iter_mut().find(|(i, _)| *i == id) {
                    Some((_, c)) => *c = counts,
                    None if counts == (0, 0, 0) => {}
                    None => {
                        if k.len() >= 64 {
                            k.remove(0);
                        }
                        k.push((id, counts));
                    }
                }
            }),
            None => *self.session.counts.lock().unwrap() = counts,
        }
        set_settings(self.before.0);
        eval::set_changes(self.before.1);
        WATCHED.with(|w| *w.borrow_mut() = self.before.2.take());
    }
}

/// `RAISE(...)`: the error that carries it up to the statement that set the trigger off.
fn raise(kind: OnFail, message: String) -> Error {
    RAISED.with(|r| r.set(Some(kind)));
    Error::Constraint(message)
}

/// What the last RAISE said, once.
fn raised() -> Option<OnFail> {
    RAISED.with(Cell::take)
}

/// The text of a number or of any other value that has one.
pub(crate) fn plain_text(v: &Value) -> String {
    eval::plain_text(v).map_or_else(String::new, |t| t.into_owned())
}

/// The references of the open transaction that are looked at when it ends.
pub(crate) fn check_owed(st: &State, ov: &Overlay) -> Result<()> {
    write::check(View { base: &st.tables, overlay: Some(ov) }, &ov.owed)
}

impl Rows {
    fn one(columns: &[&str], row: Vec<Value>) -> Rows {
        Rows { columns: columns.iter().map(|c| c.to_string()).collect(), rows: vec![row], ..Rows::default() }
    }

    fn ok() -> Rows {
        Rows::one(&["ok"], vec![Value::Int(1)])
    }
}

/// Statements already parsed, by their text, and the plans of queries: an application sends
/// the same few texts with different parameters.
#[derive(Default)]
pub(crate) struct Parsed(Mutex<HashMap<String, Arc<Vec<(Stmt, KeptPlan)>>>>);

impl Parsed {
    const TEXTS: usize = 512;
    const LONGEST: usize = 4096;

    fn get(&self, text: &str) -> Result<Arc<Vec<(Stmt, KeptPlan)>>> {
        if let Some(s) = self.0.lock().unwrap().get(text) {
            return Ok(s.clone());
        }
        let parsed = Arc::new(parse::parse(text)?.0.into_iter().map(|s| (s, KeptPlan::default())).collect::<Vec<_>>());
        if text.len() <= Self::LONGEST {
            let mut cache = self.0.lock().unwrap();
            if cache.len() >= Self::TEXTS {
                cache.clear();
            }
            cache.insert(text.to_string(), parsed.clone());
        }
        Ok(parsed)
    }
}

fn execute(db: &Database, s: &(Stmt, KeptPlan), params: &[Value], own: bool) -> Result<Rows> {
    let statement = user::Statement::begin();
    statement.end(execute_one(db, s, params, own))
}

fn execute_one(db: &Database, (stmt, kept): &(Stmt, KeptPlan), params: &[Value], own: bool) -> Result<Rows> {
    let ok = |_| Rows::ok();
    let read = |f: &dyn Fn(&Ctx) -> Result<Rows>| db.read_tables(own, |st, overlay| f(&Ctx::new(db, st, View { base: &st.tables, overlay }, params)));
    // a statement that may change what there is, and one that changes rows
    let define = |f: &dyn Fn(&State, &mut Overlay) -> Result<Rows>| db.autocommit(|| db.write_tables(true, f));
    let change = |f: &dyn Fn(&State, &mut Overlay) -> Result<Rows>| db.autocommit(|| db.write_tables(false, f));
    // (it holds for one transaction)
    let transaction_over = || set_settings(Settings { defer_foreign_keys: false, ..settings() });
    if settings().query_only && stmt.writes() && !matches!(stmt, Stmt::Begin | Stmt::Commit | Stmt::Rollback | Stmt::Savepoint(_) | Stmt::Release(_) | Stmt::RollbackTo(_)) {
        return Err(Error::Invalid("attempt to write a readonly database (PRAGMA query_only is on)".into()));
    }
    user::refuse_declared(db, stmt)?;
    match stmt {
        Stmt::Begin => db.begin().map(ok),
        Stmt::Commit => {
            let csn = db.commit()?;
            transaction_over();
            Ok(Rows::one(&["csn"], vec![Value::Int(csn as i64)]))
        }
        Stmt::Rollback => {
            db.rollback()?;
            transaction_over();
            Ok(Rows::ok())
        }
        Stmt::Savepoint(name) => db.savepoint(name).map(ok),
        Stmt::Release(name) => {
            if db.release(name)? {
                transaction_over();
            }
            Ok(Rows::ok())
        }
        Stmt::RollbackTo(name) => db.rollback_to(name).map(ok),
        Stmt::Nothing => Ok(Rows::ok()),
        Stmt::Pragma(name, value) => match (schema::Pragma::by_name(name), value) {
            (Some(list), value) => read(&|cx| schema::list(cx, list, value.as_ref())),
            (None, Some(v)) if STORED_SETTINGS.contains(&name.as_str()) => define(&|_, ov| schema::store_setting(ov, name, v)),
            (None, None) if STORED_SETTINGS.contains(&name.as_str()) => read(&|cx| Ok(schema::stored_setting(cx, name))),
            (None, value) => schema::pragma(db, name, value.as_ref()),
        },
        Stmt::Checkpoint => db.checkpoint().map(ok),
        Stmt::Vacuum => Ok(Rows::one(&["freed_bytes"], vec![Value::Int(db.vacuum()? as i64)])),
        Stmt::Put { doc_id, version, tenant, acl, attrs, chunks } => {
            let vector = |e: &Expr| -> Result<Vec<f32>> {
                match e {
                    Expr::Lit(Value::Vector(v)) => Ok(v.clone()),
                    Expr::Param(n) => match params.get(*n) {
                        Some(Value::Vector(v)) => Ok(v.clone()),
                        Some(other) => Err(Error::Invalid(format!("sql: parameter ${} must be a vector, got {}", n + 1, other.type_name()))),
                        None => Err(Error::Invalid(format!("sql: parameter ${} is not bound ({} given)", n + 1, params.len()))),
                    },
                    _ => Err(Error::Invalid("sql: expected a vector".into())),
                }
            };
            let doc = DocumentInput {
                doc_id: doc_id.clone(),
                version: *version,
                tenant: tenant.clone(),
                acl: acl.clone(),
                attrs: attrs
                    .iter()
                    .map(|(n, v)| match v {
                        Value::Int(i) => Ok((n.clone(), AttrValue::Int(*i))),
                        Value::Text(t) => Ok((n.clone(), AttrValue::Text(t.clone()))),
                        other => Err(Error::Invalid(format!("sql: attribute {n} must be an integer or a string, got {}", other.type_name()))),
                    })
                    .collect::<Result<_>>()?,
                chunks: chunks.iter().map(|(o, t, v)| Ok(ChunkInput { ordinal: *o, text: t.clone(), vector: vector(v)? })).collect::<Result<_>>()?,
            };
            db.autocommit(|| db.put_document(doc)).map(ok)
        }
        Stmt::DeleteDoc(d) => db.autocommit(|| db.delete_document(d)).map(ok),
        Stmt::Grant(d, g) => db.autocommit(|| db.grant(d, g)).map(ok),
        Stmt::Revoke(d, g) => db.autocommit(|| db.revoke(d, g)).map(ok),
        Stmt::Members(p, gs) => db.autocommit(|| db.set_membership(p, gs)).map(ok),
        Stmt::FusionProfile(j, None) => db.set_fusion_profile(j.as_deref()).map(ok),
        Stmt::FusionProfile(j, Some(index)) => {
            let space = db.read_tables(false, |st, _| exec::retrieval_named(st, index))?.id;
            db.set_profile(space, j.as_deref()).map(ok)
        }
        Stmt::CreateRetrieval(spec) => define(&|st, ov| exec::create_retrieval(db, st, ov, spec)),
        Stmt::DropRetrieval { name, if_exists } => define(&|_, ov| exec::drop_retrieval(ov, name, *if_exists)),
        Stmt::RefreshRetrieval(name) => {
            // every generation of the index
            let spaces: Vec<u32> = db.read_tables(false, |st, _| {
                exec::retrieval_named(st, name)?;
                Ok(st.tables.catalog.definitions(name.split('#').next().unwrap_or(name)).iter().map(|d| d.id).collect())
            })?;
            for space in spaces {
                db.retry_failed(space)?;
            }
            Ok(Rows::ok())
        }
        Stmt::AlterRetrieval(name, action) => {
            let out = db.autocommit(|| {
                if matches!(action, parse::AlterRetrieval::Switch { .. }) {
                    // the last few chunks waiting for their vectors get them here
                    db.catch_up(name)?;
                }
                db.write_tables(true, |st, ov| match action {
                    parse::AlterRetrieval::Rebuild(spec) => exec::rebuild_retrieval(db, st, ov, name, spec),
                    parse::AlterRetrieval::Switch { force } => exec::switch_generation(st, ov, name, false, *force),
                    parse::AlterRetrieval::Rollback => exec::switch_generation(st, ov, name, true, false),
                    parse::AlterRetrieval::DropGeneration(n) => exec::drop_generation(ov, name, *n),
                })
            })?;
            // a new generation is filled by the background thread
            db.wake();
            Ok(out)
        }
        Stmt::Query(q) => read(&|cx| exec::query(cx, q, kept)),
        Stmt::Explain(q) => read(&|cx| exec::explain(cx, q)),
        Stmt::ExplainWrite(s) => read(&|cx| write::explain(cx, s)),
        Stmt::WhyNot(chunk, q) => read(&|cx| exec::why_not(cx, chunk, q)),
        Stmt::WhyNotRow(key, ordinal, q) => read(&|cx| exec::why_not_row(cx, key, *ordinal, q)),
        Stmt::Call(name, args) => call(db, name, args, &read),
        Stmt::CreateTable(t) => define(&|st, ov| schema::create_table(db, st, ov, params, t)),
        Stmt::CreateIndex(i) => define(&|st, ov| schema::create_index(st, ov, i)),
        Stmt::CreateView(v) => define(&|_, ov| schema::create_view(ov, v)),
        Stmt::CreateTrigger(t) => define(&|_, ov| schema::create_trigger(ov, t)),
        Stmt::Drop { kind, name, if_exists, temp } => define(&|st, ov| schema::drop(db, st, ov, *kind, name, *if_exists, *temp)),
        Stmt::AlterTable(name, action, temp) => define(&|st, ov| schema::alter(db, st, ov, name, action, *temp)),
        Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) => change(&|st, ov| write::execute(db, st, ov, params, stmt, kept)),
    }
}

fn arg_text(args: &[Value], i: usize, what: &str) -> Result<String> {
    match args.get(i) {
        Some(Value::Text(s)) => Ok(s.clone()),
        _ => Err(Error::Invalid(format!("sql: {what} needs a string argument {}", i + 1))),
    }
}

fn call(db: &Database, name: &str, args: &[Value], read: &dyn Fn(&dyn Fn(&Ctx) -> Result<Rows>) -> Result<Rows>) -> Result<Rows> {
    match name {
        "status" => Ok(Rows::one(&["status"], vec![Value::json(serde_json::to_value(db.status()).unwrap_or_default())])),
        "tables" => read(&|cx| Ok(exec::tables(cx))),
        // with a second argument: in that retrieval index
        "chunk_text" if args.len() > 1 => {
            let (id, index) = (arg_text(args, 0, "chunk_text")?, arg_text(args, 1, "chunk_text")?);
            read(&|cx| {
                let space = exec::retrieval_named(cx.st(), &index)?.id;
                let text = match cx.st().space(space)?.slot_of(&id)? {
                    Some(s) => Value::Text(cx.st().texts(space)?.of(s)?),
                    None => Value::Null,
                };
                Ok(Rows::one(&["text"], vec![text]))
            })
        }
        "chunk_text" => Ok(Rows::one(&["text"], vec![db.chunk_text(&arg_text(args, 0, "chunk_text")?)?.map_or(Value::Null, Value::Text)])),
        "fusion_profile" if !args.is_empty() => {
            let index = arg_text(args, 0, "fusion_profile")?;
            read(&|cx| {
                let sp = cx.st().space(exec::retrieval_named(cx.st(), &index)?.id)?;
                Ok(Rows::one(&["profile"], vec![sp.profile.as_ref().map_or(Value::Null, |(j, _)| Value::Text(j.clone()))]))
            })
        }
        "fusion_profile" => Ok(Rows::one(&["profile"], vec![db.fusion_profile().map_or(Value::Null, Value::Text)])),
        "retrieval_indexes" => {
            let columns = ["name", "table", "documents", "chunks", "vectors", "model", "model_registered", "current", "pending", "failed", "last_error", "generation", "role", "rows_total", "rows_done", "eta_seconds", "model_calls", "model_chars"];
            let rows = db
                .retrieval_status()
                .into_iter()
                .map(|r| {
                    vec![
                        Value::Text(r.name),
                        Value::Text(r.table),
                        Value::Int(r.documents as i64),
                        Value::Int(r.chunks as i64),
                        Value::Text(r.vectors.to_string()),
                        r.model.map_or(Value::Null, Value::Text),
                        Value::Bool(r.model_registered),
                        Value::Int(r.current as i64),
                        Value::Int(r.pending as i64),
                        Value::Int(r.failed as i64),
                        r.last_error.map_or(Value::Null, Value::Text),
                        Value::Int(r.generation as i64),
                        Value::Text(r.role.to_string()),
                        Value::Int(r.rows_total as i64),
                        Value::Int(r.rows_done as i64),
                        r.eta_seconds.map_or(Value::Null, Value::Float),
                        Value::Int(r.model_calls as i64),
                        Value::Int(r.model_chars as i64),
                    ]
                })
                .collect();
            Ok(Rows { columns: columns.iter().map(|c| c.to_string()).collect(), rows, ..Rows::default() })
        }
        "embeddings" => {
            let index = arg_text(args, 0, "embeddings")?;
            read(&|cx| {
                let def = exec::retrieval_named(cx.st(), &index)?;
                let states = cx.st().space(def.id)?.embedding_states()?;
                let model = def.model.clone().map_or(Value::Null, Value::Text);
                Ok(Rows {
                    columns: ["chunk_id", "state", "model"].iter().map(|c| c.to_string()).collect(),
                    rows: states.into_iter().map(|(c, s)| vec![Value::Text(c), Value::Text(s.to_string()), model.clone()]).collect(),
                    ..Rows::default()
                })
            })
        }
        "embed_pending" => {
            let p = db.embed_pending()?;
            Ok(Rows::one(&["embedded", "failed", "waiting", "outage"], vec![Value::Int(p.embedded as i64), Value::Int(p.failed as i64), Value::Int(p.waiting as i64), Value::Bool(p.outage)]))
        }
        "scan" if args.len() > 1 => {
            let (channel, index) = (arg_text(args, 0, "scan")?, arg_text(args, 1, "scan")?);
            read(&|cx| {
                let sp = cx.st().space(exec::retrieval_named(cx.st(), &index)?.id)?;
                let rows = match channel.as_str() {
                    "base" => sp.base_rows()?,
                    "lexical" => sp.lexical_indexed()?,
                    "dense" => sp.dense_indexed()?,
                    _ => return Err(Error::Invalid(format!("unknown scan channel {channel:?}"))),
                };
                Ok(Rows {
                    columns: ["chunk_id", "doc_id", "version"].iter().map(|c| c.to_string()).collect(),
                    rows: rows.into_iter().map(|(c, d, v)| vec![Value::Text(c), Value::Text(d), Value::Int(v)]).collect(),
                    ..Rows::default()
                })
            })
        }
        "scan" => {
            let rows = db.scan(&arg_text(args, 0, "scan")?)?;
            Ok(Rows {
                columns: ["chunk_id", "doc_id", "version"].iter().map(|c| c.to_string()).collect(),
                rows: rows.into_iter().map(|(c, d, v)| vec![Value::Text(c), Value::Text(d), Value::Int(v)]).collect(),
                ..Rows::default()
            })
        }
        "acl_pairs" => Ok(Rows {
            columns: ["doc_id", "group"].iter().map(|c| c.to_string()).collect(),
            rows: db.acl_pairs()?.into_iter().map(|(d, g)| vec![Value::Text(d), Value::Text(g)]).collect(),
            ..Rows::default()
        }),
        "analyzers" => Ok(Rows { columns: vec!["analyzer".into()], rows: crate::ANALYZERS.iter().map(|a| vec![Value::Text(a.to_string())]).collect(), ..Rows::default() }),
        "analyze" => {
            let terms = crate::Analyzer::by_name(&arg_text(args, 0, "analyze")?)?.analyze(&arg_text(args, 1, "analyze")?);
            Ok(Rows { columns: vec!["term".into()], rows: terms.into_iter().map(|t| vec![Value::Text(t)]).collect(), ..Rows::default() })
        }
        "check" => db.check().map(|_| Rows::ok()),
        _ => Err(Error::Invalid(format!("sql: unknown function {name}()"))),
    }
}

/// Whether the text holds any statement that writes or touches the write transaction
/// (BEGIN, COMMIT, ROLLBACK, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, PUT, GRANT, REVOKE,
/// SET ...). A server uses it to keep other sessions' reads flowing while one session holds
/// the transaction.
pub fn writes(text: &str) -> Result<bool> {
    Ok(parse::parse(text)?.0.iter().any(Stmt::writes))
}

/// What a program gave to SQL under a name.
#[derive(Clone)]
pub(crate) enum Given {
    Scalar(ScalarFn),
    Aggregate(AggregateFn),
}

/// What was given under one name: for how many arguments (None: any), and what.
type Overloads = Vec<(Option<usize>, Given)>;

/// The functions programs gave to SQL: by their name, and for how many arguments (None: any),
/// a scalar function and an aggregate taking each other's place as in SQLite; and their
/// collations by name.
#[derive(Default)]
pub(crate) struct Functions {
    all: RwLock<HashMap<String, Overloads>>,
    collations: RwLock<HashMap<String, user::Registered>>,
    version: AtomicU64,
}

impl Functions {
    /// Another one whenever a function or a collation was given or taken back.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }
}

impl Database {
    /// Give SQL a function: `name(...)` with `nargs` arguments (None: any number) calls `f`
    /// from then on, also in place of a built-in function of that name. Without `f` it is
    /// taken back. The function is not part of the file: every program registers its own.
    pub fn create_function(&self, name: &str, nargs: Option<usize>, f: Option<ScalarFn>) -> Result<()> {
        self.give(name, nargs, f.map(Given::Scalar))
    }

    /// Give SQL an aggregate, as `create_function` gives a function: `name(...)` is an
    /// aggregate from then on, in GROUP BY and wherever a built-in one may stand, and over a
    /// window when it has `value` and `inverse` (`Aggregate::window`).
    pub fn create_aggregate(&self, name: &str, nargs: Option<usize>, f: Option<AggregateFn>) -> Result<()> {
        self.give(name, nargs, f.map(Given::Aggregate))
    }

    fn give(&self, name: &str, nargs: Option<usize>, f: Option<Given>) -> Result<()> {
        let mut all = self.functions.all.write().unwrap();
        let name = name.to_lowercase();
        let list = all.entry(name.clone()).or_default();
        list.retain(|(n, _)| *n != nargs);
        if let Some(f) = f {
            list.push((nargs, f));
        }
        if list.is_empty() {
            all.remove(&name);
        }
        self.functions.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Give SQL a collation: `COLLATE name` compares texts by `f` from then on, also in place
    /// of BINARY, NOCASE or RTRIM (and NOCASE in place of the one of the columns declared so,
    /// in queries), as in SQLite. Without `f` it is taken back. Like a function it is not part
    /// of the file, and a column or an index cannot be declared with it.
    pub fn create_collation(&self, name: &str, f: Option<CollationFn>) -> Result<()> {
        let mut all = self.functions.collations.write().unwrap();
        let name = name.to_ascii_lowercase();
        match f {
            Some(f) => all.insert(name, user::Registered::new(f)),
            None => all.remove(&name),
        };
        self.functions.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// What a program gave for a call with so many arguments.
    pub(crate) fn given_fn(&self, name: &str, nargs: usize) -> Option<Given> {
        let all = self.functions.all.read().unwrap();
        let list = all.get(name)?;
        let found = list.iter().find(|(n, _)| *n == Some(nargs)).or_else(|| list.iter().find(|(n, _)| n.is_none()));
        found.map(|(_, f)| f.clone())
    }

    /// Whether a program gave anything of this name, for any number of arguments.
    pub(crate) fn has_fn(&self, name: &str) -> bool {
        self.functions.all.read().unwrap().contains_key(name)
    }

    /// The function a program gave for a call with so many arguments.
    pub(crate) fn scalar_fn(&self, name: &str, nargs: usize) -> Option<ScalarFn> {
        match self.given_fn(name, nargs)? {
            Given::Scalar(f) => Some(f),
            Given::Aggregate(_) => None,
        }
    }

    /// The number of the collation a program registered under the name (in lower case).
    pub(crate) fn collation_slot(&self, name: &str) -> Option<u32> {
        let all = self.functions.collations.read().unwrap();
        if all.is_empty() {
            return None;
        }
        all.get(name).map(user::Registered::slot)
    }

    /// Run one or more SQL statements (see the module doc); `params` binds `$1`, `$2`, ...
    /// Each statement returns its own rows; execution stops at the first error. Inside a
    /// transaction the statements see its uncommitted table changes.
    pub fn sql(&self, text: &str, params: &[Value]) -> Result<Vec<Rows>> {
        self.statements(Within::new(&self.session, Some(self.id)), text, params, true)
    }

    /// The same for a connection with settings and counters of its own.
    pub fn sql_in(&self, session: &Session, text: &str, params: &[Value]) -> Result<Vec<Rows>> {
        self.statements(Within::new(session, None), text, params, true)
    }

    /// Run a text once for each of `rows`, its parameters: what as many calls of `sql_in`
    /// do, or of `sql` without a session, in a fraction of the time when it is one INSERT,
    /// UPDATE or DELETE inside a transaction. It ends at the first run that fails, and the
    /// runs before it stay done. Returns the rows that were changed.
    pub fn sql_many(&self, session: Option<&Session>, text: &str, rows: &[Vec<Value>]) -> Result<u64> {
        let _within = match session {
            Some(s) => Within::new(s, None),
            None => Within::new(&self.session, Some(self.id)),
        };
        not_inside(self)?;
        let stmts = self.parsed.get(text)?;
        let mut changed = 0;
        match &stmts[..] {
            [(stmt @ (Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)), kept)] if self.in_transaction() && !settings().query_only => {
                self.write_each(false, rows.iter(), |st, ov, params| {
                    row_read()?;
                    let statement = user::Statement::begin();
                    changed += statement.end(write::execute_counted(self, st, ov, params, stmt, kept))?.changes.unwrap_or(0);
                    Ok(())
                })?;
            }
            _ => {
                for params in rows {
                    for (i, s) in stmts.iter().enumerate() {
                        let out = execute(self, s, params, true)?;
                        if i + 1 == stmts.len() {
                            changed += out.changes.unwrap_or(0);
                        }
                    }
                }
            }
        }
        Ok(changed)
    }

    /// Run reading statements against the committed state only, whoever holds the write
    /// transaction: what a server runs for the sessions that do not own it.
    pub fn sql_committed(&self, text: &str, params: &[Value]) -> Result<Vec<Rows>> {
        self.statements(Within::new(&self.session, Some(self.id)), text, params, false)
    }

    /// The same with a session's settings and counters.
    pub fn sql_committed_in(&self, session: &Session, text: &str, params: &[Value]) -> Result<Vec<Rows>> {
        self.statements(Within::new(session, None), text, params, false)
    }

    /// Stop the statements that run now without a session of their own (`Session::interrupt`).
    pub fn interrupt(&self) {
        self.session.interrupt();
    }

    fn statements(&self, _within: Within, text: &str, params: &[Value], own: bool) -> Result<Vec<Rows>> {
        not_inside(self)?;
        let stmts = self.parsed.get(text)?;
        if !own && stmts.iter().any(|(s, _)| s.writes()) {
            return Err(Error::TransactionActive);
        }
        let mut out = Vec::with_capacity(stmts.len());
        for s in stmts.iter() {
            out.push(execute(self, s, params, own)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
