//! What a database is made of: the statements that make, change and drop tables, indexes,
//! views and triggers, the expressions a table declares, and what says how it all is
//! (`sqlite_master`, the PRAGMAs).
//!
//! A table's declaration is kept as its definition (`TableDef`), its expressions as text. They
//! are bound once per definition (`Compiled`), without a database behind them: they read
//! their own row and nothing else. A view and a trigger are kept as their statement's text.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;

use super::eval::{self, err};
use super::exec::{self, row_width, rows_of, same_name, Binder, Ctx, Env, Outer, Row, B};
use super::parse::{self, Action, AlterTable, ColumnSpec, IndexSpec, Kind, OnFail, Op, Query, Stmt, TableSpec, Timing, Tok, TriggerSpec, ViewSpec};
use super::{write, Rows, Settings};
use crate::db::Core as Database;
use crate::error::{Error, Result};
use crate::state::State;
use crate::table::{rowid_key, Check, ColumnDef, ColumnMore, IndexDef, IndexMore, ObjectDef, ObjectKind, Overlay, Reference, TableDef, View, EXPR};
use crate::value::{encode_row, encode_value, Type, Value};

// ---- the expressions of a declaration ----

/// The expressions a table declares, bound over its own row.
pub struct Compiled {
    /// Those its indexes are made of, and whether each is compared without regard to case.
    pub parts: Vec<(B, bool)>,
    /// Of every partial index: the conditions a row has to pass, all of them.
    filters: HashMap<u32, Vec<B>>,
    /// The CHECKs, and what each is called in an error.
    checks: Vec<(B, String)>,
    /// The generated columns, each after those it reads.
    generated: Vec<(usize, B)>,
    /// The defaults that have to be computed for every row.
    defaults: Vec<(usize, B)>,
}

/// The columns an expression over one row reads.
fn columns_read(b: &B, out: &mut Vec<usize>) {
    if let B::Col(0, c) = b {
        out.push(*c);
    }
    b.each(&mut |x| columns_read(x, out));
}

fn conjuncts(b: B, out: &mut Vec<B>) {
    match b {
        B::Bin(Op::And, l, r) => {
            conjuncts(*l, out);
            conjuncts(*r, out);
        }
        b => out.push(b),
    }
}

impl Compiled {
    pub fn of(def: &TableDef) -> Result<Compiled> {
        let cx = Ctx::bare();
        let n = def.columns.len();
        let bind = |text: &str, what: &str| -> Result<(B, bool)> {
            let e = parse::expression(text)?;
            let (b, t) = Binder::over(&cx, def, &[&def.name]).known(&e)?;
            if b.varies() || b.remembers() {
                return Err(err(format!("non-deterministic functions prohibited in {what}")));
            }
            let mut read = Vec::new();
            columns_read(&b, &mut read);
            if read.iter().any(|&c| c >= n) {
                return Err(err(format!("the row number cannot be used in {what}; declare an INTEGER PRIMARY KEY and use that")));
            }
            Ok((b, t.nocase()))
        };
        let mut out = Compiled { parts: Vec::new(), filters: HashMap::new(), checks: Vec::new(), generated: Vec::new(), defaults: Vec::new() };
        for p in &def.more.parts {
            out.parts.push(if p.is_empty() { (B::Lit(Value::Null), false) } else { bind(p, "index expressions")? });
        }
        for (id, m) in &def.more.indexes {
            if let Some(f) = &m.filter {
                let mut all = Vec::new();
                conjuncts(bind(f, "partial index WHERE clauses")?.0, &mut all);
                out.filters.insert(*id, all);
            }
        }
        for c in &def.more.checks {
            out.checks.push((bind(&c.text, "CHECK constraints")?.0, c.name.clone().unwrap_or_else(|| c.text.clone())));
        }
        let mut waiting: Vec<(usize, B, Vec<usize>)> = Vec::new();
        for (i, c) in def.live() {
            if let Some((text, _)) = &c.more.generated {
                let b = bind(text, "generated columns")?.0;
                let mut read = Vec::new();
                columns_read(&b, &mut read);
                read.retain(|&r| def.columns[r].more.generated.is_some());
                waiting.push((i, b, read));
            } else if let (None, Some(text)) = (&c.default, &c.more.default) {
                let e = parse::expression(text)?;
                let b = Binder::new(&cx).expr(&e).map_err(|_| err(format!("default value of column [{}] is not constant", c.name)))?;
                if !matches!(b, B::Lit(Value::Null)) {
                    out.defaults.push((i, b));
                }
            }
        }
        while !waiting.is_empty() {
            let ready = waiting.iter().position(|(_, _, read)| read.iter().all(|r| out.generated.iter().any(|(g, _)| g == r)));
            let Some(at) = ready else {
                return Err(err(format!("generated column loop on \"{}\"", def.columns[waiting[0].0].name)));
            };
            let (i, b, _) = waiting.remove(at);
            out.generated.push((i, b));
        }
        Ok(out)
    }

    /// An expression over a row, which must say the same whenever it is asked.
    fn pure(&self, b: &B, row: &[Value], what: &str) -> Result<Value> {
        super::date::CLOCK.with(|c| c.set(false));
        let v = Ctx::bare().eval(b, &Env { row, up: None })?;
        if super::date::CLOCK.with(|c| c.get()) {
            return Err(err(format!("non-deterministic use of a date function in {what}: the clock cannot be read there")));
        }
        Ok(v)
    }

    /// The value of an index's expression for a row.
    pub fn part(&self, i: usize, row: &[Value]) -> Result<Value> {
        let v = self.pure(&self.parts[i].0, row, "an index")?;
        Ok(match v {
            Value::Bool(b) => Value::Int(b as i64),
            v => v,
        })
    }

    pub fn part_folds(&self, i: usize) -> bool {
        self.parts.get(i).is_some_and(|p| p.1)
    }

    /// Whether a row is in an index: in every one that is not partial.
    pub fn in_index(&self, index: u32, row: &[Value]) -> Result<bool> {
        let Some(all) = self.filters.get(&index) else { return Ok(true) };
        for b in all {
            if eval::truth(&self.pure(b, row, "an index")?)? != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The conditions of a partial index.
    pub fn filter_parts(&self, index: u32) -> &[B] {
        self.filters.get(&index).map_or(&[], |f| f)
    }

    /// Whether the condition of a partial index is this one.
    pub fn filter_is(&self, index: u32, b: &B) -> bool {
        let mut all = Vec::new();
        conjuncts(b.clone(), &mut all);
        self.filter_parts(index).iter().all(|f| all.iter().any(|b| f.same(b)))
    }

    /// The first CHECK a row does not pass, by its name or text.
    pub fn broken(&self, row: &[Value]) -> Result<Option<&str>> {
        for (b, label) in &self.checks {
            if write::denies(&self.pure(b, row, "a CHECK constraint")?)? {
                return Ok(Some(label));
            }
        }
        Ok(None)
    }

    /// Compute the generated columns of a row.
    pub fn generate(&self, def: &TableDef, row: &mut [Value]) -> Result<()> {
        for (i, b) in &self.generated {
            let v = self.pure(b, row, "a generated column")?;
            row[*i] = write::store(def, &def.columns[*i], v)?;
        }
        Ok(())
    }

    fn reads(&self, i: usize, generated: &[(usize, B)]) -> bool {
        generated.iter().any(|(_, b)| {
            let mut read = Vec::new();
            columns_read(b, &mut read);
            read.contains(&i)
        })
    }

    pub fn computed_defaults(&self) -> impl Iterator<Item = usize> + '_ {
        self.defaults.iter().map(|(i, _)| *i)
    }
}

impl TableDef {
    /// The value a column has in a row that does not bring one.
    pub fn default_of(&self, column: usize) -> Result<Value> {
        let c = &self.columns[column];
        if c.default.is_none() && c.more.default.is_some() {
            if let Some((_, b)) = self.compiled()?.defaults.iter().find(|(i, _)| *i == column) {
                return write::store(self, c, Ctx::bare().eval(b, &Env { row: &[], up: None })?);
            }
        }
        Ok(c.default_value())
    }

    /// Whether a generated column reads this one.
    pub fn computes_from(&self, column: usize) -> bool {
        self.columns.iter().any(|c| c.more.generated.is_some()) && self.compiled().is_ok_and(|c| c.reads(column, &c.generated))
    }
}

impl ObjectDef {
    /// The statement that made it.
    pub fn statement(&self) -> Result<Arc<Stmt>> {
        let read = || {
            let mut stmts = parse::parse(&self.sql).map_err(|e| e.to_string())?.0;
            match stmts.pop() {
                Some(s) if stmts.is_empty() => Ok(Arc::new(s)),
                _ => Err("its text is not one statement".to_string()),
            }
        };
        self.parsed.get_or_init(read).clone().map_err(|e| Error::Corrupt(self.name.clone(), e))
    }

    /// The query of a view, and the names it gives its columns.
    #[allow(clippy::type_complexity)]
    pub fn view(&self) -> Result<(Arc<Query>, Option<Vec<String>>)> {
        match &*self.statement()? {
            Stmt::CreateView(v) => Ok((v.query.clone(), v.columns.clone())),
            _ => Err(Error::Corrupt(self.name.clone(), "its text is no view".into())),
        }
    }
}

// ---- CREATE ----

pub fn check_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 128 || name.contains('\u{0}') {
        return Err(err(format!("bad {what} name {name:?}")));
    }
    if what != "column" && name.len() >= 7 && name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return Err(err(format!("object name reserved for internal use: {name}")));
    }
    Ok(())
}

/// What has this name already; false if it may be taken. (With IF NOT EXISTS something of the
/// same kind is no error: true.)
fn taken(ov: &Overlay, kind: Kind, name: &str, if_not_exists: bool) -> Result<bool> {
    let c = &ov.catalog;
    let found = if c.get(name).is_some() {
        Some((Kind::Table, "table"))
    } else if c.view(name).is_some() {
        Some((Kind::View, "view"))
    } else if kind != Kind::Trigger && c.index_owner(name).is_some() {
        Some((Kind::Index, "index"))
    } else {
        None
    };
    match found {
        // (a trigger has names of its own)
        _ if kind == Kind::Trigger => match c.trigger(name) {
            Some(_) if if_not_exists => Ok(true),
            Some(_) => Err(err(format!("trigger {name} already exists"))),
            None => Ok(false),
        },
        Some((k, _)) if if_not_exists && (k == kind || (k != Kind::Index && kind != Kind::Index)) => Ok(true),
        Some((Kind::Index, _)) if kind != Kind::Index => Err(err(format!("there is already an index named {name}"))),
        Some((k, word)) if kind == Kind::Index && k != Kind::Index => Err(err(format!("there is already a {word} named {name}"))),
        Some((_, word)) => Err(err(format!("{word} {name} already exists"))),
        None if kind == Kind::Index && c.retrievals.contains_key(name) => Err(err(format!("{name} is a retrieval index"))),
        None => Ok(false),
    }
}

/// The columns a key or an index names.
fn key_columns(def: &TableDef, cols: &[String], what: &str) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(cols.len());
    for c in cols {
        let i = def.col(c).ok_or_else(|| err(format!("table {} has no column named {c}", def.name)))?;
        check_key_column(def, i, what)?;
        if out.contains(&(i as u32)) {
            return Err(err(format!("column {c} appears twice in {what}")));
        }
        out.push(i as u32);
    }
    Ok(out)
}

fn check_key_column(def: &TableDef, i: usize, what: &str) -> Result<()> {
    let c = &def.columns[i];
    if matches!(c.ty, Type::Vector(_) | Type::Json) {
        return Err(err(format!("{}.{}: a {} column cannot be part of {what}", def.name, c.name, c.ty.name())));
    }
    Ok(())
}

