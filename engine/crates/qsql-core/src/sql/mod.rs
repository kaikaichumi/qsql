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

mod eval;
mod exec;
mod parse;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::model::{AttrValue, ChunkInput, DocumentInput};
use crate::table::View;
use crate::db::Core as Database;
use crate::Plan;
use exec::Ctx;
use parse::{Expr, Stmt};

pub use crate::value::Value;

/// One statement's result.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eligible: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_recall: Option<f64>,
    /// Set when a `retrieve()` was answered by less than its default: a query by text over
    /// an index with a model, no mode given, whose text the model failed to embed (down,
    /// rate-limited, rejecting it) is answered from the text alone, and this says why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

impl Rows {
    fn one(columns: &[&str], row: Vec<Value>) -> Rows {
        Rows { columns: columns.iter().map(|c| c.to_string()).collect(), rows: vec![row], ..Rows::default() }
    }

    fn ok() -> Rows {
        Rows::one(&["ok"], vec![Value::Int(1)])
    }
}

/// Statements already parsed, by their text: an application sends the same few texts with
/// different parameters.
#[derive(Default)]
pub(crate) struct Parsed(Mutex<HashMap<String, Arc<Vec<Stmt>>>>);

impl Parsed {
    const TEXTS: usize = 512;
    const LONGEST: usize = 4096;

    fn get(&self, text: &str) -> Result<Arc<Vec<Stmt>>> {
        if let Some(s) = self.0.lock().unwrap().get(text) {
            return Ok(s.clone());
        }
        let parsed = Arc::new(parse::parse(text)?);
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

fn execute(db: &Database, stmt: &Stmt, params: &[Value], own: bool) -> Result<Rows> {
    let ok = |_| Rows::ok();
    let read = |f: &dyn Fn(&Ctx) -> Result<Rows>| db.read_tables(own, |st, overlay| f(&Ctx::new(db, st, View { base: &st.tables, overlay }, params)));
    match stmt {
        Stmt::Begin => db.begin().map(ok),
        Stmt::Commit => Ok(Rows::one(&["csn"], vec![Value::Int(db.commit()? as i64)])),
        Stmt::Rollback => db.rollback().map(ok),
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
        Stmt::CreateRetrieval(spec) => db.autocommit(|| db.write_tables(|st, ov| exec::create_retrieval(db, st, ov, spec))),
        Stmt::DropRetrieval { name, if_exists } => db.autocommit(|| db.write_tables(|_, ov| exec::drop_retrieval(ov, name, *if_exists))),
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
                db.write_tables(|st, ov| match action {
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
        Stmt::Query(q) => read(&|cx| exec::query(cx, q)),
        Stmt::Explain(q) => read(&|cx| exec::explain(cx, q)),
        Stmt::WhyNot(chunk, q) => read(&|cx| exec::why_not(cx, chunk, q)),
        Stmt::WhyNotRow(key, ordinal, q) => read(&|cx| exec::why_not_row(cx, key, *ordinal, q)),
        Stmt::Call(name, args) => call(db, name, args, &read),
        Stmt::CreateTable { name, if_not_exists, columns, pk, uniques } => db.autocommit(|| db.write_tables(|_, ov| exec::create_table(ov, name, *if_not_exists, columns, pk, uniques))),
        Stmt::DropTable { name, if_exists } => db.autocommit(|| db.write_tables(|_, ov| exec::drop_table(ov, name, *if_exists))),
        Stmt::CreateIndex { name, table, columns, unique, if_not_exists } => db.autocommit(|| db.write_tables(|st, ov| exec::create_index(st, ov, name, table, columns, *unique, *if_not_exists))),
        Stmt::DropIndex { name, if_exists } => db.autocommit(|| db.write_tables(|_, ov| exec::drop_index(ov, name, *if_exists))),
        Stmt::AddColumn { table, column } => db.autocommit(|| db.write_tables(|st, ov| exec::add_column(st, ov, table, column))),
        Stmt::Insert { table, columns, source, on_conflict, returning } => db.autocommit(|| db.write_tables(|st, ov| exec::insert(db, st, ov, params, table, columns.as_ref(), source, on_conflict.as_ref(), returning))),
        Stmt::Update { table, alias, sets, filter, returning } => db.autocommit(|| db.write_tables(|st, ov| exec::update(db, st, ov, params, table, alias.as_ref(), sets, filter.as_ref(), returning))),
        Stmt::Delete { table, alias, filter, returning } => db.autocommit(|| db.write_tables(|st, ov| exec::delete(db, st, ov, params, table, alias.as_ref(), filter.as_ref(), returning))),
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
        "status" => Ok(Rows::one(&["status"], vec![Value::Json(serde_json::to_value(db.status()).unwrap_or_default())])),
        "tables" => read(&|cx| Ok(exec::tables(cx))),
        // with a second argument: in that retrieval index
        "chunk_text" if args.len() > 1 => {
            let (id, index) = (arg_text(args, 0, "chunk_text")?, arg_text(args, 1, "chunk_text")?);
            read(&|cx| {
                let sp = cx.st.space(exec::retrieval_named(cx.st, &index)?.id)?;
                let text = match sp.slot_of(&id)? {
                    Some(s) => Value::Text(sp.text(s)?),
                    None => Value::Null,
                };
                Ok(Rows::one(&["text"], vec![text]))
            })
        }
        "chunk_text" => Ok(Rows::one(&["text"], vec![db.chunk_text(&arg_text(args, 0, "chunk_text")?)?.map_or(Value::Null, Value::Text)])),
        "fusion_profile" if !args.is_empty() => {
            let index = arg_text(args, 0, "fusion_profile")?;
            read(&|cx| {
                let sp = cx.st.space(exec::retrieval_named(cx.st, &index)?.id)?;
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
                let def = exec::retrieval_named(cx.st, &index)?;
                let states = cx.st.space(def.id)?.embedding_states()?;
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
                let sp = cx.st.space(exec::retrieval_named(cx.st, &index)?.id)?;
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
    Ok(parse::parse(text)?.iter().any(Stmt::writes))
}

impl Database {
    /// Run one or more SQL statements (see the module doc); `params` binds `$1`, `$2`, ...
    /// Each statement returns its own rows; execution stops at the first error. Inside a
    /// transaction the statements see its uncommitted table changes.
    pub fn sql(&self, text: &str, params: &[Value]) -> Result<Vec<Rows>> {
        let stmts = self.parsed.get(text)?;
        let mut out = Vec::with_capacity(stmts.len());
        for s in stmts.iter() {
            out.push(execute(self, s, params, true)?);
        }
        Ok(out)
    }

    /// Run reading statements against the committed state only, whoever holds the write
    /// transaction: what a server runs for the sessions that do not own it.
    pub fn sql_committed(&self, text: &str, params: &[Value]) -> Result<Vec<Rows>> {
        let stmts = self.parsed.get(text)?;
        if stmts.iter().any(Stmt::writes) {
            return Err(Error::TransactionActive);
        }
        let mut out = Vec::with_capacity(stmts.len());
        for s in stmts.iter() {
            out.push(execute(self, s, params, false)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