fn column_def(table: &str, c: &ColumnSpec, strict: bool) -> Result<ColumnDef> {
    check_name("column", &c.name)?;
    if strict {
        // (the types of Qsql's own are taken too)
        let known = |d: &str| ["int", "integer", "real", "text", "blob", "any"].iter().any(|k| d.eq_ignore_ascii_case(k)) || matches!(c.ty, Type::Vector(_) | Type::Json);
        match &c.declared {
            None => return Err(err(format!("missing datatype for {table}.{}", c.name))),
            Some(d) if !known(d) => return Err(err(format!("unknown datatype for {table}.{}: \"{d}\"", c.name))),
            _ => {}
        }
    }
    let mut def = ColumnDef {
        name: c.name.clone(),
        ty: c.ty,
        not_null: c.not_null,
        default: None,
        more: ColumnMore { nocase: c.nocase, declared: c.declared.clone(), default: None, generated: c.generated.clone(), null_fails: c.null_fails, stale: false },
    };
    if let Some(d) = &c.default {
        if c.generated.is_some() {
            return Err(err("cannot use DEFAULT on a generated column"));
        }
        def.more.default = Some(d.text.clone());
        if let Some(v) = &d.value {
            let stored = c.ty.store(v.clone()).map_err(|e| err(format!("{table}.{}: the default is {e}", c.name)))?;
            if !stored.is_null() {
                let mut bytes = Vec::new();
                encode_value(&stored, &mut bytes);
                def.default = Some(bytes);
            }
        }
    }
    Ok(def)
}

fn reference(def: &TableDef, r: &parse::ReferenceSpec) -> Result<Reference> {
    let columns: Vec<u32> = r.columns.iter().map(|c| def.col(c).map(|i| i as u32).ok_or_else(|| err(format!("unknown column \"{c}\" in foreign key definition")))).collect::<Result<_>>()?;
    if !r.parent.is_empty() && r.parent.len() != columns.len() {
        return Err(err("number of columns in foreign key does not match the number of columns in the referenced table"));
    }
    Ok(Reference { name: r.name.clone(), columns, table: r.table.clone(), parent: r.parent.clone(), on_delete: r.on_delete, on_update: r.on_update, deferred: r.deferred })
}

pub fn create_table(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], t: &TableSpec) -> Result<Rows> {
    check_name("table", &t.name)?;
    if taken(ov, Kind::Table, &t.name, t.if_not_exists)? {
        return Ok(Rows::ok());
    }
    if same_name(&t.name, "retrieve") || same_name(&t.name, "excluded") {
        return Err(err(format!("{} is not available as a table name", t.name)));
    }
    let mut def = TableDef::named(&t.name);
    let take = |ov: &mut Overlay| if t.temp { ov.catalog.take_temp_id() } else { ov.catalog.take_id() };
    if let Some(q) = &t.query {
        // the rows first: the new table is not there yet
        let (rows, plan) = exec::rows_for(&Ctx::new(db, st, View { base: &st.tables, overlay: Some(&*ov) }, params), &[], q)?;
        // each column of the affinity of what it is made of (a table's column or a CAST, and
        // none for any other expression), declared as SQLite writes it
        let (declared, casts) = (plan.declared(), cast_types(q, plan.names.len()));
        let mut columns: Vec<(String, &str)> = Vec::new();
        for (i, name) in plan.names.iter().enumerate() {
            let mut unique = name.clone();
            let mut n = 1;
            while columns.iter().any(|(c, _)| c.eq_ignore_ascii_case(&unique)) {
                unique = format!("{name}:{n}");
                n += 1;
            }
            let of = match (&declared[i], casts[i]) {
                (Some(d), _) => affinity(d),
                (None, Some(ty)) => affinity(&ty.name()),
                _ => "",
            };
            columns.push((unique, of));
        }
        let sql = as_created(&t.name, &columns);
        let Some(Stmt::CreateTable(spec)) = parse::parse(&sql)?.0.pop() else { return Err(err(format!("the table {} cannot be declared", t.name))) };
        for c in &spec.columns {
            def.columns.push(column_def(&t.name, c, false)?);
        }
        def.more.sql = Some(sql);
        def.id = take(ov);
        ov.create_table(def.clone());
        for (i, row) in rows.iter().enumerate() {
            let mut row = row.clone();
            write::settle(&def, &mut row)?;
            ov.put(&def, rowid_key(i as i64 + 1), None, &row, encode_row(&row))?;
        }
        return Ok(Rows::ok());
    }
    for c in &t.columns {
        if def.col(&c.name).is_some() {
            return Err(err(format!("duplicate column name: {}", c.name)));
        }
        def.columns.push(column_def(&t.name, c, t.strict)?);
    }
    if def.columns.iter().all(|c| c.more.generated.is_some()) {
        return Err(err("must have at least one non-generated column"));
    }
    def.pk = key_columns(&def, &t.pk.columns, "the primary key")?;
    if def.pk.iter().any(|&c| def.columns[c as usize].more.generated.is_some()) {
        return Err(err("generated columns cannot be part of the PRIMARY KEY"));
    }
    if t.without_rowid && def.pk.is_empty() {
        return Err(err(format!("PRIMARY KEY missing on table {}", t.name)));
    }
    if t.autoincrement {
        if t.without_rowid {
            return Err(err("AUTOINCREMENT not allowed on WITHOUT ROWID tables"));
        }
        if def.pk.is_empty() || !def.int_key() {
            return Err(err("AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"));
        }
    }
    def.more.strict = t.strict;
    def.more.without_rowid = t.without_rowid;
    def.more.autoincrement = t.autoincrement;
    def.more.pk_fails = t.pk.fails;
    def.more.pk_named = t.pk.name.clone();
    def.more.checks = t.checks.iter().map(|c| Check { name: c.name.clone(), text: c.text.clone() }).collect();
    def.more.references = t.references.iter().map(|r| reference(&def, r)).collect::<Result<_>>()?;
    def.more.sql = Some(t.sql.clone());
    def.id = take(ov);
    // (the key of a table whose key is no row number is one of them)
    let keyed = !def.int_key();
    let mut number = 0;
    def.more.pk_after = u32::MAX;
    for (i, u) in t.uniques.iter().enumerate() {
        if i == t.pk_after {
            def.more.pk_after = number;
            number += keyed as u32;
        }
        let columns = key_columns(&def, &u.columns, "a UNIQUE constraint")?;
        // one that says again what the key or another one says: there is one index for both
        let mut alike = None;
        if def.pk == columns {
            alike = Some(&mut def.more.pk_fails).filter(|_| keyed);
        } else if let Some(ix) = def.indexes.iter().find(|ix| ix.columns == columns) {
            alike = def.more.indexes.get_mut(&ix.id).map(|m| &mut m.fails);
        }
        if let Some(fails) = alike {
            if fails.is_some() && u.fails.is_some() && *fails != u.fails {
                return Err(err("conflicting ON CONFLICT clauses specified"));
            }
            *fails = fails.or(u.fails);
        }
        if def.pk == columns || def.indexes.iter().any(|ix| ix.columns == columns) {
            continue;
        }
        number += 1;
        let id = take(ov);
        def.indexes.push(IndexDef { id, name: format!("sqlite_autoindex_{}_{number}", t.name), columns, unique: true });
        def.more.indexes.insert(id, IndexMore { constraint: true, named: u.name.clone(), fails: u.fails, ..IndexMore::default() });
    }
    def.more.pk_after = def.more.pk_after.min(number);
    Compiled::of(&def)?;
    sequence_made(ov, &def)?;
    ov.create_table(def);
    Ok(Rows::ok())
}

/// The words SQLite knows: a name that is one of them is written in quotes.
const KEYWORDS: [&str; 147] = [
    "ABORT", "ACTION", "ADD", "AFTER", "ALL", "ALTER", "ALWAYS", "ANALYZE", "AND", "AS", "ASC", "ATTACH", "AUTOINCREMENT", "BEFORE", "BEGIN", "BETWEEN", "BY", "CASCADE", "CASE", "CAST", "CHECK", "COLLATE",
    "COLUMN", "COMMIT", "CONFLICT", "CONSTRAINT", "CREATE", "CROSS", "CURRENT", "CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "DATABASE", "DEFAULT", "DEFERRABLE", "DEFERRED", "DELETE", "DESC",
    "DETACH", "DISTINCT", "DO", "DROP", "EACH", "ELSE", "END", "ESCAPE", "EXCEPT", "EXCLUDE", "EXCLUSIVE", "EXISTS", "EXPLAIN", "FAIL", "FILTER", "FIRST", "FOLLOWING", "FOR", "FOREIGN", "FROM", "FULL",
    "GENERATED", "GLOB", "GROUP", "GROUPS", "HAVING", "IF", "IGNORE", "IMMEDIATE", "IN", "INDEX", "INDEXED", "INITIALLY", "INNER", "INSERT", "INSTEAD", "INTERSECT", "INTO", "IS", "ISNULL", "JOIN", "KEY",
    "LAST", "LEFT", "LIKE", "LIMIT", "MATCH", "MATERIALIZED", "NATURAL", "NO", "NOT", "NOTHING", "NOTNULL", "NULL", "NULLS", "OF", "OFFSET", "ON", "OR", "ORDER", "OTHERS", "OUTER", "OVER", "PARTITION",
    "PLAN", "PRAGMA", "PRECEDING", "PRIMARY", "QUERY", "RAISE", "RANGE", "RECURSIVE", "REFERENCES", "REGEXP", "REINDEX", "RELEASE", "RENAME", "REPLACE", "RESTRICT", "RETURNING", "RIGHT", "ROLLBACK",
    "ROW", "ROWS", "SAVEPOINT", "SELECT", "SET", "TABLE", "TEMP", "TEMPORARY", "THEN", "TIES", "TO", "TRANSACTION", "TRIGGER", "UNBOUNDED", "UNION", "UNIQUE", "UPDATE", "USING", "VACUUM", "VALUES",
    "VIEW", "VIRTUAL", "WHEN", "WHERE", "WINDOW", "WITH", "WITHOUT",
];

/// A name as SQLite writes it in a statement it makes: in quotes unless it is a word of
/// letters, digits and underscores that begins with no digit and is no keyword.
fn sqlite_ident(name: &str) -> String {
    let plain = !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if plain && !KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(name)) {
        return name.to_string();
    }
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The affinity SQLite gives a column of this declared type, as CREATE TABLE AS writes it.
fn affinity(declared: &str) -> &'static str {
    let d = declared.to_ascii_uppercase();
    let has = |part: &str| d.contains(part);
    if has("INT") {
        "INT"
    } else if has("CHAR") || has("CLOB") || has("TEXT") {
        "TEXT"
    } else if has("BLOB") || d.is_empty() {
        ""
    } else if has("REAL") || has("FLOA") || has("DOUB") {
        "REAL"
    } else {
        "NUM"
    }
}

/// The types of the CASTs that are the columns of a query, where they can be told.
fn cast_types(q: &Query, n: usize) -> Vec<Option<Type>> {
    let parse::Body::Select(s) = &q.body else { return vec![None; n] };
    if s.items.len() != n || s.items.iter().any(|i| matches!(i, parse::Item::Star(_))) {
        return vec![None; n];
    }
    s.items.iter().map(|i| if let parse::Item::Expr(parse::Expr::Cast(_, ty), ..) = i { Some(*ty) } else { None }).collect()
}

/// The CREATE TABLE that SQLite writes for a table made by CREATE TABLE AS: its columns with
/// their affinities, on one line or (when it is longer) on one line each.
fn as_created(table: &str, columns: &[(String, &str)]) -> String {
    let length = |s: &str| s.len() + s.matches('"').count() + 2;
    let n = columns.iter().map(|(c, _)| length(c) + 5).sum::<usize>() + length(table);
    let (first, between, end) = if n < 50 { ("", ",", ")") } else { ("\n  ", ",\n  ", "\n)") };
    let mut out = format!("CREATE TABLE {}(", sqlite_ident(table));
    for (i, (c, ty)) in columns.iter().enumerate() {
        out.push_str(if i == 0 { first } else { between });
        out.push_str(&sqlite_ident(c));
        if !ty.is_empty() {
            out.push(' ');
            out.push_str(ty);
        }
    }
    out.push_str(end);
    out
}

pub fn create_index(st: &State, ov: &mut Overlay, spec: &IndexSpec) -> Result<Rows> {
    check_name("index", &spec.name)?;
    if taken(ov, Kind::Index, &spec.name, spec.if_not_exists)? {
        return Ok(Rows::ok());
    }
    if ov.catalog.view(&spec.table).is_some() {
        return Err(err("views may not be indexed"));
    }
    let old = ov.catalog.get(&spec.table).cloned().ok_or_else(|| err(format!("no such table: {}", spec.table)))?;
    let mut def = (*old).clone();
    def.ready = Default::default();
    let cx = Ctx::bare();
    let mut columns = Vec::with_capacity(spec.parts.len());
    for p in &spec.parts {
        // (an index is made of columns and expressions of columns, never of the row's number)
        let mut number = None;
        number_named(&def, &p.expr, &mut number);
        if let Some(n) = number {
            return Err(err(format!("no such column: {n}")));
        }
        let (b, t) = Binder::over(&cx, &def, &[&def.name]).known(&p.expr)?;
        let code = match b {
            B::Col(0, c) if c < def.columns.len() && t.nocase() == def.columns[c].more.nocase => {
                check_key_column(&def, c, "an index")?;
                c as u32
            }
            _ => EXPR + def.more.parts.iter().position(|have| *have == p.text).unwrap_or_else(|| {
                def.more.parts.push(p.text.clone());
                def.more.parts.len() - 1
            }) as u32,
        };
        if !columns.contains(&code) {
            columns.push(code);
        }
    }
    let id = if def.is_temp() { ov.catalog.take_temp_id() } else { ov.catalog.take_id() };
    let desc = if spec.parts.iter().any(|p| p.desc) { spec.parts.iter().map(|p| p.desc).collect() } else { Vec::new() };
    def.more.indexes.insert(id, IndexMore { filter: spec.filter.clone(), desc, sql: Some(spec.sql.clone()), ..IndexMore::default() });
    Compiled::of(&def)?;
    let ix = IndexDef { id, name: spec.name.clone(), columns, unique: spec.unique };
    ov.declare(def)?;
    let def = ov.catalog.by_id(old.id).cloned().ok_or_else(|| err("the table disappeared"))?;
    let entries = entries(View { base: &st.tables, overlay: Some(&*ov) }, &def, &ix)?;
    ov.create_index(&def, ix, entries);
    Ok(Rows::ok())
}

/// A name of the row's number in an expression, that is no column of the table.
fn number_named(def: &TableDef, e: &parse::Expr, found: &mut Option<String>) {
    if let parse::Expr::Col(_, name) = e {
        if found.is_none() && def.col(name).is_none() && ["rowid", "oid", "_rowid_"].iter().any(|n| same_name(n, name)) {
            *found = Some(name.clone());
        }
    }
    e.each(&mut |x| number_named(def, x, found));
}

/// The entries of an index over the rows there are.
fn entries(view: View<'_>, def: &TableDef, ix: &IndexDef) -> Result<Vec<Vec<u8>>> {
    let want = def.index_width(std::iter::once(ix));
    let mut entries = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut clash = false;
    view.scan(def.id, Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
        let row = def.decode_ref(&r, want)?;
        let Some((mut entry, null)) = def.index_prefix(ix, &row, k.len())? else { return Ok(true) };
        if ix.unique && !null && !seen.insert(entry.clone()) {
            clash = true;
            return Ok(false);
        }
        entry.extend_from_slice(k);
        crate::table::check_key(&entry, &ix.name)?;
        entries.push(entry);
        Ok(true)
    })?;
    if clash {
        return Err(Error::Constraint(write::not_unique(def, ix)));
    }
    Ok(entries)
}

/// A statement that is kept as its text has nobody to give it parameters.
fn no_parameters(what: &str, sql: &str) -> Result<()> {
    if parse::parameters(sql)?.0 > 0 {
        return Err(err(format!("parameters are not allowed in {what}")));
    }
    Ok(())
}

pub fn create_view(ov: &mut Overlay, v: &ViewSpec) -> Result<Rows> {
    check_name("view", &v.name)?;
    if taken(ov, Kind::View, &v.name, v.if_not_exists)? {
        return Ok(Rows::ok());
    }
    no_parameters("views", &v.sql)?;
    let def = ObjectDef { name: v.name.clone(), table: String::new(), made: ov.catalog.next_object(ObjectKind::View), sql: v.sql.clone(), temp: v.temp, parsed: Default::default(), kept: Default::default() };
    ov.set_object(ObjectKind::View, &v.name, Some(&def), v.temp)?;
    Ok(Rows::ok())
}

pub fn create_trigger(ov: &mut Overlay, t: &TriggerSpec) -> Result<Rows> {
    check_name("trigger", &t.name)?;
    if taken(ov, Kind::Trigger, &t.name, t.if_not_exists)? {
        return Ok(Rows::ok());
    }
    no_parameters("triggers", &t.sql)?;
    let (table, temp) = match (ov.catalog.get(&t.table), ov.catalog.view(&t.table)) {
        (Some(def), _) => {
            if t.timing == Timing::Instead {
                return Err(err(format!("cannot create INSTEAD OF trigger on table: {}", def.name)));
            }
            if let parse::Event::Update(of) = &t.event {
                if let Some(c) = of.iter().find(|c| def.col(c).is_none()) {
                    return Err(err(format!("table {} has no column named {c}", def.name)));
                }
            }
            (def.name.clone(), def.is_temp())
        }
        (None, Some(v)) => {
            if t.timing != Timing::Instead {
                let word = if t.timing == Timing::Before { "BEFORE" } else { "AFTER" };
                return Err(err(format!("cannot create {word} trigger on view: {}", v.name)));
            }
            (v.name.clone(), v.temp)
        }
        (None, None) => return Err(in_schema(err(format!("no such table: {}", t.table)), t.temp)),
    };
    let temp = temp || t.temp;
    if t.qualified && !temp {
        return Err(err("qualified table names are not allowed on INSERT, UPDATE, and DELETE statements within triggers"));
    }
    let def = ObjectDef { name: t.name.clone(), table, made: ov.catalog.next_object(ObjectKind::Trigger), sql: t.sql.clone(), temp, parsed: Default::default(), kept: Default::default() };
    ov.set_object(ObjectKind::Trigger, &t.name, Some(&def), temp)?;
    Ok(Rows::ok())
}

// ---- DROP ----

pub fn drop(db: &Database, st: &State, ov: &mut Overlay, kind: Kind, name: &str, if_exists: bool, temp: Option<bool>) -> Result<Rows> {
    let schema = temp.map_or("", |t| if t { "temp." } else { "main." });
    let gone = |word: &str| if if_exists { Ok(Rows::ok()) } else { Err(err(format!("no such {word}: {schema}{name}"))) };
    // (what has the name in the other schema is not there: SQLite looks in the one written)
    let here = |is_temp: bool| temp.is_none_or(|t| t == is_temp);
    match kind {
        Kind::Table => {
            let Some(def) = ov.catalog.get(name).filter(|t| here(t.is_temp())).cloned() else {
                if ov.catalog.view(name).is_some() {
                    return Err(err(format!("use DROP VIEW to delete view {name}")));
                }
                return gone("table");
            };
            // what refers to its rows loses them, as when they are deleted
            write::empty(db, st, ov, &def)?;
            sequence_made(ov, &def)?;
            drop_triggers(ov, &def.name)?;
            ov.drop_table(&def);
        }
        Kind::View => {
            let Some(v) = ov.catalog.view(name).filter(|v| here(v.temp)).cloned() else {
                if ov.catalog.get(name).is_some() {
                    return Err(err(format!("use DROP TABLE to delete table {name}")));
                }
                return gone("view");
            };
            drop_triggers(ov, &v.name)?;
            ov.set_object(ObjectKind::View, &v.name, None, v.temp)?;
        }
        Kind::Index => {
            let Some((def, id)) = ov.catalog.index_owner(name).filter(|(t, _)| here(t.is_temp())).map(|(t, ix)| (t.clone(), ix.id)) else { return gone("index") };
            if def.more.indexes.get(&id).is_some_and(|m| m.constraint) {
                return Err(err("index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped"));
            }
            ov.drop_index(&def, id);
        }
        Kind::Trigger => {
            let Some(t) = ov.catalog.trigger(name).filter(|t| here(t.temp)).cloned() else { return gone("trigger") };
            ov.set_object(ObjectKind::Trigger, &t.name, None, t.temp)?;
        }
    }
    Ok(Rows::ok())
}

/// The triggers on a table that goes go with it.
fn drop_triggers(ov: &mut Overlay, table: &str) -> Result<()> {
    let gone: Vec<Arc<ObjectDef>> = ov.catalog.triggers.values().filter(|t| same_name(&t.table, table)).cloned().collect();
    gone.iter().try_for_each(|t| ov.set_object(ObjectKind::Trigger, &t.name, None, t.temp))
}

// ---- ALTER TABLE ----

/// A name that is changed: a table's, or a column's of a table.
struct Rename<'r> {
    /// The table as it was.
    table: &'r TableDef,
    column: Option<&'r str>,
    to: &'r str,
    /// The new name is written in quotes wherever it goes: a table's always is (as SQLite
    /// writes it), a column's when the ALTER TABLE wrote it so.
    quoted: bool,
}

impl Rename<'_> {
    /// The new name in place of the token `i`: in quotes where the old one was too.
    fn text(&self, toks: &parse::Tokens, i: usize) -> String {
        if self.quoted || matches!(toks.get(i), Some(Tok::Quoted(_))) {
            format!("\"{}\"", self.to.replace('"', "\"\""))
        } else {
            self.to.to_string()
        }
    }
}

/// Whether `name` is one of the names of the number of a row in `def`. ALTER TABLE makes no
/// column of such a name, and changes none that CREATE TABLE made (SQLite since 3.55).
fn row_number_name(def: &TableDef, name: &str) -> bool {
    !def.more.without_rowid && ["rowid", "oid", "_rowid_"].iter().any(|n| same_name(n, name))
}

pub fn alter(db: &Database, st: &State, ov: &mut Overlay, name: &str, action: &AlterTable, temp: Option<bool>) -> Result<Rows> {
    if let (Some(t), Some(def)) = (temp, ov.catalog.get(name)) {
        if t != def.is_temp() {
            return Err(err(format!("no such table: {}.{name}", if t { "temp" } else { "main" })));
        }
    }
    if ov.catalog.view(name).is_some() && ov.catalog.get(name).is_none() {
        return Err(err(match action {
            AlterTable::Add(..) => "Cannot add a column to a view".to_string(),
            AlterTable::RenameTo(_) => format!("view {name} may not be altered"),
            AlterTable::RenameColumn(..) => format!("cannot rename columns of view \"{name}\""),
            AlterTable::Drop(_) => format!("cannot drop column from view \"{name}\""),
        }));
    }
    let def = ov.catalog.get(name).cloned().ok_or_else(|| err(format!("no such table: {name}")))?;
    // (SQLite refuses to change names or drop a column while a view or a trigger is broken)
    let before = if matches!(action, AlterTable::Add(..)) { Working::new() } else { works(db, st, ov)? };
    match action {
        AlterTable::Add(c, checks, references, text) => add_column(st, ov, &def, c, checks, references, text)?,
        AlterTable::Drop(c) => {
            drop_column(ov, &def, c)?;
            still_works(db, st, ov, &before, "drop column")?;
        }
        AlterTable::RenameColumn(from, to, quoted) => {
            let at = def.col(from).ok_or_else(|| err(format!("no such column: \"{from}\"")))?;
            for (way, name) in [("from", from), ("to", to)] {
                if row_number_name(&def, name) {
                    return Err(err(format!("cannot rename {way} rowid alias: {name}")));
                }
            }
            check_name("column", to)?;
            if def.col(to).is_some_and(|i| i != at) {
                return Err(err(format!("duplicate column name: {to}")));
            }
            rename(ov, &Rename { table: &def, column: Some(&def.columns[at].name), to, quoted: *quoted })?;
            still_works(db, st, ov, &before, "rename")?;
        }
        AlterTable::RenameTo(to) => {
            check_name("table", to)?;
            let c = &ov.catalog;
            if !same_name(to, &def.name) && (c.get(to).is_some() || c.view(to).is_some() || c.index_owner(to).is_some()) {
                return Err(err(format!("there is already another table or index with this name: {to}")));
            }
            rename(ov, &Rename { table: &def, column: None, to, quoted: true })?;
            still_works(db, st, ov, &before, "rename")?;
        }
    }
    Ok(Rows::ok())
}

fn add_column(st: &State, ov: &mut Overlay, def: &Arc<TableDef>, spec: &ColumnSpec, checks: &[parse::CheckSpec], references: &[parse::ReferenceSpec], text: &str) -> Result<()> {
    if def.col(&spec.name).is_some() {
        return Err(err(format!("duplicate column name: {}", spec.name)));
    }
    if row_number_name(def, &spec.name) {
        return Err(err(format!("cannot add rowid alias: {}", spec.name)));
    }
    let c = column_def(&def.name, spec, def.more.strict)?;
    let filled = View { base: &st.tables, overlay: Some(&*ov) }.rows(def.id) > 0;
    let generated = c.more.generated.is_some();
    if filled && !generated {
        if c.default.is_none() && c.more.default.is_some() && !matches!(spec.default.as_ref().and_then(|d| d.value.as_ref()), Some(Value::Null)) {
            return Err(err("Cannot add a column with non-constant default"));
        }
        if c.not_null && c.default.is_none() {
            return Err(err("Cannot add a NOT NULL column with default value NULL"));
        }
        if super::settings().foreign_keys && !references.is_empty() && c.default.is_some() {
            return Err(err("Cannot add a REFERENCES column with non-NULL default value"));
        }
    }
    ov.add_column(def, c);
    let mut new = (**ov.catalog.by_id(def.id).expect("just changed")).clone();
    let expressions = generated || !checks.is_empty();
    new.more.checks.extend(checks.iter().map(|c| Check { name: c.name.clone(), text: c.text.clone() }));
    for r in references {
        let r = reference(&new, r)?;
        new.more.references.push(r);
    }
    new.more.sql = new.more.sql.as_deref().and_then(|sql| with_column(sql, text)).filter(|sql| declares(&new, sql));
    new.ready = Default::default();
    Compiled::of(&new)?;
    ov.declare(new)?;
    if !expressions || !filled {
        return Ok(());
    }
    // the rows there are: the new column computed, the new conditions looked at
    let def = ov.catalog.by_id(def.id).cloned().expect("just changed");
    let mut rows = Vec::new();
    View { base: &st.tables, overlay: Some(&*ov) }.scan(def.id, Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
        rows.push((k.to_vec(), def.decode_ref(&r, usize::MAX)?));
        Ok(true)
    })?;
    let at = def.columns.len() - 1;
    for (key, old) in rows {
        let mut new = old.clone();
        if generated {
            def.compiled()?.generate(&def, &mut new)?;
            if def.columns[at].not_null && new[at].is_null() {
                return Err(Error::Constraint("NOT NULL constraint failed".into()));
            }
        }
        if def.compiled()?.broken(&new)?.is_some() {
            return Err(Error::Constraint("CHECK constraint failed".into()));
        }
        if generated {
            ov.put(&def, key, Some(&old), &new, encode_row(&new))?;
        }
    }
    Ok(())
}

fn drop_column(ov: &mut Overlay, def: &Arc<TableDef>, name: &str) -> Result<()> {
    let at = def.col(name).ok_or_else(|| err(format!("no such column: \"{name}\"")))?;
    if row_number_name(def, name) {
        return Err(err(format!("cannot drop rowid alias: {name}")));
    }
    let code = at as u32;
    let name = &def.columns[at].name;
    if def.pk.contains(&code) {
        return Err(err(format!("cannot drop PRIMARY KEY column: \"{name}\"")));
    }
    if def.live().count() == 1 {
        return Err(err(format!("cannot drop column \"{name}\": no other columns exist")));
    }
    let compiled = def.compiled()?;
    let reads = |b: &B| {
        let mut read = Vec::new();
        columns_read(b, &mut read);
        read.contains(&at)
    };
    for ix in &def.indexes {
        let constraint = def.more.indexes.get(&ix.id).is_some_and(|m| m.constraint);
        let used = ix.columns.iter().any(|&c| c == code || (c >= EXPR && reads(&compiled.parts[(c - EXPR) as usize].0))) || compiled.filter_parts(ix.id).iter().any(reads);
        if used && constraint {
            return Err(err(format!("cannot drop UNIQUE column: \"{name}\"")));
        }
        if used {
            return Err(err(format!("error in index {} after drop column: no such column: {name}", ix.name)));
        }
    }
    if let Some((g, _)) = compiled.generated.iter().find(|(g, b)| *g != at && reads(b)) {
        return Err(err(format!("error in table {} after drop column: the generated column {} reads {name}", def.name, def.columns[*g].name)));
    }
    if def.more.references.iter().any(|r| r.columns.len() > 1 && r.columns.contains(&code)) {
        return Err(err(format!("error in table {} after drop column: unknown column \"{name}\" in foreign key definition", def.name)));
    }
    if let Some(r) = ov.catalog.retrievals_of(def.id).find(|r| r.reads(code)) {
        return Err(err(format!("cannot drop column \"{name}\": the retrieval index {} reads it; drop that first", r.name)));
    }
    let mut new = (**def).clone();
    new.ready = Default::default();
    // a reference of that column alone goes with it, with what it was still to be looked at for
    let gone: Vec<usize> = def.more.references.iter().enumerate().filter(|(_, r)| r.columns.contains(&code)).map(|(i, _)| i).collect();
    for &i in gone.iter().rev() {
        new.more.references.remove(i);
        ov.owed.retain(|o| o.table != def.id || o.reference != i);
        ov.owed.iter_mut().filter(|o| o.table == def.id && o.reference > i).for_each(|o| o.reference -= 1);
    }
    // so does a CHECK
    let mut kept = Vec::new();
    for (c, (b, _)) in def.more.checks.iter().zip(&compiled.checks) {
        let mut read = Vec::new();
        columns_read(b, &mut read);
        if !read.contains(&at) {
            kept.push(c.clone());
        } else if read.iter().any(|&r| r != at) {
            return Err(err(format!("error in table {} after drop column: no such column: {name}", def.name)));
        }
    }
    new.more.checks = kept;
    let c = &mut new.columns[at];
    c.name = String::new();
    c.not_null = false;
    c.default = None;
    c.more = ColumnMore { stale: true, ..ColumnMore::default() };
    new.more.sql = new.more.sql.as_deref().and_then(|sql| without_column(sql, name)).filter(|sql| declares(&new, sql));
    ov.declare(new)
}

/// Every view and trigger that can be read as it is, with what it says (the columns of a
/// view): what ALTER TABLE leaves has to be read the same.
type Working = BTreeMap<(bool, String), usize>;

fn works(db: &Database, st: &State, ov: &Overlay) -> Result<Working> {
    let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(ov) }, &[]);
    let mut out = Working::new();
    // (those of the file first, as SQLite looks at them)
    for temp in [false, true] {
        for v in ov.catalog.objects(ObjectKind::View).into_iter().filter(|v| v.temp == temp) {
            let n = probe_view(&cx, &v).map_err(|e| err(format!("error in view {}: {}", v.name, message(&in_schema(e, v.temp)))))?;
            out.insert((true, v.name.clone()), n);
        }
        for t in ov.catalog.objects(ObjectKind::Trigger).into_iter().filter(|t| t.temp == temp) {
            probe_trigger(db, st, ov, &t).map_err(|e| err(format!("error in trigger {}: {}", t.name, message(&in_schema(e, t.temp)))))?;
            out.insert((false, t.name.clone()), 0);
        }
    }
    Ok(out)
}

/// An error of a view or a trigger as SQLite words it: the tables they name are looked for in
/// their own schema, and one that is not there is named with it.
pub(super) fn in_schema(e: Error, temp: bool) -> Error {
    match &e {
        Error::Invalid(m) if !temp => match m.strip_prefix("sql: no such table: ") {
            Some(name) if !name.contains('.') => err(format!("no such table: main.{name}")),
            _ => e,
        },
        _ => e,
    }
}

fn probe_view(cx: &Ctx, v: &ObjectDef) -> Result<usize> {
    let (q, _) = v.view()?;
    Ok(Binder::new(cx).query(&q)?.names.len())
}

fn probe_trigger(db: &Database, st: &State, ov: &Overlay, t: &ObjectDef) -> Result<()> {
    let stmt = t.statement()?;
    let Stmt::CreateTrigger(spec) = &*stmt else { return Err(err("not a trigger")) };
    // (one on a view reads the view's columns, which are looked at with the view)
    let Some(def) = ov.catalog.get(&t.table) else { return Ok(()) };
    let row = vec![Value::Null; 2 * row_width(def)];
    let outer = Outer { def, row: &row, old: spec.event != parse::Event::Insert, new: spec.event != parse::Event::Delete };
    let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(ov) }, &[]).around(Some(outer));
    write::probe(&cx, spec)
}

fn still_works(db: &Database, st: &State, ov: &Overlay, before: &Working, what: &str) -> Result<()> {
    let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(ov) }, &[]);
    for ((view, name), columns) in before {
        let (word, now) = if *view {
            ("view", ov.catalog.view(name).map_or_else(|| Err(err("it is gone")), |v| probe_view(&cx, v)).map(|n| n == *columns))
        } else {
            ("trigger", ov.catalog.trigger(name).map_or_else(|| Err(err("it is gone")), |t| probe_trigger(db, st, ov, t)).map(|_| true))
        };
        match now {
            Ok(true) => {}
            Ok(false) => return Err(err(format!("error in {word} {name} after {what}: it has other columns then"))),
            Err(e) => return Err(err(format!("error in {word} {name} after {what}: {}", message(&in_schema(e, ov.catalog.view(name).or(ov.catalog.trigger(name)).is_some_and(|o| o.temp)))))),
        }
    }
    Ok(())
}

/// Change a name everywhere it is used.
fn rename(ov: &mut Overlay, r: &Rename) -> Result<()> {
    let old = r.table;
    let mut new = old.clone();
    new.ready = Default::default();
    match r.column {
        Some(c) => {
            let at = old.col(c).expect("looked up by the caller");
            new.columns[at].name = r.to.to_string();
        }
        None => new.name = r.to.to_string(),
    }
    // the table's own expressions
    let own = |text: &mut String| -> Result<()> {
        *text = rename_in_expression(text, r)?;
        Ok(())
    };
    new.more.parts.iter_mut().try_for_each(own)?;
    new.more.checks.iter_mut().try_for_each(|c| own(&mut c.text))?;
    new.more.indexes.values_mut().filter_map(|m| m.filter.as_mut()).try_for_each(own)?;
    // the texts they were made with, as SQLite edits them
    for m in new.more.indexes.values_mut() {
        m.sql = m.sql.as_deref().and_then(|sql| index_renamed(sql, r));
    }
    new.columns.iter_mut().filter_map(|c| c.more.generated.as_mut()).try_for_each(|(text, _)| own(text))?;
    if r.column.is_none() {
        // the names the table's constraints were given by it
        let (before, after) = (format!("sqlite_autoindex_{}_", old.name), format!("sqlite_autoindex_{}_", r.to));
        for ix in &mut new.indexes {
            if let Some(n) = ix.name.strip_prefix(&before) {
                ix.name = format!("{after}{n}");
            }
        }
    }
    let refer = |refs: &mut Vec<Reference>| {
        let mut changed = false;
        for f in refs.iter_mut().filter(|f| same_name(&f.table, &old.name)) {
            match r.column {
                Some(c) => f.parent.iter_mut().filter(|p| same_name(p, c)).for_each(|p| {
                    *p = r.to.to_string();
                    changed = true;
                }),
                None => {
                    f.table = r.to.to_string();
                    changed = true;
                }
            }
        }
        changed
    };
    refer(&mut new.more.references);
    new.more.sql = new.more.sql.as_deref().and_then(|sql| table_renamed(sql, r, true)).filter(|sql| declares(&new, sql));
    Compiled::of(&new)?;
    ov.declare(new)?;
    // the references of other tables
    let others: Vec<Arc<TableDef>> = ov.catalog.tables.values().filter(|t| t.id != old.id && !t.more.references.is_empty()).cloned().collect();
    for t in others {
        let mut t = (*t).clone();
        if refer(&mut t.more.references) {
            t.more.sql = t.more.sql.as_deref().and_then(|sql| table_renamed(sql, r, false)).filter(|sql| declares(&t, sql));
            ov.declare(t)?;
        }
    }
    // the views and the triggers
    let objects: Vec<(ObjectKind, Arc<ObjectDef>)> = ov.catalog.views.values().map(|v| (ObjectKind::View, v.clone())).chain(ov.catalog.triggers.values().map(|t| (ObjectKind::Trigger, t.clone()))).collect();
    for (kind, o) in objects {
        let word = if kind == ObjectKind::View { "view" } else { "trigger" };
        let on = kind == ObjectKind::Trigger && same_name(&o.table, &old.name);
        let sql = rename_in_statement(ov, &o.sql, r, on).map_err(|e| err(format!("{word} {}: {e}", o.name)))?;
        let table = if on && r.column.is_none() { r.to.to_string() } else { o.table.clone() };
        if sql == o.sql && table == o.table {
            continue;
        }
        let def = ObjectDef { name: o.name.clone(), table, made: o.made, sql, temp: o.temp, parsed: Default::default(), kept: Default::default() };
        def.statement().map_err(|e| err(format!("error in {word} {} after rename: {e}", o.name)))?;
        ov.set_object(kind, &o.name, Some(&def), o.temp)?;
    }
    Ok(())
}

/// The text with the tokens at these places replaced by the new name.
fn with_tokens(text: &str, toks: &parse::Tokens, places: &[usize], r: &Rename) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for &i in places {
        out.push_str(&text[at..toks.start(i)]);
        out.push_str(&r.text(toks, i));
        at = toks.end(i);
    }
    out.push_str(&text[at..]);
    out
}

fn name_at(toks: &parse::Tokens, i: usize) -> Option<&str> {
    match toks.get(i) {
        Some(Tok::Ident(s) | Tok::Quoted(s)) => Some(s),
        _ => None,
    }
}

fn is_word(toks: &parse::Tokens, i: usize, word: &str) -> bool {
    matches!(toks.get(i), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(word))
}

fn is_mark(toks: &parse::Tokens, i: usize, mark: &str) -> bool {
    matches!(toks.get(i), Some(Tok::Punct(p)) if *p == mark)
}

/// An expression of the table's own declaration after a name changed.
fn rename_in_expression(text: &str, r: &Rename) -> Result<String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let toks = parse::tokens(text)?;
    let mut places = Vec::new();
    expression_places(&toks, 0, toks.len(), r, &mut places);
    Ok(with_tokens(text, &toks, &places, r))
}

/// The places in an expression of the table's own between the tokens `from` and `to` where
/// the name that changes stands: a column's (alone, or behind the table's name), or the
/// table's in front of a column.
fn expression_places(toks: &parse::Tokens, from: usize, to: usize, r: &Rename, out: &mut Vec<usize>) {
    for i in from..to {
        let Some(name) = name_at(toks, i) else { continue };
        let after = |w: &str| i > 0 && is_word(toks, i - 1, w);
        let hit = match r.column {
            Some(c) => {
                let qualified = i > 1 && is_mark(toks, i - 1, ".");
                same_name(name, c)
                    && !is_mark(toks, i + 1, "(")
                    && !is_mark(toks, i + 1, ".")
                    && if qualified { name_at(toks, i - 2).is_some_and(|t| same_name(t, &r.table.name)) } else { !after("COLLATE") && !after("AS") }
            }
            None => same_name(name, &r.table.name) && is_mark(toks, i + 1, "."),
        };
        if hit {
            out.push(i);
        }
    }
}

// ---- the text a table and an index were made with ----
//
// SQLite keeps the CREATE statement of everything in sqlite_master as it was written and
// edits it on ALTER TABLE: the new name of a table in quotes wherever it is named, the new
// name of a column in place of the old one, a column that is added after the others, one that
// is dropped cut out. Programs that read the schema back (migration tools, ORMs) get that
// text, so it is kept and edited the same way here. A text that does not declare what the
// definition does after an edit is given up for one written from the definition.

/// The parts of the text of a CREATE TABLE: where its name stands and, between its
/// parentheses, each column and each constraint of the table, by tokens.
struct Shape {
    toks: parse::Tokens,
    name: usize,
    /// The closing parenthesis.
    close: usize,
    /// The first token of each and the comma or parenthesis after it; whether it is a column.
    items: Vec<(usize, usize, bool)>,
}

impl Shape {
    fn of(sql: &str) -> Option<Shape> {
        let toks = parse::tokens(sql).ok()?;
        let mut name = (0..toks.len().min(4)).find(|&i| is_word(&toks, i, "TABLE"))? + 1;
        if is_word(&toks, name, "IF") {
            name += 3;
        }
        if is_mark(&toks, name + 1, ".") {
            name += 2;
        }
        name_at(&toks, name)?;
        if !is_mark(&toks, name + 1, "(") {
            return None;
        }
        let (mut items, mut depth, mut from, mut column) = (Vec::new(), 0, name + 2, true);
        for i in name + 2.. {
            match toks.get(i)? {
                Tok::Punct("(") => depth += 1,
                Tok::Punct(")") if depth > 0 => depth -= 1,
                Tok::Punct(p) if depth == 0 && (*p == ")" || *p == ",") => {
                    // (after the first constraint of the table there are no more columns)
                    column &= !["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"].iter().any(|w| is_word(&toks, from, w));
                    items.push((from, i, column));
                    if *p == ")" {
                        return Some(Shape { toks, name, close: i, items });
                    }
                    from = i + 1;
                }
                _ => {}
            }
        }
        None
    }

    /// Where a column that is added goes: before the comma in front of the constraints of the
    /// table, or before the closing parenthesis.
    fn end_of_columns(&self) -> usize {
        self.items.iter().find(|(.., column)| !column).map_or(self.close, |(from, ..)| from - 1)
    }

    /// The columns: the first token of each and the token after it.
    fn columns(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.items.iter().filter(|(.., column)| *column).map(|(from, to, _)| (*from, *to))
    }
}

/// The parenthesis that closes the one at `open`.
fn closing(toks: &parse::Tokens, open: usize) -> usize {
    let mut depth = 0;
    for i in open..toks.len() {
        if is_mark(toks, i, "(") {
            depth += 1;
        } else if is_mark(toks, i, ")") {
            depth -= 1;
            if depth == 0 {
                return i;
            }
        }
    }
    toks.len()
}

/// The places of a column's name in a list of columns between parentheses.
fn list_places(toks: &parse::Tokens, open: usize, close: usize, column: &str, out: &mut Vec<usize>) {
    for i in open + 1..close {
        if (is_mark(toks, i - 1, "(") || is_mark(toks, i - 1, ",")) && name_at(toks, i).is_some_and(|n| same_name(n, column)) {
            out.push(i);
        }
    }
}

/// The text of a CREATE TABLE after a name changed. `own`: it is the table's whose name, or
/// whose column's, changes; another one only names it in its references.
fn table_renamed(sql: &str, r: &Rename, own: bool) -> Option<String> {
    let s = Shape::of(sql)?;
    let toks = &s.toks;
    let mut out = Vec::new();
    if own && r.column.is_none() {
        out.push(s.name);
    }
    for &(from, to, column) in &s.items {
        let mut i = from;
        if column {
            if own && r.column.is_some_and(|c| name_at(toks, i).is_some_and(|n| same_name(n, c))) {
                out.push(i);
            }
            i += 1;
        }
        while i < to {
            if is_word(toks, i, "CONSTRAINT") || is_word(toks, i, "COLLATE") {
                i += 2;
            } else if is_word(toks, i, "DEFAULT") {
                // (a DEFAULT reads no column, and a name there is a text)
                i += 1;
                if is_mark(toks, i, "(") {
                    i = closing(toks, i);
                } else if is_mark(toks, i, "-") || is_mark(toks, i, "+") {
                    i += 1;
                }
                i += 1;
            } else if (is_word(toks, i, "CHECK") || is_word(toks, i, "AS")) && is_mark(toks, i + 1, "(") {
                let close = closing(toks, i + 1);
                if own {
                    expression_places(toks, i + 2, close, r, &mut out);
                }
                i = close + 1;
            } else if !column && ["PRIMARY", "UNIQUE", "FOREIGN"].iter().any(|w| is_word(toks, i, w)) {
                let open = (i..to).find(|&j| is_mark(toks, j, "("))?;
                let close = closing(toks, open);
                if let (true, Some(c)) = (own, r.column) {
                    list_places(toks, open, close, c, &mut out);
                }
                i = close + 1;
            } else if is_word(toks, i, "REFERENCES") {
                let t = i + 1;
                let named = name_at(toks, t).is_some_and(|n| same_name(n, &r.table.name));
                let list = is_mark(toks, t + 1, "(").then(|| (t + 1, closing(toks, t + 1)));
                match (named, r.column, list) {
                    (true, None, _) => out.push(t),
                    (true, Some(c), Some((open, close))) => list_places(toks, open, close, c, &mut out),
                    _ => {}
                }
                i = list.map_or(t + 1, |(_, close)| close + 1);
            } else {
                i += 1;
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(with_tokens(sql, toks, &out, r))
}

/// The text of a CREATE INDEX on the table after a name changed.
fn index_renamed(sql: &str, r: &Rename) -> Option<String> {
    let toks = parse::tokens(sql).ok()?;
    let on = (0..toks.len()).find(|&i| is_word(&toks, i, "ON"))?;
    let mut out = Vec::new();
    if r.column.is_none() && name_at(&toks, on + 1).is_some_and(|n| same_name(n, &r.table.name)) {
        out.push(on + 1);
    }
    if !is_mark(&toks, on + 2, "(") {
        return None;
    }
    let close = closing(&toks, on + 2);
    expression_places(&toks, on + 3, close, r, &mut out);
    if is_word(&toks, close + 1, "WHERE") {
        expression_places(&toks, close + 2, toks.len(), r, &mut out);
    }
    Some(with_tokens(sql, &toks, &out, r))
}

/// The text of a CREATE TABLE with a column added after the others, as ALTER TABLE ADD wrote it.
fn with_column(sql: &str, column: &str) -> Option<String> {
    let s = Shape::of(sql)?;
    let at = s.toks.start(s.end_of_columns());
    Some(format!("{}, {column}{}", &sql[..at], &sql[at..]))
}

/// The text of a CREATE TABLE without a column: from its name to the next column's, or for
/// the last one from the comma before it to the end of the columns.
fn without_column(sql: &str, column: &str) -> Option<String> {
    let s = Shape::of(sql)?;
    let columns: Vec<(usize, usize)> = s.columns().collect();
    let k = columns.iter().position(|(from, _)| name_at(&s.toks, *from).is_some_and(|n| same_name(n, column)))?;
    let (from, to) = match columns.get(k + 1) {
        Some((next, _)) => (s.toks.start(columns[k].0), s.toks.start(*next)),
        None if k > 0 => (s.toks.start(columns[k].0 - 1), s.toks.start(s.end_of_columns())),
        None => return None,
    };
    Some(format!("{}{}", &sql[..from], &sql[to..]))
}

/// Whether the text of a CREATE TABLE declares the columns, the CHECKs and the references the
/// definition has.
fn declares(def: &TableDef, sql: &str) -> bool {
    let Ok((mut stmts, _)) = parse::parse(sql) else { return false };
    let Some(Stmt::CreateTable(t)) = stmts.pop() else { return false };
    let columns: Vec<&str> = def.live().map(|(_, c)| c.name.as_str()).collect();
    let mut checks: Vec<&str> = def.more.checks.iter().map(|c| c.text.as_str()).collect();
    let mut written: Vec<&str> = t.checks.iter().map(|c| c.text.as_str()).collect();
    checks.sort_unstable();
    written.sort_unstable();
    let reference = |table: &str, from: Vec<&str>, to: &[String]| format!("{}{from:?}{to:?}", table.to_lowercase());
    let mut references: Vec<String> = def.more.references.iter().map(|r| reference(&r.table, r.columns.iter().map(|&c| def.columns[c as usize].name.as_str()).collect(), &r.parent)).collect();
    let mut said: Vec<String> = t.references.iter().map(|r| reference(&r.table, r.columns.iter().map(String::as_str).collect(), &r.parent)).collect();
    references.sort_unstable();
    said.sort_unstable();
    t.columns.iter().map(|c| c.name.as_str()).eq(columns) && checks == written && references == said
}

/// The statement of a view or a trigger after a name changed. `on`: it is a trigger on the
/// table itself, whose NEW and OLD are its rows.
fn rename_in_statement(ov: &Overlay, text: &str, r: &Rename, on: bool) -> Result<String> {
    let toks = parse::tokens(text)?;
    let old = &r.table.name;
    // the names that stand where a table's does, and what each table is called there
    let tables = table_names(&toks);
    let here: Vec<usize> = tables.iter().copied().filter(|&i| name_at(&toks, i).is_some_and(|n| same_name(n, old))).collect();
    let shadowed = tables_of_with(&toks).iter().any(|&i| name_at(&toks, i).is_some_and(|n| same_name(n, old)));
    if shadowed && !here.is_empty() {
        return Err(err(format!("it has a WITH of the name {old} too; drop it, rename, and create it again")));
    }
    let alias_of = |i: usize| -> Option<&str> {
        let at = if is_word(&toks, i + 1, "AS") { i + 2 } else { i + 1 };
        name_at(&toks, at).filter(|n| at == i + 2 || !parse::is_reserved(n))
    };
    let mut places = Vec::new();
    let Some(column) = r.column else {
        places.extend(&here);
        let aliased = tables.iter().any(|&i| alias_of(i).is_some_and(|a| same_name(a, old)));
        if !here.is_empty() && !aliased {
            // `table.column`
            places.extend((0..toks.len()).filter(|&i| !here.contains(&i) && name_at(&toks, i).is_some_and(|n| same_name(n, old)) && is_mark(&toks, i + 1, ".")));
        } else if aliased && !here.is_empty() {
            return Err(err(format!("it calls something else {old} too; drop it, rename, and create it again")));
        }
        places.sort_unstable();
        return Ok(with_tokens(text, &toks, &places, r));
    };
    // `UPDATE OF column ON table`, and what comes before a trigger's statements
    let header = if on { (0..toks.len()).find(|&i| is_word(&toks, i, "ON")).unwrap_or(0) } else { 0 };
    let body = if tables.is_empty() || !is_word(&toks, 1, "TRIGGER") { 0 } else { (0..toks.len()).find(|&i| is_word(&toks, i, "BEGIN")).unwrap_or(0) };
    let named = |i: usize| name_at(&toks, i).is_some_and(|n| same_name(n, column)) && !is_mark(&toks, i + 1, "(") && !is_mark(&toks, i + 1, ".") && !tables.contains(&i);
    let qualified = |i: usize, called: &[&str]| name_at(&toks, i - 2).is_some_and(|q| called.iter().any(|c| same_name(c, q)));
    let sides: &[&str] = if on { &["new", "old"] } else { &[] };
    for i in (0..body).filter(|&i| named(i)) {
        if i < header && (0..i).any(|j| is_word(&toks, j, "OF")) || i > 1 && is_mark(&toks, i - 1, ".") && qualified(i, sides) {
            places.push(i);
        }
    }
    // each statement for itself: the tables it reads say whose a name is
    let mut from = body;
    while from < toks.len() {
        let end = (from..toks.len()).find(|&i| is_mark(&toks, i, ";")).unwrap_or(toks.len());
        let read: Vec<usize> = tables.iter().copied().filter(|i| (from..end).contains(i)).collect();
        let ours: Vec<usize> = read.iter().copied().filter(|i| here.contains(i)).collect();
        let mut called: Vec<&str> = ours.iter().map(|&i| alias_of(i).unwrap_or(old)).collect();
        called.extend(sides);
        // another table there that has a column of this name
        let rival = |name: &str| ov.catalog.get(name).is_some_and(|t| t.id != r.table.id && t.col(column).is_some()) || ov.catalog.view(name).is_some();
        let rivals = read.iter().any(|&i| name_at(&toks, i).is_some_and(rival));
        // `INSERT INTO t (columns)` names the columns of t
        let list = read.iter().copied().find(|&i| i > 0 && is_word(&toks, i - 1, "INTO") && is_mark(&toks, i + 1, "("));
        let list = list.map(|i| (i, (i..end).find(|&j| is_mark(&toks, j, ")")).unwrap_or(end)));
        for i in (from..end).filter(|&i| named(i)) {
            if i > 1 && is_mark(&toks, i - 1, ".") {
                if qualified(i, &called) {
                    places.push(i);
                }
            } else if let Some((at, _)) = list.filter(|(at, to)| i > *at && i < *to) {
                if ours.contains(&at) {
                    places.push(i);
                }
            } else if !ours.is_empty() && !(i > 0 && is_word(&toks, i - 1, "AS")) {
                if rivals {
                    return Err(err(format!("it uses the name {column} where it cannot be told whose column that is; write {old}.{column} there, or drop it, rename, and create it again")));
                }
                places.push(i);
            }
        }
        from = end + 1;
    }
    Ok(with_tokens(text, &toks, &places, r))
}

/// The places of the names behind FROM, JOIN, INTO, UPDATE and the ON of a trigger, and
/// between the commas of a FROM.
fn table_names(toks: &parse::Tokens) -> Vec<usize> {
    let mut out = Vec::new();
    // per open parenthesis: whether a FROM goes on there, and whether a name may follow now
    let mut open: Vec<(bool, bool)> = vec![(false, false)];
    let trigger = (0..toks.len().min(6)).any(|i| is_word(toks, i, "TRIGGER"));
    let mut header = trigger;
    for i in 0..toks.len() {
        let (from, next) = *open.last().expect("one at least");
        let set = |open: &mut Vec<(bool, bool)>, v| *open.last_mut().expect("one at least") = v;
        match toks.get(i) {
            // (a parenthesis where a table may stand holds a join or a query)
            Some(Tok::Punct("(")) => open.push((from && next, next)),
            Some(Tok::Punct(")")) => {
                if open.len() > 1 {
                    open.pop();
                }
                let from = open.last().expect("one at least").0;
                set(&mut open, (from, false));
            }
            Some(Tok::Punct(",")) => set(&mut open, (from, from)),
            Some(Tok::Punct(";")) => open = vec![(false, false)],
            Some(Tok::Ident(w)) => {
                let w = w.to_ascii_uppercase();
                match w.as_str() {
                    // (IS DISTINCT FROM and the like have no table behind them)
                    "FROM" if !(i > 0 && is_word(toks, i - 1, "DISTINCT") && i > 1 && (is_word(toks, i - 2, "IS") || is_word(toks, i - 2, "NOT"))) => set(&mut open, (true, true)),
                    "JOIN" => set(&mut open, (true, true)),
                    "INTO" => set(&mut open, (false, true)),
                    "UPDATE" if !header && !(i > 0 && is_word(toks, i - 1, "DO")) => set(&mut open, (false, true)),
                    "OR" if next => {}
                    "ABORT" | "FAIL" | "ROLLBACK" | "IGNORE" | "REPLACE" if next && i > 0 && is_word(toks, i - 1, "OR") => {}
                    "ON" if header => {
                        set(&mut open, (false, true));
                        header = false;
                    }
                    "WHERE" | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "WINDOW" | "UNION" | "EXCEPT" | "INTERSECT" | "SELECT" | "SET" | "VALUES" | "RETURNING" | "BEGIN" | "WHEN" => set(&mut open, (false, false)),
                    "ON" | "USING" => set(&mut open, (from, false)),
                    _ if next => {
                        // (main.t: the second name is the table's)
                        if is_mark(toks, i + 1, ".") {
                            continue;
                        }
                        out.push(i);
                        set(&mut open, (from, false));
                    }
                    _ => {}
                }
            }
            Some(Tok::Quoted(_)) if next => {
                if is_mark(toks, i + 1, ".") {
                    continue;
                }
                out.push(i);
                set(&mut open, (from, false));
            }
            Some(Tok::Punct(".")) => {}
            _ => set(&mut open, (from, false)),
        }
    }
    out
}

/// The places of the names a WITH gives.
fn tables_of_with(toks: &parse::Tokens) -> Vec<usize> {
    let named = |i: usize| {
        let mut j = i + 1;
        if is_mark(toks, j, "(") {
            while j < toks.len() && !is_mark(toks, j, ")") {
                j += 1;
            }
            j += 1;
        }
        is_word(toks, j, "AS") && (is_mark(toks, j + 1, "(") || is_word(toks, j + 1, "MATERIALIZED") || is_word(toks, j + 1, "NOT"))
    };
    let with = (0..toks.len()).any(|i| is_word(toks, i, "WITH"));
    (1..toks.len()).filter(|&i| with && name_at(toks, i).is_some() && (is_word(toks, i - 1, "WITH") || is_word(toks, i - 1, "RECURSIVE") || is_mark(toks, i - 1, ",")) && named(i)).collect()
}

// ---- how it is written ----

/// A name as it has to be written: in quotes where it would be read as something else.
pub fn ident(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()) && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii());
    if plain && !parse::is_reserved(name) && !["constraint", "check", "collate", "references", "foreign", "generated"].iter().any(|w| same_name(name, w)) {
        return name.to_string();
    }
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn fails_text(f: Option<OnFail>) -> &'static str {
    match f {
        None => "",
        Some(OnFail::Abort) => " ON CONFLICT ABORT",
        Some(OnFail::Fail) => " ON CONFLICT FAIL",
        Some(OnFail::Rollback) => " ON CONFLICT ROLLBACK",
        Some(OnFail::Ignore) => " ON CONFLICT IGNORE",
        Some(OnFail::Replace) => " ON CONFLICT REPLACE",
    }
}

fn action_text(a: Action) -> &'static str {
    match a {
        Action::None => "NO ACTION",
        Action::Restrict => "RESTRICT",
        Action::SetNull => "SET NULL",
        Action::SetDefault => "SET DEFAULT",
        Action::Cascade => "CASCADE",
    }
}

/// An error's text without the kind of error the engine puts in front of it: as it is
/// written inside another.
fn message(e: &Error) -> String {
    let text = e.to_string();
    let text = text.strip_prefix("invalid input: ").unwrap_or(&text);
    text.strip_prefix("sql: ").unwrap_or(text).to_string()
}

/// A DEFAULT as `PRAGMA table_info` gives it: an expression without the parentheses around it.
fn bare_default(text: &str) -> &str {
    let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else { return text };
    // (only where the two belong together)
    let Ok(toks) = parse::tokens(inner) else { return text };
    let mut depth = 0i32;
    for i in 0..toks.len() {
        depth += is_mark(&toks, i, "(") as i32 - is_mark(&toks, i, ")") as i32;
        if depth < 0 {
            return text;
        }
    }
    if depth == 0 && toks.len() > 0 {
        inner.trim()
    } else {
        text
    }
}

/// The column an index's expression is when it is one column with a COLLATE.
fn collated_column(def: &TableDef, part: &str) -> Option<u32> {
    match parse::expression(part).ok()? {
        parse::Expr::Collate(e, _) => match *e {
            parse::Expr::Col(None, name) => def.col(&name).map(|i| i as u32),
            _ => None,
        },
        _ => None,
    }
}

/// The text of a column's DEFAULT.
fn default_text(c: &ColumnDef) -> Option<String> {
    c.more.default.clone().or_else(|| c.default.as_ref().map(|_| eval::quote(&c.default_value()).unwrap_or_default()))
}

pub fn type_text(c: &ColumnDef) -> String {
    match &c.more.declared {
        Some(d) => d.clone(),
        None if c.ty == Type::Any => String::new(),
        None => c.ty.name(),
    }
}

/// The CREATE TABLE of a table: as it was written, or if it was altered since, as it would be.
pub fn table_sql(def: &TableDef) -> String {
    if let Some(sql) = &def.more.sql {
        return sql.clone();
    }
    let names = |cols: &[u32]| cols.iter().map(|&c| ident(&def.columns[c as usize].name)).collect::<Vec<_>>().join(", ");
    let auto = if def.more.autoincrement { " AUTOINCREMENT" } else { "" };
    let named = |n: &Option<String>| n.as_ref().map_or(String::new(), |n| format!("CONSTRAINT {} ", ident(n)));
    let mut items = Vec::new();
    for (i, c) in def.live() {
        let mut s = ident(&c.name);
        let ty = type_text(c);
        if !ty.is_empty() {
            s.push(' ');
            s.push_str(&ty);
        }
        if def.pk == [i as u32] {
            s.push_str(&named(&def.more.pk_named));
            s.push_str(" PRIMARY KEY");
            s.push_str(fails_text(def.more.pk_fails));
            s.push_str(auto);
        }
        if c.not_null {
            s.push_str(" NOT NULL");
            s.push_str(fails_text(c.more.null_fails));
        }
        if c.more.nocase {
            s.push_str(" COLLATE NOCASE");
        }
        if let Some(d) = default_text(c) {
            s.push_str(" DEFAULT ");
            s.push_str(&d);
        }
        if let Some((text, stored)) = &c.more.generated {
            s.push_str(&format!(" GENERATED ALWAYS AS ({text}) {}", if *stored { "STORED" } else { "VIRTUAL" }));
        }
        items.push(s);
    }
    if def.pk.len() > 1 {
        items.push(format!("{}PRIMARY KEY ({}){}", named(&def.more.pk_named), names(&def.pk), fails_text(def.more.pk_fails)));
    }
    for ix in &def.indexes {
        if let Some(m) = def.more.indexes.get(&ix.id).filter(|m| m.constraint) {
            items.push(format!("{}UNIQUE ({}){}", named(&m.named), names(&ix.columns), fails_text(m.fails)));
        }
    }
    for c in &def.more.checks {
        items.push(format!("{}CHECK ({})", named(&c.name), c.text));
    }
    for r in &def.more.references {
        let mut s = format!("{}FOREIGN KEY ({}) REFERENCES {}", named(&r.name), names(&r.columns), ident(&r.table));
        if !r.parent.is_empty() {
            s.push_str(&format!(" ({})", r.parent.iter().map(|p| ident(p)).collect::<Vec<_>>().join(", ")));
        }
        for (word, a) in [("DELETE", r.on_delete), ("UPDATE", r.on_update)] {
            if a != Action::None {
                s.push_str(&format!(" ON {word} {}", action_text(a)));
            }
        }
        if r.deferred {
            s.push_str(" DEFERRABLE INITIALLY DEFERRED");
        }
        items.push(s);
    }
    let mut tail = Vec::new();
    if def.more.without_rowid {
        tail.push("WITHOUT ROWID");
    }
    if def.more.strict {
        tail.push("STRICT");
    }
    let tail = if tail.is_empty() { String::new() } else { format!(" {}", tail.join(", ")) };
    format!("CREATE TABLE {} ({}){tail}", ident(&def.name), items.join(", "))
}

fn part_text(def: &TableDef, column: u32) -> String {
    if column >= EXPR {
        return def.more.parts.get((column - EXPR) as usize).cloned().unwrap_or_default();
    }
    ident(&def.columns[column as usize].name)
}

pub fn index_sql(def: &TableDef, ix: &IndexDef) -> String {
    let more = def.more.indexes.get(&ix.id);
    if let Some(sql) = more.and_then(|m| m.sql.as_ref()) {
        return sql.clone();
    }
    let desc = |i: usize| more.is_some_and(|m| m.desc.get(i) == Some(&true));
    let parts: Vec<String> = ix.columns.iter().enumerate().map(|(i, &c)| format!("{}{}", part_text(def, c), if desc(i) { " DESC" } else { "" })).collect();
    let filter = more.and_then(|m| m.filter.as_ref()).map_or(String::new(), |f| format!(" WHERE {f}"));
    format!("CREATE {}INDEX {} ON {} ({}){filter}", if ix.unique { "UNIQUE " } else { "" }, ident(&ix.name), ident(&def.name), parts.join(", "))
}

// ---- what there is ----

pub const MASTER: [&str; 5] = ["type", "name", "tbl_name", "rootpage", "sql"];

/// The name of the index a key that is no row number has in the lists: SQLite keeps one, here
/// the table itself is in that order.
fn key_index(def: &TableDef) -> Option<String> {
    (!def.int_key()).then(|| format!("sqlite_autoindex_{}_{}", def.name, def.more.pk_after + 1))
}

/// Kept among the settings of the file once an AUTOINCREMENT table was made: SQLite's table
/// `sqlite_sequence` is there from then on, also when there is none any more.
const SEQUENCE_MADE: &str = "sqlite_sequence";

/// That `sqlite_sequence` is there from now on, for a table of the file with AUTOINCREMENT.
fn sequence_made(ov: &mut Overlay, def: &TableDef) -> Result<()> {
    if def.more.autoincrement && !def.is_temp() && !ov.catalog.settings.contains_key(SEQUENCE_MADE) {
        ov.set_setting(SEQUENCE_MADE, 1)?;
    }
    Ok(())
}

/// The rows of `sqlite_master`: the tables and the indexes in the order they were made, then
/// the views and the triggers. With `temp` those of `sqlite_temp_master`: what is temporary
/// (and only that).
pub fn master(cx: &Ctx, temp: bool) -> Result<Vec<Row>> {
    let catalog = cx.view().catalog();
    let text = |s: &str| Value::Text(s.to_string());
    let mut made: Vec<(u32, u32, Row)> = Vec::new();
    for def in catalog.tables.values().filter(|t| t.is_temp() == temp) {
        made.push((def.id, 0, vec![text("table"), text(&def.name), text(&def.name), Value::Int(def.id as i64), Value::Text(table_sql(def))]));
        if let (Some(name), false) = (key_index(def), def.more.without_rowid) {
            made.push((def.id, 1, vec![text("index"), Value::Text(name), text(&def.name), Value::Int(def.id as i64), Value::Null]));
        }
        for ix in &def.indexes {
            let constraint = def.more.indexes.get(&ix.id).is_some_and(|m| m.constraint);
            let sql = if constraint { Value::Null } else { Value::Text(index_sql(def, ix)) };
            made.push((ix.id, 2, vec![text("index"), text(&ix.name), text(&def.name), Value::Int(ix.id as i64), sql]));
        }
    }
    made.sort_by_key(|(id, n, _)| (*id, *n));
    let mut rows: Vec<Row> = made.into_iter().map(|(.., r)| r).collect();
    if catalog.tables.values().any(|t| t.more.autoincrement && t.is_temp() == temp) || (!temp && catalog.settings.contains_key(SEQUENCE_MADE)) {
        rows.push(vec![text("table"), text("sqlite_sequence"), text("sqlite_sequence"), Value::Int(0), text("CREATE TABLE sqlite_sequence(name,seq)")]);
    }
    for v in catalog.objects(ObjectKind::View).into_iter().filter(|v| v.temp == temp) {
        rows.push(vec![text("view"), text(&v.name), text(&v.name), Value::Int(0), text(&v.sql)]);
    }
    for t in catalog.objects(ObjectKind::Trigger).into_iter().filter(|t| t.temp == temp) {
        rows.push(vec![text("trigger"), text(&t.name), text(&t.table), Value::Int(0), text(&t.sql)]);
    }
    Ok(rows)
}

/// The rows of `sqlite_sequence`: the highest number each AUTOINCREMENT table ever gave.
pub fn sequence(cx: &Ctx) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for def in cx.view().catalog().tables.values().filter(|t| t.more.autoincrement) {
        let seq = cx.view().sequence(def.id)?;
        if seq > 0 {
            rows.push(vec![Value::Text(def.name.clone()), Value::Int(seq)]);
        }
    }
    Ok(rows)
}

// ---- PRAGMA ----

/// The PRAGMAs that are lists, which can be read as `pragma_table_info('t')` too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pragma {
    TableInfo,
    TableXinfo,
    TableList,
    IndexList,
    IndexInfo,
    IndexXinfo,
    ForeignKeyList,
    ForeignKeyCheck,
    DatabaseList,
    CollationList,
}

const LISTS: [(&str, Pragma, &[&str]); 10] = [
    ("table_info", Pragma::TableInfo, &["cid", "name", "type", "notnull", "dflt_value", "pk"]),
    ("table_xinfo", Pragma::TableXinfo, &["cid", "name", "type", "notnull", "dflt_value", "pk", "hidden"]),
    ("table_list", Pragma::TableList, &["schema", "name", "type", "ncol", "wr", "strict"]),
    ("index_list", Pragma::IndexList, &["seq", "name", "unique", "origin", "partial"]),
    ("index_info", Pragma::IndexInfo, &["seqno", "cid", "name"]),
    ("index_xinfo", Pragma::IndexXinfo, &["seqno", "cid", "name", "desc", "coll", "key"]),
    ("foreign_key_list", Pragma::ForeignKeyList, &["id", "seq", "table", "from", "to", "on_update", "on_delete", "match"]),
    ("foreign_key_check", Pragma::ForeignKeyCheck, &["table", "rowid", "parent", "fkid"]),
    ("database_list", Pragma::DatabaseList, &["seq", "name", "file"]),
    ("collation_list", Pragma::CollationList, &["seq", "name"]),
];

impl Pragma {
    pub fn by_name(name: &str) -> Option<Pragma> {
        LISTS.iter().find(|(n, ..)| *n == name).map(|(_, p, _)| *p)
    }

    pub fn columns(self) -> &'static [&'static str] {
        LISTS.iter().find(|(_, p, _)| *p == self).map_or(&[], |(.., c)| c)
    }

    pub fn rows(self, cx: &Ctx, arg: Option<&Value>) -> Result<Vec<Row>> {
        let catalog = cx.view().catalog();
        let name = arg.and_then(eval::plain_text).map(|t| t.into_owned());
        let int = |i: usize| Value::Int(i as i64);
        let flag = |b: bool| Value::Int(b as i64);
        let text = |s: &str| Value::Text(s.to_string());
        let mut out = Vec::new();
        match self {
            Pragma::TableInfo | Pragma::TableXinfo => {
                let Some(name) = name else { return Ok(out) };
                if let Some(def) = catalog.get(&name) {
                    let listed = def.live().filter(|(_, c)| self == Pragma::TableXinfo || c.more.generated.is_none());
                    for (place, (i, c)) in listed.enumerate() {
                        let pk = def.pk.iter().position(|&p| p == i as u32).map_or(0, |p| p + 1);
                        // (the key of a WITHOUT ROWID table takes no NULL, whatever it says)
                        let not_null = c.not_null || (pk > 0 && def.more.without_rowid);
                        let default = default_text(c).map(|d| bare_default(&d).to_string());
                        let mut row = vec![int(place), text(&c.name), Value::Text(type_text(c)), flag(not_null), default.map_or(Value::Null, Value::Text), int(pk)];
                        if self == Pragma::TableXinfo {
                            row.push(int(match c.more.generated {
                                None => 0,
                                Some((_, false)) => 2,
                                Some((_, true)) => 3,
                            }));
                        }
                        out.push(row);
                    }
                } else if let Some(v) = catalog.view(&name) {
                    let (q, columns) = v.view()?;
                    let plan = Binder::new(cx).query(&q)?;
                    let names = columns.unwrap_or_else(|| exec::unique(plan.names.iter().map(String::as_str)));
                    for (i, (n, ty)) in names.iter().zip(plan.types()).enumerate() {
                        let ty = ty.map_or(String::new(), |t| if t == Type::Any { String::new() } else { t.name() });
                        let mut row = vec![int(i), text(n), Value::Text(ty), int(0), Value::Null, int(0)];
                        if self == Pragma::TableXinfo {
                            row.push(int(0));
                        }
                        out.push(row);
                    }
                } else if ["sqlite_master", "sqlite_schema", "sqlite_temp_master", "sqlite_temp_schema"].iter().any(|m| same_name(m, &name)) {
                    for (i, n) in MASTER.iter().enumerate() {
                        out.push(vec![int(i), text(n), text(if *n == "rootpage" { "INT" } else { "TEXT" }), int(0), Value::Null, int(0)]);
                        if self == Pragma::TableXinfo {
                            out.last_mut().expect("just pushed").push(int(0));
                        }
                    }
                }
            }
            Pragma::TableList => {
                let wanted = |n: &str| name.as_ref().is_none_or(|w| same_name(w, n));
                for def in catalog.tables.values().filter(|t| wanted(&t.name)) {
                    out.push(vec![text(if def.is_temp() { "temp" } else { "main" }), text(&def.name), text("table"), int(def.live().count()), flag(def.more.without_rowid), flag(def.more.strict)]);
                }
                for v in catalog.views.values().filter(|v| wanted(&v.name)) {
                    let columns = probe_view(cx, v).unwrap_or(0);
                    out.push(vec![text(if v.temp { "temp" } else { "main" }), text(&v.name), text("view"), int(columns), int(0), int(0)]);
                }
                if wanted("sqlite_schema") {
                    out.push(vec![text("main"), text("sqlite_schema"), text("table"), int(5), int(0), int(0)]);
                }
                // (SQLite lists the temporary schema's own table when no name is asked for)
                if name.is_none() {
                    out.push(vec![text("temp"), text("sqlite_temp_schema"), text("table"), int(5), int(0), int(0)]);
                }
            }
            Pragma::IndexList => {
                let Some(def) = name.and_then(|n| catalog.get(&n).cloned()) else { return Ok(out) };
                // the indexes as they were made (the key's among those of the constraints),
                // each put in front of those before it as SQLite lists them, but one that
                // REPLACEs on a conflict behind all that do not
                let key = (None, def.more.pk_fails == Some(OnFail::Replace));
                let (mut made, mut placed, mut constraints) = (Vec::new(), key_index(&def).is_none(), 0);
                for ix in &def.indexes {
                    let more = def.more.indexes.get(&ix.id);
                    let constraint = more.is_some_and(|m| m.constraint);
                    if !placed && (!constraint || constraints == def.more.pk_after) {
                        made.push(key);
                        placed = true;
                    }
                    constraints += constraint as u32;
                    made.push((Some(ix), more.is_some_and(|m| m.fails == Some(OnFail::Replace))));
                }
                if !placed {
                    made.push(key);
                }
                let mut listed: Vec<(Option<&IndexDef>, bool)> = Vec::new();
                for (ix, replace) in made {
                    let at = if replace { listed.iter().position(|(_, r)| *r).unwrap_or(listed.len()) } else { 0 };
                    listed.insert(at, (ix, replace));
                }
                for (ix, _) in listed {
                    let Some(ix) = ix else {
                        out.push(vec![int(out.len()), Value::Text(key_index(&def).unwrap_or_default()), int(1), text("pk"), int(0)]);
                        continue;
                    };
                    let more = def.more.indexes.get(&ix.id);
                    let origin = if more.is_some_and(|m| m.constraint) { "u" } else { "c" };
                    out.push(vec![int(out.len()), text(&ix.name), flag(ix.unique), text(origin), flag(more.is_some_and(|m| m.filter.is_some()))]);
                }
            }
            Pragma::IndexInfo | Pragma::IndexXinfo => {
                let Some(name) = name else { return Ok(out) };
                let found = catalog.index_owner(&name).map(|(t, ix)| (t.clone(), ix.columns.clone(), Some(ix.id)));
                let found = found.or_else(|| catalog.tables.values().find(|t| key_index(t).is_some_and(|n| same_name(&n, &name))).map(|t| (t.clone(), t.pk.clone(), None)));
                let Some((def, columns, id)) = found else { return Ok(out) };
                // (an expression that is a column with a COLLATE names the column)
                let column = |c: u32| if c >= EXPR { def.more.parts.get((c - EXPR) as usize).and_then(|p| collated_column(&def, p)).unwrap_or(c) } else { c };
                let place = |c: u32| def.live().position(|(i, _)| i as u32 == column(c)).map_or(Value::Int(-2), |p| Value::Int(p as i64));
                let name_of = |c: u32| def.columns.get(column(c) as usize).map_or(Value::Null, |c| Value::Text(c.name.clone()));
                let coll = |c: u32| text(if def.key_as(c).fold { "NOCASE" } else { "BINARY" });
                for (i, &c) in columns.iter().enumerate() {
                    let mut row = vec![int(i), place(c), name_of(c)];
                    if self == Pragma::IndexXinfo {
                        let desc = id.and_then(|id| def.more.indexes.get(&id)).is_some_and(|m| m.desc.get(i) == Some(&true));
                        row.extend([flag(desc), coll(c), int(1)]);
                    }
                    out.push(row);
                }
                if self == Pragma::IndexXinfo {
                    // the key of the row stands behind the columns: its number, or the
                    // columns of the key of a WITHOUT ROWID table
                    if !def.more.without_rowid || id.is_none() {
                        out.push(vec![int(out.len()), Value::Int(-1), Value::Null, int(0), text("BINARY"), int(0)]);
                    } else {
                        for &c in def.pk.iter().filter(|c| !columns.contains(c)) {
                            out.push(vec![int(out.len()), place(c), name_of(c), int(0), coll(c), int(0)]);
                        }
                    }
                }
            }
            Pragma::ForeignKeyList => {
                let Some(def) = name.and_then(|n| catalog.get(&n).cloned()) else { return Ok(out) };
                for (id, r) in def.more.references.iter().rev().enumerate() {
                    for (seq, &c) in r.columns.iter().enumerate() {
                        out.push(vec![
                            int(id),
                            int(seq),
                            text(&r.table),
                            text(&def.columns[c as usize].name),
                            r.parent.get(seq).map_or(Value::Null, |p| text(p)),
                            text(action_text(r.on_update)),
                            text(action_text(r.on_delete)),
                            text("NONE"),
                        ]);
                    }
                }
            }
            Pragma::ForeignKeyCheck => out = write::broken_references(cx.view(), name.as_deref())?,
            Pragma::DatabaseList => out.push(vec![int(0), text("main"), Value::Text(cx.db().file_name())]),
            Pragma::CollationList => out.extend([vec![int(0), text("RTRIM")], vec![int(1), text("NOCASE")], vec![int(2), text("BINARY")]]),
        }
        Ok(out)
    }
}

/// `ON`, `yes`, `1`: whether a setting is turned on by this value.
fn turned_on(v: &Value) -> bool {
    match v {
        Value::Text(t) => ["on", "yes", "true", "full", "extra", "1"].iter().any(|w| t.eq_ignore_ascii_case(w)),
        Value::Int(i) => *i != 0,
        Value::Bool(b) => *b,
        _ => false,
    }
}

/// The settings of a connection a PRAGMA reads and changes.
fn setting<'s>(s: &'s mut Settings, name: &str) -> Option<&'s mut bool> {
    Some(match name {
        "foreign_keys" => &mut s.foreign_keys,
        "recursive_triggers" => &mut s.recursive_triggers,
        "defer_foreign_keys" => &mut s.defer_foreign_keys,
        "query_only" => &mut s.query_only,
        _ => return None,
    })
}

/// What a PRAGMA that is neither a list nor a setting of the file does. One that is not known
/// returns nothing, as in SQLite, unless it would change what statements answer.
pub fn pragma(db: &Database, name: &str, value: Option<&Value>) -> Result<Rows> {
    let one = |v: Value| Ok(Rows::one(&[name], vec![v]));
    let mut s = super::settings();
    if let Some(at) = setting(&mut s, name) {
        let Some(v) = value else { return one(Value::Int(*at as i64)) };
        // (no effect within a transaction: the rows written so far were judged by the old)
        if name != "foreign_keys" || !db.in_transaction() {
            *at = turned_on(v);
            super::set_settings(s);
        }
        return Ok(Rows::default());
    }
    let storage = || db.status().storage;
    match name {
        "journal_mode" => one(Value::Text(if db.in_memory() { "memory" } else { "wal" }.into())),
        "synchronous" if value.is_none() => one(Value::Int(2)),
        "encoding" if value.is_none() => one(Value::Text("UTF-8".into())),
        "page_size" if value.is_none() => one(Value::Int(crate::store::PAGE as i64)),
        "page_count" => one(Value::Int(storage().pages as i64)),
        "freelist_count" => one(Value::Int(storage().pages.saturating_sub(storage().used_pages) as i64)),
        "cache_size" if value.is_none() => one(Value::Int(storage().memory_budget.map_or(-(1 << 30), |b| -((b / 1024) as i64)))),
        "auto_vacuum" | "temp_store" | "mmap_size" | "read_uncommitted" | "secure_delete" | "cell_size_check" | "locking_mode" | "wal_autocheckpoint" | "max_page_count" | "legacy_alter_table" | "writable_schema"
            if value.is_none() =>
        {
            one(match name {
                "locking_mode" => Value::Text("normal".into()),
                "max_page_count" => Value::Int(u32::MAX as i64),
                "wal_autocheckpoint" => Value::Int(1000),
                _ => Value::Int(0),
            })
        }
        "busy_timeout" => {
            if let Some(Value::Int(ms)) = value {
                db.set_busy_timeout(std::time::Duration::from_millis((*ms).max(0) as u64));
            }
            Ok(Rows::one(&["timeout"], vec![Value::Int(db.busy_timeout().as_millis() as i64)]))
        }
        "data_version" | "schema_version" if value.is_none() => one(Value::Int(db.status().csn as i64)),
        "integrity_check" | "quick_check" => match db.check() {
            Ok(_) => one(Value::Text("ok".into())),
            Err(e @ Error::Corrupt(..)) => one(Value::Text(e.to_string())),
            Err(e) => Err(e),
        },
        "wal_checkpoint" => {
            let busy = !db.in_transaction() && db.checkpoint().is_err();
            Ok(Rows::one(&["busy", "log", "checkpointed"], vec![Value::Int(busy as i64), Value::Int(0), Value::Int(0)]))
        }
        "incremental_vacuum" => {
            db.vacuum()?;
            Ok(Rows::default())
        }
        "compile_options" => Ok(Rows { columns: vec![name.to_string()], ..Rows::default() }),
        "case_sensitive_like" if value.is_some_and(turned_on) => Err(err("PRAGMA case_sensitive_like is not supported; GLOB tells large letters from small ones")),
        "encoding" if value.is_some_and(|v| !matches!(v, Value::Text(t) if t.to_ascii_uppercase().starts_with("UTF-8") || t.eq_ignore_ascii_case("utf8"))) => Err(err("the text of a database is UTF-8")),
        _ => Ok(Rows::default()),
    }
}

/// `PRAGMA user_version` and its like: numbers a program keeps in the file.
pub fn stored_setting(cx: &Ctx, name: &str) -> Rows {
    Rows::one(&[name], vec![Value::Int(cx.view().catalog().settings.get(name).copied().unwrap_or(0))])
}

pub fn store_setting(ov: &mut Overlay, name: &str, value: &Value) -> Result<Rows> {
    let n = match value {
        Value::Int(i) => *i as i32 as i64,
        Value::Text(t) => t.parse::<i64>().unwrap_or(0) as i32 as i64,
        _ => 0,
    };
    ov.set_setting(name, n)?;
    Ok(Rows::default())
}

/// `UPDATE sqlite_sequence SET seq = ...` and its like: set the highest number an
/// AUTOINCREMENT table has given.
pub fn set_sequence(st: &State, ov: &mut Overlay, name: &str, seq: i64) -> Result<()> {
    if let Some(def) = ov.catalog.get(name).filter(|t| t.more.autoincrement).cloned() {
        let top = View { base: &st.tables, overlay: Some(&*ov) }.top(def.id)?;
        ov.set_next(&def, seq.max(top.unwrap_or(0)).max(0).saturating_add(1));
    }
    Ok(())
}

/// The list rows of a PRAGMA statement.
pub fn list(cx: &Ctx, p: Pragma, value: Option<&Value>) -> Result<Rows> {
    Ok(rows_of(p.columns().iter().map(|c| c.to_string()).collect(), p.rows(cx, value)?))
}
