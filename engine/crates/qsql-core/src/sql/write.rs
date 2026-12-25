//! The statements that change rows: INSERT, UPDATE and DELETE, with what a table declares
//! about its rows, the triggers on it and the references between tables.
//!
//! A statement first reads everything it needs (the rows to insert, the rows it found, the
//! new values), then changes the transaction's overlay. Where no trigger asks for the changes
//! one by one, the rows an UPDATE moves all leave before any of them arrives, so that rows may
//! take each other's keys.
//!
//! References: a row written without the row it refers to, and a row that goes or changes its
//! key while others may refer to it, are noted (`Owed`) and looked at when the statement is
//! over, or when the transaction is for a DEFERRABLE INITIALLY DEFERRED one. What CASCADE, SET
//! NULL and SET DEFAULT ask for is done from a list, one table after the other, so a chain of
//! any length takes no more stack than one of two.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Bound;
use std::sync::{Arc, Weak};

use super::eval::{err, truth};
use super::exec::{self, key_value, row_width, rows_of, same_name, Binder, Ctx, Env, KeptPlan, KeyVal, Outer, PSelect, Plan, Row, B};
use super::parse::{self, Action, Body, Delete, Event, Expr, From, Insert, Item, Join, OnFail, Query, Select, Source, Stmt, Timing, TriggerSpec, Update};
use super::{schema, settings, Rows, Settings};
use crate::db::Core as Database;
use crate::error::{Error, Result};
use crate::state::State;
use crate::table::{rowid_key, ColumnDef, IndexDef, ObjectDef, ObjectKind, Overlay, Owed, Reference, TableDef, View, EXPR};
use crate::value::{encode_key_as, encode_row, key_int, key_prefix_len, HKey, Type, Value, K_END};

/// What is written to as if it were a table: the counters of the AUTOINCREMENT tables.
const SEQUENCE: &str = "sqlite_sequence";

/// How many triggers may run inside each other.
const TRIGGERS_DEEP: usize = 64;

pub struct Writer<'a> {
    db: &'a Database,
    st: &'a State,
    ov: &'a mut Overlay,
    params: &'a [Value],
    session: Settings,
    /// The triggers that run, the innermost last.
    running: Vec<String>,
    /// What the statement that set a trigger off does about a conflict holds for the
    /// statements of the trigger.
    inherited: Option<OnFail>,
    /// References to look at when the statement is over.
    owed: Vec<Owed>,
    /// What the rows that refer to others that went have to go through.
    work: VecDeque<Work>,
    working: bool,
    /// Rows changed by triggers and by references.
    beside: usize,
    /// Nobody reads what the statement returns but how many rows it changed (one run of
    /// many, `Database::sql_many`): no row is made to say so.
    counted: bool,
}

/// Rows of `child` whose reference number `reference` names one of these keys: what is done
/// with them. `new`: the keys' new values, when they changed.
struct Work {
    child: u32,
    reference: usize,
    action: Action,
    keys: Vec<(Vec<Value>, Option<Vec<Value>>)>,
}

/// The triggers a statement sets off on one table. (They belong to the catalog: the plan of a
/// statement in a trigger may name the trigger itself.)
#[derive(Clone, Default)]
struct Fires {
    before: Vec<Weak<ObjectDef>>,
    after: Vec<Weak<ObjectDef>>,
    instead: Vec<Weak<ObjectDef>>,
}

impl Fires {
    fn none(&self) -> bool {
        self.before.is_empty() && self.after.is_empty()
    }
}

/// What an INSERT does, apart from the values of its parameters.
struct InsertPlan {
    def: Arc<TableDef>,
    view: bool,
    /// The column each value goes to.
    positions: Vec<usize>,
    source: Option<Arc<Plan>>,
    upserts: Vec<Upsert>,
    returning: Returning,
    fires: Fires,
    /// A row of the columns' defaults, and the columns whose defaults are computed for each.
    blank: Row,
    computed: Vec<usize>,
}

struct UpdatePlan {
    def: Arc<TableDef>,
    /// The columns that are set.
    cols: Vec<usize>,
    reads: Reads,
    returning: Returning,
    fires: Fires,
}

struct DeletePlan {
    def: Arc<TableDef>,
    reads: Reads,
    returning: Returning,
    fires: Fires,
}

/// What an UPDATE or a DELETE reads.
enum Reads {
    /// The rows of the table that pass the condition, and expressions over them.
    Table(PSelect, Vec<B>),
    /// The columns of the view, then the expressions.
    View(Arc<Plan>),
}

impl Reads {
    fn view(cx: &Ctx, with: &[parse::Cte], select: Select) -> Result<Reads> {
        let mut b = Binder::new(cx);
        b.with(with);
        Ok(Reads::View(Arc::new(b.query(&Query::of(Body::Select(Box::new(select))))?)))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum What<'e> {
    Insert,
    Delete,
    /// Of these columns.
    Update(&'e [usize]),
}

/// What two rows cannot have in common.
#[derive(Clone, Copy, PartialEq)]
enum Unique {
    Key,
    /// By its place among the table's indexes.
    Index(usize),
}

/// An ON CONFLICT clause, bound.
struct Upsert {
    /// None: any of them.
    target: Option<Unique>,
    update: Option<(Vec<usize>, Vec<B>, Option<B>)>,
}

impl Upsert {
    /// Whether the INSERT can come to this clause at all: SQLite prepares its UPDATE (the
    /// triggers of that, and what they name) only then.
    fn met(&self, def: &TableDef, numbered: bool) -> bool {
        match self.target {
            Some(Unique::Key) => numbered,
            Some(Unique::Index(_)) => true,
            None => numbered || def.indexes.iter().any(|ix| ix.unique),
        }
    }
}

/// The ON CONFLICT clauses an INSERT can come to: of several about one key, the first.
fn reached<'a>(def: &'a TableDef, upserts: &'a [Upsert], numbered: bool) -> impl Iterator<Item = &'a Upsert> {
    upserts.iter().enumerate().filter(move |(i, u)| u.met(def, numbered) && !upserts[..*i].iter().any(|first| first.target == u.target)).map(|(_, u)| u)
}

/// Whether an INSERT says what its rows are found by: always, but for `rowid` and an INTEGER
/// PRIMARY KEY, which the table gives when the statement names no such column. Then no row
/// is met by that key, and SQLite prepares nothing for the case: neither the DELETE of OR
/// REPLACE nor the UPDATE of an ON CONFLICT on it.
fn names_its_key(def: &TableDef, positions: &[usize], values: bool) -> bool {
    !def.int_key() || (values && positions.contains(&def.pk.first().map_or(def.columns.len(), |&c| c as usize)))
}

/// A row that changes: its key, what it is, what it becomes.
struct Change {
    key: Vec<u8>,
    old: Row,
    new: Row,
}

fn failed(what: String) -> Error {
    Error::Constraint(what)
}

/// Run a statement that changes rows.
pub fn execute(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], stmt: &Stmt, kept: &KeptPlan) -> Result<Rows> {
    execute_as(db, st, ov, params, stmt, kept, false)
}

/// `execute` for a caller that reads `Rows::changes` and nothing else of the answer.
pub fn execute_counted(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], stmt: &Stmt, kept: &KeptPlan) -> Result<Rows> {
    execute_as(db, st, ov, params, stmt, kept, true)
}

fn execute_as(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], stmt: &Stmt, kept: &KeptPlan, counted: bool) -> Result<Rows> {
    let mut w = Writer::new(db, st, ov, params);
    w.counted = counted;
    let out = w.run(stmt, None, kept);
    // (of INSERT OR FAIL the rows before the one that failed stay: what they refer to has to
    // be there as well)
    if out.is_ok() || w.ov.after == Some(OnFail::Fail) {
        w.finish()?;
    }
    out
}

/// Delete the rows of a table that is dropped, for what refers to them.
pub fn empty(db: &Database, st: &State, ov: &mut Overlay, def: &Arc<TableDef>) -> Result<()> {
    let mut w = Writer::new(db, st, ov, &[]);
    // (of the references of the table and to it nothing is looked at, but what they ask of
    // the rows that refer to its rows is prepared, as SQLite does)
    if w.session.foreign_keys {
        let referring: Vec<(Arc<TableDef>, usize)> = w.referencing(def)?.into_iter().map(|(t, i, _)| (t, i)).collect();
        let referring: Vec<(&Arc<TableDef>, &Reference)> = referring.iter().map(|(t, i)| (t, &t.more.references[*i])).collect();
        w.actions(def, What::Delete, &referring, &mut Vec::new())?;
    }
    if w.referencing(def)?.iter().all(|(child, ..)| child.id == def.id) {
        return Ok(());
    }
    let mut rows = Vec::new();
    w.view().scan(def.id, Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
        rows.push((k.to_vec(), def.decode_ref(&r, usize::MAX)?));
        Ok(true)
    })?;
    for (key, old) in &rows {
        w.ov.delete(def, key.clone(), old)?;
    }
    w.left(def, rows.iter().map(|(_, old)| (old, None)))?;
    w.finish()
}

impl<'a> Writer<'a> {
    fn new(db: &'a Database, st: &'a State, ov: &'a mut Overlay, params: &'a [Value]) -> Self {
        Writer { db, st, ov, params, session: settings(), running: Vec::new(), inherited: None, owed: Vec::new(), work: VecDeque::new(), working: false, beside: 0, counted: false }
    }

    fn view(&self) -> View<'_> {
        View { base: &self.st.tables, overlay: Some(&*self.ov) }
    }

    fn cx<'b>(&'b self, outer: Option<Outer<'b>>) -> Ctx<'b> {
        Ctx::new(self.db, self.st, self.view(), self.params).around(outer)
    }

    fn run(&mut self, stmt: &Stmt, outer: Option<Outer<'_>>, kept: &KeptPlan) -> Result<Rows> {
        match stmt {
            Stmt::Insert(i) => self.insert(i, outer, kept),
            Stmt::Update(u) => self.update(u, outer, kept),
            Stmt::Delete(d) => self.delete(d, outer, kept),
            Stmt::Query(q) => exec::query(&self.cx(outer), q, kept),
            _ => Err(err("a trigger runs INSERT, UPDATE, DELETE and SELECT")),
        }
    }

    /// What is left to do when the statement is over. If that fails the statement's changes
    /// are taken back, but for those before a RAISE(FAIL) of a trigger that a CASCADE and the
    /// like set off (`Overlay::after` says which).
    fn finish(&mut self) -> Result<()> {
        // (most statements leave nothing: no row that refers to another, none to follow)
        if self.work.is_empty() && self.owed.is_empty() {
            if self.beside != 0 {
                super::eval::changed_beside(self.beside);
            }
            return Ok(());
        }
        let after = self.ov.after.take();
        self.drain()?;
        self.ov.after = after;
        let owed = std::mem::take(&mut self.owed);
        if let Err(e) = check(self.view(), &owed) {
            self.ov.after = None;
            return Err(e);
        }
        super::eval::changed_beside(self.beside);
        Ok(())
    }

    /// The table a statement changes; a view comes as a table of its columns (true).
    fn place(&self, name: &str, outer: Option<Outer<'_>>) -> Result<(Arc<TableDef>, bool)> {
        let catalog = self.view().catalog();
        if let Some(def) = catalog.get(name) {
            return Ok((def.clone(), false));
        }
        let name = match catalog.view(name) {
            Some(v) => &v.name,
            None if same_name(name, SEQUENCE) => SEQUENCE,
            None => {
                let fixed = name.get(..7).is_some_and(|n| same_name(n, "sqlite_"));
                return Err(err(if fixed { format!("table {name} may not be modified") } else { format!("no such table: {name}") }));
            }
        };
        let star = Select { items: vec![Item::Star(None)], from: vec![From::table(name, None)], ..Select::default() };
        let cx = self.cx(outer);
        let plan = Binder::new(&cx).query(&Query::of(Body::Select(Box::new(star))))?;
        let mut def = TableDef::named(name);
        def.columns = plan.names.iter().map(|n| ColumnDef { name: n.clone(), ty: Type::Any, not_null: false, default: None, more: Default::default() }).collect();
        Ok((Arc::new(def), true))
    }

    // ---- triggers ----

    /// The triggers on a table (or view) for what happens to its rows, the latest first: the
    /// order SQLite runs them in. Those that run already are left out (`idle`).
    fn fires(&self, def: &TableDef, what: What<'_>) -> Result<Fires> {
        Ok(self.idle(&self.all_fires(def, what)?).into_owned())
    }

    fn all_fires(&self, def: &TableDef, what: What<'_>) -> Result<Fires> {
        let mut out = Fires::default();
        if self.ov.catalog.triggers.is_empty() {
            return Ok(out);
        }
        for t in self.ov.catalog.objects(ObjectKind::Trigger).into_iter().rev().filter(|t| same_name(&t.table, &def.name)) {
            let stmt = t.statement()?;
            let Stmt::CreateTrigger(spec) = &*stmt else { return Err(err(format!("trigger {}: its text is no trigger", t.name))) };
            let hit = match (&spec.event, what) {
                (Event::Insert, What::Insert) | (Event::Delete, What::Delete) => true,
                (Event::Update(of), What::Update(cols)) => of.is_empty() || of.iter().any(|c| def.col(c).is_some_and(|i| cols.contains(&i))),
                _ => false,
            };
            if hit {
                let list = match spec.timing {
                    Timing::Before => &mut out.before,
                    Timing::After => &mut out.after,
                    Timing::Instead => &mut out.instead,
                };
                list.push(Arc::downgrade(&t));
            }
        }
        Ok(out)
    }

    /// Bind what the triggers a statement may set off do, as SQLite prepares them with the
    /// statement: one that names a table or a column that is not there fails the statement
    /// before it changes anything, whether the trigger would run or not.
    fn prepared(&self, def: &TableDef, fires: &Fires, what: What<'_>) -> Result<()> {
        if fires.none() && fires.instead.is_empty() {
            return Ok(());
        }
        let row = vec![Value::Null; 2 * row_width(def)];
        let outer = Outer { def, row: &row, old: what != What::Insert, new: what != What::Delete };
        for t in fires.before.iter().chain(&fires.after).chain(&fires.instead).filter_map(Weak::upgrade) {
            let stmt = t.statement()?;
            let Stmt::CreateTrigger(spec) = &*stmt else { continue };
            probe(&self.cx(Some(outer)), spec).map_err(|e| schema::in_schema(e, t.temp))?;
        }
        Ok(())
    }

    /// Without `PRAGMA recursive_triggers` a trigger does not set itself off.
    fn idle<'f>(&self, fires: &'f Fires) -> Cow<'f, Fires> {
        if self.session.recursive_triggers || self.running.is_empty() || (fires.none() && fires.instead.is_empty()) {
            return Cow::Borrowed(fires);
        }
        let rest = |list: &[Weak<ObjectDef>]| list.iter().filter(|t| !t.upgrade().is_some_and(|t| self.running.contains(&t.name))).cloned().collect();
        Cow::Owned(Fires { before: rest(&fires.before), after: rest(&fires.after), instead: rest(&fires.instead) })
    }

    /// Run triggers for one row. False: one of them said to leave the row (`RAISE(IGNORE)`).
    fn fire(&mut self, triggers: &[Weak<ObjectDef>], def: &TableDef, old: Option<&[Value]>, new: Option<&[Value]>, or: Option<OnFail>) -> Result<bool> {
        if triggers.is_empty() {
            return Ok(true);
        }
        if self.running.len() >= TRIGGERS_DEEP {
            return Err(err("too many levels of trigger recursion"));
        }
        let width = row_width(def);
        let mut row: Row = Vec::with_capacity(2 * width);
        for side in [old, new] {
            row.extend(side.unwrap_or_default().iter().cloned());
            let at = row.len().next_multiple_of(width.max(1)).max(if row.is_empty() { width } else { 0 });
            row.resize(at, Value::Null);
        }
        let outer = Outer { def, row: &row, old: old.is_some(), new: new.is_some() };
        // a trigger has no parameters, and what it inserts is not what its statement inserted
        let params = std::mem::take(&mut self.params);
        let (counts, inherited) = (super::eval::changes(), self.inherited);
        self.inherited = or;
        let mut go = Ok(true);
        for t in triggers {
            let Some(t) = t.upgrade() else { continue };
            go = self.trigger(&t, outer);
            if !matches!(go, Ok(true)) {
                break;
            }
        }
        self.params = params;
        self.inherited = inherited;
        super::eval::set_changes(counts);
        go
    }

    fn trigger(&mut self, def: &ObjectDef, outer: Outer<'_>) -> Result<bool> {
        let stmt = def.statement()?;
        let Stmt::CreateTrigger(spec) = &*stmt else { return Ok(true) };
        let kept = def.kept.get_or_init(|| (0..=spec.body.len()).map(|_| KeptPlan::default()).collect());
        if let Some(when) = &spec.when {
            let cx = self.cx(Some(outer));
            let b = kept[0].get(&cx, || Binder::new(&cx).expr(when))?;
            if !cx.is_true(&b, &cx.root())? {
                return Ok(true);
            }
        }
        self.running.push(spec.name.clone());
        let mut out = Ok(true);
        for (s, kept) in spec.body.iter().zip(&kept[1..]) {
            // what CASCADE and the like ask for after it is done before the next one
            let (work, working) = (std::mem::take(&mut self.work), std::mem::replace(&mut self.working, false));
            let done = self.run(s, Some(outer), kept).and_then(|rows| self.drain().map(|_| rows));
            (self.work, self.working) = (work, working);
            match done {
                Ok(rows) => self.beside += rows.changes.unwrap_or(0) as usize,
                Err(e) => {
                    out = match super::raised() {
                        Some(OnFail::Ignore) => Ok(false),
                        Some(kind @ (OnFail::Fail | OnFail::Rollback)) => {
                            self.ov.after = Some(kind);
                            Err(e)
                        }
                        // (a table its statements name is one of the trigger's schema)
                        _ => Err(schema::in_schema(e, def.temp)),
                    };
                    break;
                }
            }
        }
        self.running.pop();
        out
    }

    /// Change a row of a view: its INSTEAD OF triggers do. (The rows of `sqlite_sequence` are
    /// the counters of the tables.)
    fn instead(&mut self, fires: &Fires, def: &TableDef, old: Option<&[Value]>, new: Option<&[Value]>, or: Option<OnFail>) -> Result<bool> {
        if def.name == SEQUENCE {
            if let Some(Value::Text(table)) = old.map(|o| &o[0]) {
                schema::set_sequence(self.st, self.ov, table, 0)?;
            }
            if let Some([Value::Text(table), seq, ..]) = new {
                let seq = if let Value::Int(i) = Type::Int.store(seq.clone()).unwrap_or(Value::Null) { i } else { 0 };
                schema::set_sequence(self.st, self.ov, table, seq)?;
            }
            return Ok(true);
        }
        if fires.instead.is_empty() {
            return Err(err(format!("cannot modify {} because it is a view", def.name)));
        }
        self.fire(&fires.instead, def, old, new, or)
    }

    // ---- what a table declares ----

    /// The error of a row that breaks a constraint, with what the statement does about it.
    fn fails(&mut self, how: OnFail, what: String) -> Error {
        if matches!(how, OnFail::Fail | OnFail::Rollback) {
            self.ov.after = Some(how);
        }
        failed(what)
    }

    /// NOT NULL and CHECK. False: the row is left out.
    fn declared(&mut self, def: &TableDef, row: &mut [Value], or: Option<OnFail>) -> Result<bool> {
        // (the generated columns last: a default below may change them)
        let must = |generated: bool| def.live().filter(move |(i, c)| (c.not_null || def.pk.contains(&(*i as u32))) && c.more.generated.is_some() == generated);
        let mut replaced = false;
        for (i, c) in must(false).chain(must(true)) {
            if replaced && c.more.generated.is_some() {
                def.compiled()?.generate(def, row)?;
                replaced = false;
            }
            if !row[i].is_null() {
                continue;
            }
            let how = or.or(c.more.null_fails).unwrap_or(OnFail::Abort);
            if how == OnFail::Replace {
                row[i] = def.default_of(i)?;
                if !row[i].is_null() {
                    replaced = true;
                    continue;
                }
            }
            if how == OnFail::Ignore {
                return Ok(false);
            }
            return Err(self.fails(how, format!("NOT NULL constraint failed: {}.{}", def.name, c.name)));
        }
        if replaced && def.columns.iter().any(|c| c.more.generated.is_some()) {
            def.compiled()?.generate(def, row)?;
        }
        if !def.more.checks.is_empty() {
            let compiled = def.compiled()?.clone();
            if let Some(label) = compiled.broken(row)? {
                let how = or.unwrap_or(OnFail::Abort);
                if how == OnFail::Ignore {
                    return Ok(false);
                }
                return Err(self.fails(how, format!("CHECK constraint failed: {label}")));
            }
        }
        Ok(true)
    }

    /// The rows that share something unique with this one: what, and their keys, in the order
    /// SQLite looks for them (the number of the row, then the latest index first). The row
    /// under `own` is the one that becomes this one.
    fn conflicts(&self, def: &TableDef, row: &[Value], key: &[u8], own: Option<&[u8]>) -> Result<Vec<(Unique, Vec<u8>)>> {
        let view = self.view();
        let mut out = Vec::new();
        // (a row number above all the others meets none)
        let above = def.int_key() && key_int(key).is_some_and(|id| view.above_all(def, id));
        let keyed = own != Some(key) && !above && view.with(def.id, key, |_| Ok(()))?.is_some();
        if keyed && def.int_key() {
            out.push((Unique::Key, key.to_vec()));
        }
        // (a key that is no number of a row has its place among them)
        let mut left = def.more.indexes.values().filter(|m| m.constraint).count();
        let mut key_is_due = keyed && !def.int_key();
        for (i, ix) in def.indexes.iter().enumerate().rev().filter(|(_, ix)| ix.unique) {
            let constraint = def.more.indexes.get(&ix.id).is_some_and(|m| m.constraint);
            if key_is_due && constraint && left <= def.more.pk_after as usize {
                out.push((Unique::Key, key.to_vec()));
                key_is_due = false;
            }
            left -= constraint as usize;
            let Some((prefix, false)) = def.index_prefix(ix, row, 0)? else { continue };
            if let Some(pk) = other_in(view, def, ix, &prefix, own)? {
                out.push((Unique::Index(i), pk));
            }
        }
        if key_is_due {
            out.push((Unique::Key, key.to_vec()));
        }
        Ok(out)
    }

    fn how(&self, def: &TableDef, which: Unique, or: Option<OnFail>) -> OnFail {
        let declared = match which {
            Unique::Key => def.more.pk_fails,
            Unique::Index(i) => def.more.indexes.get(&def.indexes[i].id).and_then(|m| m.fails),
        };
        or.or(declared).unwrap_or(OnFail::Abort)
    }

    /// Delete the rows in the way of `row`, which is to lie under `key` (and lies under `own`
    /// now).
    fn replace(&mut self, def: &Arc<TableDef>, keys: Vec<Vec<u8>>, row: &[Value], key: &[u8], own: Option<&[u8]>) -> Result<()> {
        self.resolvable(def, What::Delete, false)?;
        let fires = if self.session.recursive_triggers { self.fires(def, What::Delete)? } else { Fires::default() };
        for key in keys {
            let Some(old) = self.read(def, &key)? else { continue };
            self.delete_row(def, &key, old, &fires, Some(OnFail::Replace))?;
            self.drain()?;
        }
        if !fires.none() {
            // (a trigger may have kept one of them, or put another row there)
            if let Some((which, _)) = self.conflicts(def, row, key, own)?.first() {
                return Err(failed(shared(def, *which)));
            }
        }
        Ok(())
    }

    /// The row under a key as it is now, with its number when the key is that.
    fn read(&self, def: &TableDef, key: &[u8]) -> Result<Option<Row>> {
        let Some(mut row) = self.view().with(def.id, key, |r| def.decode_ref(&r, usize::MAX))? else { return Ok(None) };
        if def.pk.is_empty() {
            row.push(key_int(key).map_or(Value::Null, Value::Int));
        }
        Ok(Some(row))
    }

    fn put(&mut self, def: &TableDef, key: Vec<u8>, old: Option<&[Value]>, row: &[Value]) -> Result<()> {
        let n = def.columns.len();
        self.ov.put(def, key, old, row, encode_row(&row[..n]))
    }

    // ---- INSERT ----

    fn plan_insert(&self, cx: &Ctx, i: &Insert, outer: Option<Outer<'_>>) -> Result<InsertPlan> {
        let (def, view) = self.place(&i.table, outer)?;
        let name = i.alias.as_deref().unwrap_or(&def.name);
        // where each value goes; one past the last column is the number of a row that has no
        // column for it
        let positions: Vec<usize> = match &i.columns {
            Some(cols) => {
                let mut seen = HashSet::new();
                for c in cols {
                    let at = column(&def, c)?;
                    if !seen.insert(at) {
                        return Err(err(format!("column {c} is given twice")));
                    }
                }
                cols.iter().map(|c| column(&def, c)).collect::<Result<_>>()?
            }
            None => def.live().filter(|(_, c)| c.more.generated.is_none()).map(|(i, _)| i).collect(),
        };
        if let Some(c) = positions.iter().filter_map(|&p| def.columns.get(p)).find(|c| c.more.generated.is_some()) {
            return Err(err(format!("cannot INSERT into generated column \"{}\"", c.name)));
        }
        let source = match &i.source {
            Some(q) => {
                let mut b = Binder::new(cx);
                b.with(&i.with);
                let plan = b.query(q)?;
                if plan.names.len() != positions.len() {
                    let (given, wanted) = (plan.names.len(), positions.len());
                    return Err(err(match i.columns.is_none() {
                        true => format!("table {} has {wanted} columns but {given} values were supplied", def.name),
                        false => format!("{given} values for {wanted} columns"),
                    }));
                }
                Some(Arc::new(plan))
            }
            None => None,
        };
        let upserts = i.upserts.iter().map(|u| bind_upsert(cx, &def, name, u)).collect::<Result<Vec<_>>>()?;
        let returning = Returning::bind(cx, &def, name, &i.returning)?;
        let fires = self.all_fires(&def, What::Insert)?;
        self.prepared(&def, &fires, What::Insert)?;
        let numbered = names_its_key(&def, &positions, source.is_some());
        for (cols, ..) in reached(&def, &upserts, numbered).filter_map(|u| u.update.as_ref()) {
            self.prepared(&def, &self.all_fires(&def, What::Update(cols))?, What::Update(cols))?;
        }
        let mut blank: Row = def.columns.iter().map(ColumnDef::default_value).collect();
        blank.resize(row_width(&def), Value::Null);
        let given = |c: &usize| source.is_some() && positions.contains(c);
        let computed: Vec<usize> = if view || !def.columns.iter().any(|c| c.default.is_none() && c.more.default.is_some()) { Vec::new() } else { def.compiled()?.computed_defaults().filter(|c| !given(c)).collect() };
        Ok(InsertPlan { def, view, positions, source, upserts, returning, fires, blank, computed })
    }

    /// The rows an INSERT brings, each with the defaults of what it does not say.
    fn incoming(&self, cx: &Ctx, plan: &InsertPlan) -> Result<Vec<Row>> {
        let placed = |values: &mut dyn Iterator<Item = Result<Value>>| -> Result<Row> {
            let mut row = plan.blank.clone();
            for &p in &plan.positions {
                row[p] = values.next().expect("as many as places")?;
            }
            Ok(row)
        };
        let Some(source) = &plan.source else { return Ok(vec![plan.blank.clone()]) };
        match source.values() {
            Some(rows) => {
                let root = cx.root();
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    out.push(placed(&mut r.iter().map(|b| cx.eval(b, &root)))?);
                }
                Ok(out)
            }
            None => exec::rows_of_plan(cx, source)?.into_iter().map(|r| placed(&mut r.into_iter().map(Ok))).collect(),
        }
    }

    fn insert(&mut self, i: &Insert, outer: Option<Outer<'_>>, kept: &KeptPlan) -> Result<Rows> {
        let or = self.inherited.or(i.or);
        let (plan, incoming) = {
            let cx = self.cx(outer);
            let plan = kept.get(&cx, || self.plan_insert(&cx, i, outer))?;
            let rows = self.incoming(&cx, &plan)?;
            (plan, rows)
        };
        let InsertPlan { def, view, upserts, returning, computed, .. } = &*plan;
        if !*view {
            // (SQLite's statement of several rows, or one under triggers)
            let many = plan.source.as_ref().is_some_and(|p| p.values().is_none_or(|v| v.len() > 1)) || !plan.fires.none() || !self.running.is_empty();
            self.resolvable(def, What::Insert, many)?;
            let numbered = names_its_key(def, &plan.positions, plan.source.is_some());
            if replaces_on_insert(def, or, numbered, upserts) {
                self.replacing(def)?;
            }
            self.resolvable_in(&plan.fires)?;
            for (cols, ..) in reached(def, upserts, numbered).filter_map(|u| u.update.as_ref()) {
                self.resolvable_in(&self.all_fires(def, What::Update(cols))?)?;
            }
        }
        let fires = self.idle(&plan.fires);
        let number = def.int_key().then(|| def.pk.first().map_or(def.columns.len(), |&c| c as usize));
        let (mut count, mut last, mut done) = (0, None, Vec::new());
        let (mut given_out, mut taken) = (None, None);
        for mut row in incoming {
            for &c in computed {
                row[c] = def.default_of(c)?;
            }
            if *view {
                if self.instead(&fires, def, None, Some(&row), or)? {
                    // (what INSTEAD OF triggers write is not counted as the view's rows, as
                    // in SQLite; those of sqlite_sequence are rows of a table there)
                    count += (def.name == SEQUENCE) as usize;
                    returning.keep(&mut done, row);
                }
                continue;
            }
            let next = if def.more.autoincrement { Some(self.view().next_rowid(def.id)?) } else { None };
            let inserted = self.insert_row(def, row, or, &fires, upserts, &mut given_out);
            if let (Err(_), Some(next)) = (&inserted, next) {
                // (the rows before it may stay: OR FAIL)
                self.ov.set_next_rowid(def.id, next);
            }
            let Some((row, new)) = inserted? else { continue };
            count += 1;
            if let (true, Some(Value::Int(id))) = (new, number.map(|c| &row[c])) {
                last = Some(*id);
                taken = taken.max(last);
                super::eval::inserted(*id);
            }
            returning.keep(&mut done, row);
        }
        // (with AUTOINCREMENT the number of a row that was left out is not given again either)
        if def.more.autoincrement && given_out > taken {
            let next = self.view().next_rowid(def.id)?;
            self.ov.set_next(def, next);
        }
        let mut out = returning.rows(self, outer, done, count)?;
        out.last_rowid = last;
        Ok(out)
    }

    /// Insert one row; what it became and whether it is a new one (not the one an ON CONFLICT
    /// DO UPDATE changed), or None if it was left out. `highest`: of the numbers given.
    fn insert_row(&mut self, def: &Arc<TableDef>, mut row: Row, or: Option<OnFail>, fires: &Fires, upserts: &[Upsert], highest: &mut Option<i64>) -> Result<Option<(Row, bool)>> {
        let n = def.columns.len();
        let number = def.int_key().then(|| def.pk.first().map_or(n, |&c| c as usize));
        let given = (!upserts.is_empty()).then(|| row.clone());
        settle(def, &mut row)?;
        if !fires.before.is_empty() {
            let mut shown = row.clone();
            if let Some(c) = number.filter(|&c| row[c].is_null()) {
                // (the number it gets is not known yet)
                shown[c] = Value::Int(-1);
            }
            if !self.fire(&fires.before, def, None, Some(&shown), or)? {
                return Ok(None);
            }
        }
        if let Some(c) = number.filter(|&c| row[c].is_null()) {
            let next = self.next_number(def)?;
            row[c] = Value::Int(next);
            if def.computes_from(c) {
                def.compiled()?.generate(def, &mut row)?;
            }
        }
        if let Some(Value::Int(id)) = number.map(|c| &row[c]) {
            *highest = (*highest).max(Some(*id));
            if def.more.autoincrement && self.view().next_rowid(def.id)? <= *id {
                self.ov.set_next_rowid(def.id, id.saturating_add(1));
            }
        }
        if !self.declared(def, &mut row, or)? {
            return Ok(None);
        }
        let key = key_of(def, &row)?;
        let mut gone = Vec::new();
        let mut conflicts = self.conflicts(def, &row, &key, None)?;
        if !conflicts.is_empty() {
            for u in upserts {
                let Some(at) = conflicts.iter().position(|(which, _)| u.target.is_none_or(|t| t == *which)) else { continue };
                return match &u.update {
                    None => Ok(None),
                    Some((cols, sets, filter)) => {
                        let (which, pk) = conflicts.swap_remove(at);
                        let excluded = excluded(def, &row, given.as_deref(), which, upserts[0].target);
                        Ok(self.upsert(def, pk, &excluded, (cols, sets, filter.as_ref()), or)?.map(|r| (r, false)))
                    }
                };
            }
        }
        for (which, pk) in conflicts {
            match self.how(def, which, or) {
                OnFail::Replace => gone.push(pk),
                OnFail::Ignore => return Ok(None),
                how => return Err(self.fails(how, shared(def, which))),
            }
        }
        if !gone.is_empty() {
            self.replace(def, gone, &row, &key, None)?;
        }
        if let (Some(id), false) = (key_int(&key).filter(|_| number.is_some()), def.more.autoincrement) {
            if self.view().rows(def.id) == 0 {
                // (an empty table counts on from its first row, also from one below 1)
                self.ov.set_next_rowid(def.id, id.saturating_add(1));
            }
        }
        self.put(def, key, None, &row)?;
        self.arrived(def, &row, None)?;
        if !fires.after.is_empty() {
            self.drain()?;
            self.fire(&fires.after, def, None, Some(&row), or)?;
        }
        Ok(Some((row, true)))
    }

    /// The number a new row gets: one more than the highest there is. After the highest
    /// there can be, one that is not taken is looked for at random, as SQLite does; an
    /// AUTOINCREMENT table never gives a lower one, and is full then.
    fn next_number(&mut self, def: &TableDef) -> Result<i64> {
        let next = self.view().next_rowid(def.id)?;
        let taken = |w: &Self, id: i64| w.view().with(def.id, &rowid_key(id), |_| Ok(())).map(|r| r.is_some());
        // (the counter of an AUTOINCREMENT table stops at the highest number: it says the same
        // after that number was given, which is taken to be what happened unless the row
        // below it is the highest)
        let free = if def.more.autoincrement { self.view().top(def.id)? == Some(i64::MAX - 1) } else { !taken(self, next)? };
        if next < i64::MAX || free {
            self.ov.set_next_rowid(def.id, next);
            return Ok(next);
        }
        if !def.more.autoincrement {
            for _ in 0..100 {
                let id = (super::eval::random() >> 2) as i64 + 1;
                if !taken(self, id)? {
                    return Ok(id);
                }
            }
        }
        Err(err("database or disk is full"))
    }

    /// `DO UPDATE SET ...` of the row in the way.
    fn upsert(&mut self, def: &Arc<TableDef>, key: Vec<u8>, new: &[Value], (cols, sets, filter): (&[usize], &[B], Option<&B>), or: Option<OnFail>) -> Result<Option<Row>> {
        let old = self.read(def, &key)?.ok_or_else(|| err("the conflicting row disappeared"))?;
        let mut both = old.clone();
        both.extend(new.iter().cloned());
        let mut row = old.clone();
        {
            let cx = self.cx(None);
            let e = Env { row: &both, up: None };
            if let Some(f) = filter {
                if !cx.is_true(f, &e)? {
                    return Ok(None);
                }
            }
            for (&c, b) in cols.iter().zip(sets) {
                row[c] = cx.eval(b, &e)?;
            }
        }
        let fires = self.fires(def, What::Update(cols))?;
        // (as if it said DO UPDATE OR ABORT, whatever the constraints say)
        self.update_row(def, Change { key, old, new: row }, cols, &fires, or.or(Some(OnFail::Abort)), None)
    }

    // ---- UPDATE ----

    fn plan_update(&self, cx: &Ctx, u: &Update, outer: Option<Outer<'_>>) -> Result<UpdatePlan> {
        let (def, view) = self.place(&u.table, outer)?;
        let n = def.columns.len();
        let name = u.alias.as_deref().unwrap_or(&def.name);
        // (a column set twice takes the last value, as in SQLite)
        let mut set: Vec<(usize, &Expr)> = Vec::with_capacity(u.sets.len());
        for (c, e) in &u.sets {
            let at = column(&def, c).map_err(|_| err(format!("no such column: {c}")))?;
            if at == n && view {
                return Err(err(format!("no such column: {c}")));
            }
            if def.columns.get(at).is_some_and(|c| c.more.generated.is_some()) {
                return Err(err(format!("cannot UPDATE generated column \"{c}\"")));
            }
            match set.iter_mut().find(|(have, _)| *have == at) {
                Some(s) => s.1 = e,
                None => set.push((at, e)),
            }
        }
        let cols: Vec<usize> = set.iter().map(|(c, _)| *c).collect();
        let mut from = vec![From::table(&def.name, u.alias.clone())];
        from.extend(u.from.iter().cloned());
        let sets: Vec<&Expr> = set.iter().map(|(_, e)| *e).collect();
        let reads = if view {
            let mut items = vec![Item::Star(Some(name.to_string()))];
            items.extend(sets.iter().map(|e| Item::Expr((*e).clone(), None, String::new())));
            Reads::view(cx, &u.with, Select { items, from, filter: u.filter.clone(), ..Select::default() })?
        } else {
            let (sel, exprs) = exec::bind_matching(cx, &u.with, from, u.filter.as_ref(), &sets)?;
            Reads::Table(sel, exprs)
        };
        let returning = Returning::bind(cx, &def, name, &u.returning)?;
        let fires = self.all_fires(&def, What::Update(&cols))?;
        self.prepared(&def, &fires, What::Update(&cols))?;
        Ok(UpdatePlan { def, cols, reads, returning, fires })
    }

    fn update(&mut self, u: &Update, outer: Option<Outer<'_>>, kept: &KeptPlan) -> Result<Rows> {
        let or = self.inherited.or(u.or);
        let (plan, changes) = {
            let cx = self.cx(outer);
            let plan = kept.get(&cx, || self.plan_update(&cx, u, outer))?;
            let (def, cols) = (&plan.def, &plan.cols);
            let mut changes = Vec::new();
            match &plan.reads {
                Reads::View(p) => {
                    for mut old in exec::rows_of_plan(&cx, p)? {
                        let values = old.split_off(def.columns.len());
                        old.push(Value::Null);
                        let mut new = old.clone();
                        values.into_iter().zip(cols).for_each(|(v, &c)| new[c] = v);
                        changes.push(Change { key: Vec::new(), old, new });
                    }
                }
                Reads::Table(sel, exprs) => {
                    let mut seen = HashSet::new();
                    let rows = exec::rows_matching(&cx, sel)?;
                    changes.reserve(rows.len());
                    let root = cx.root();
                    for mut row in rows {
                        let key = key_of(def, &row)?;
                        // (joined to several rows: the first of them says the values)
                        if !u.from.is_empty() && !seen.insert(key.clone()) {
                            continue;
                        }
                        let e = Env { row: &row, up: Some(&root) };
                        let values: Row = exprs.iter().map(|b| cx.eval(b, &e)).collect::<Result<_>>()?;
                        row.truncate(row_width(def));
                        let mut new = row.clone();
                        values.into_iter().zip(cols).for_each(|(v, &c)| new[c] = v);
                        changes.push(Change { key, old: row, new });
                    }
                }
            }
            (plan, changes)
        };
        let UpdatePlan { def, cols, returning, reads, .. } = &*plan;
        if !matches!(reads, Reads::View(_)) {
            self.resolvable(def, What::Update(cols), false)?;
            if replaces(def, or, cols) {
                self.replacing(def)?;
            }
            self.resolvable_in(&plan.fires)?;
        }
        let fires = self.idle(&plan.fires);
        let mut done = Vec::new();
        let mut count = changes.len();
        if matches!(reads, Reads::View(_)) {
            count = 0;
            for c in changes {
                if self.instead(&fires, def, Some(&c.old), Some(&c.new), or)? {
                    count += (def.name == SEQUENCE) as usize;
                    returning.keep(&mut done, c.new);
                }
            }
        } else if fires.none() && or.is_none_or(|o| o == OnFail::Abort) && !declares_conflicts(def) {
            self.update_rows(def, changes, cols, &mut |row| returning.keep(&mut done, row))?;
        } else {
            // (what is set is computed again from a row that changed since it was found, as
            // SQLite computes it from the row under its key then; but for an UPDATE FROM)
            let again = match reads {
                Reads::Table(_, exprs) if u.from.is_empty() => Some(move |w: &Self, now: &Row| -> Result<Row> {
                    let cx = w.cx(outer);
                    let root = cx.root();
                    let e = Env { row: now, up: Some(&root) };
                    let mut new = now.clone();
                    for (b, &c) in exprs.iter().zip(cols.iter()) {
                        new[c] = cx.eval(b, &e)?;
                    }
                    Ok(new)
                }),
                _ => None,
            };
            count = 0;
            for c in changes {
                if let Some(row) = self.update_row(def, c, cols, &fires, or, again.as_ref().map(|f| f as &dyn Fn(&Self, &Row) -> Result<Row>))? {
                    count += 1;
                    returning.keep(&mut done, row);
                }
            }
        }
        returning.rows(self, outer, done, count)
    }

    /// Change rows of which no trigger has to hear: those that change a key all leave first.
    fn update_rows(&mut self, def: &Arc<TableDef>, mut changes: Vec<Change>, cols: &[usize], done: &mut dyn FnMut(Row)) -> Result<()> {
        for c in &mut changes {
            settle(def, &mut c.new)?;
            numbered(def, &c.new)?;
            if !self.declared(def, &mut c.new, Some(OnFail::Abort))? {
                return Err(err("a row left out of a plain UPDATE"));
            }
        }
        let keyed = moves(def, cols);
        if keyed {
            for c in &changes {
                self.ov.delete(def, c.key.clone(), &c.old)?;
            }
        }
        for c in &changes {
            if keyed {
                let key = key_of(def, &c.new)?;
                if let Some((which, _)) = self.conflicts(def, &c.new, &key, None)?.first() {
                    return Err(failed(shared(def, *which)));
                }
                self.put(def, key, None, &c.new)?;
            } else {
                self.put(def, c.key.clone(), Some(&c.old), &c.new)?;
            }
        }
        for c in &changes {
            self.arrived(def, &c.new, Some(&c.old))?;
        }
        self.left(def, changes.iter().map(|c| (&c.old, Some(&c.new))))?;
        changes.into_iter().for_each(|c| done(c.new));
        Ok(())
    }

    /// Change one row, with the triggers around it; what it became, or None if it was left.
    /// `again`: what the row becomes, computed from it as it is now (the columns that are
    /// not set are taken from it otherwise).
    fn update_row(&mut self, def: &Arc<TableDef>, c: Change, cols: &[usize], fires: &Fires, or: Option<OnFail>, again: Option<&dyn Fn(&Self, &Row) -> Result<Row>>) -> Result<Option<Row>> {
        let Change { key, mut old, mut new } = c;
        // (a row before this one may have replaced it, or what that set off changed it)
        let Some(now) = self.read(def, &key)? else { return Ok(None) };
        if now != old {
            match again {
                Some(again) => new = again(self, &now)?,
                None => (0..now.len()).filter(|i| !cols.contains(i)).for_each(|i| new[i] = now[i].clone()),
            }
            old = now;
        }
        settle(def, &mut new)?;
        numbered(def, &new)?;
        if !fires.before.is_empty() {
            if !self.fire(&fires.before, def, Some(&old), Some(&new), or)? {
                return Ok(None);
            }
            // what the triggers made of the row
            let Some(now) = self.read(def, &key)? else { return Ok(None) };
            if now != old {
                for (i, v) in now.iter().enumerate() {
                    if !cols.contains(&i) {
                        new[i] = v.clone();
                    }
                }
                settle(def, &mut new)?;
                old = now;
            }
        }
        if !self.declared(def, &mut new, or)? {
            return Ok(None);
        }
        let to = key_of(def, &new)?;
        let mut gone = Vec::new();
        for (which, pk) in self.conflicts(def, &new, &to, Some(&key))? {
            match self.how(def, which, or) {
                OnFail::Replace => gone.push(pk),
                OnFail::Ignore => return Ok(None),
                how => return Err(self.fails(how, shared(def, which))),
            }
        }
        if !gone.is_empty() {
            self.replace(def, gone, &new, &to, Some(&key))?;
        }
        if to == key {
            self.put(def, key, Some(&old), &new)?;
        } else {
            self.ov.delete(def, key, &old)?;
            self.put(def, to, None, &new)?;
        }
        self.arrived(def, &new, Some(&old))?;
        self.left(def, std::iter::once((&old, Some(&new))))?;
        if !fires.after.is_empty() {
            self.drain()?;
            self.fire(&fires.after, def, Some(&old), Some(&new), or)?;
        }
        Ok(Some(new))
    }

    // ---- DELETE ----

    fn plan_delete(&self, cx: &Ctx, d: &Delete, outer: Option<Outer<'_>>) -> Result<DeletePlan> {
        let (def, view) = self.place(&d.table, outer)?;
        let name = d.alias.as_deref().unwrap_or(&def.name);
        let from = vec![From::table(&def.name, d.alias.clone())];
        let reads = if view {
            Reads::view(cx, &d.with, Select { items: vec![Item::Star(None)], from, filter: d.filter.clone(), ..Select::default() })?
        } else {
            Reads::Table(exec::bind_matching(cx, &d.with, from, d.filter.as_ref(), &[])?.0, Vec::new())
        };
        let returning = Returning::bind(cx, &def, name, &d.returning)?;
        let fires = self.all_fires(&def, What::Delete)?;
        self.prepared(&def, &fires, What::Delete)?;
        Ok(DeletePlan { def, reads, returning, fires })
    }

    fn delete(&mut self, d: &Delete, outer: Option<Outer<'_>>, kept: &KeptPlan) -> Result<Rows> {
        let (plan, rows) = {
            let cx = self.cx(outer);
            let plan = kept.get(&cx, || self.plan_delete(&cx, d, outer))?;
            let def = &plan.def;
            let rows: Vec<(Vec<u8>, Row)> = match &plan.reads {
                Reads::View(p) => {
                    let padded = |mut r: Row| {
                        r.resize(def.columns.len() + 1, Value::Null);
                        (Vec::new(), r)
                    };
                    exec::rows_of_plan(&cx, p)?.into_iter().map(padded).collect()
                }
                Reads::Table(sel, _) => exec::rows_matching(&cx, sel)?.into_iter().map(|r| Ok((key_of(def, &r)?, r))).collect::<Result<_>>()?,
            };
            (plan, rows)
        };
        let DeletePlan { def, reads, returning, .. } = &*plan;
        if !matches!(reads, Reads::View(_)) {
            self.resolvable(def, What::Delete, false)?;
            self.resolvable_in(&plan.fires)?;
        }
        let fires = self.idle(&plan.fires);
        let mut done = Vec::new();
        let mut count = rows.len();
        if matches!(reads, Reads::View(_)) {
            count = 0;
            for (_, row) in rows {
                if self.instead(&fires, def, Some(&row), None, None)? {
                    count += (def.name == SEQUENCE) as usize;
                    returning.keep(&mut done, row);
                }
            }
        } else if fires.none() {
            self.delete_rows(def, &rows)?;
            if !returning.names.is_empty() {
                done = rows.into_iter().map(|(_, r)| r).collect();
            }
        } else {
            count = 0;
            for (key, row) in rows {
                if let Some(row) = self.delete_row(def, &key, row, &fires, None)? {
                    count += 1;
                    returning.keep(&mut done, row);
                }
            }
        }
        returning.rows(self, outer, done, count)
    }

    fn delete_rows(&mut self, def: &Arc<TableDef>, rows: &[(Vec<u8>, Row)]) -> Result<()> {
        for (key, old) in rows {
            self.ov.delete(def, key.clone(), old)?;
        }
        self.left(def, rows.iter().map(|(_, old)| (old, None)))
    }

    /// Delete one row with the triggers around it; what it was, or None if it stays or had
    /// gone already.
    fn delete_row(&mut self, def: &Arc<TableDef>, key: &[u8], mut old: Row, fires: &Fires, or: Option<OnFail>) -> Result<Option<Row>> {
        if !fires.before.is_empty() && !self.fire(&fires.before, def, Some(&old), None, or)? {
            return Ok(None);
        }
        if !fires.none() {
            let Some(now) = self.read(def, key)? else { return Ok(None) };
            old = now;
        }
        self.ov.delete(def, key.to_vec(), &old)?;
        self.left(def, std::iter::once((&old, None)))?;
        if !fires.after.is_empty() {
            self.drain()?;
            self.fire(&fires.after, def, Some(&old), None, or)?;
        }
        Ok(Some(old))
    }

    // ---- references ----

    /// A row was written (it was `old` before): the rows it refers to have to be there.
    fn arrived(&mut self, def: &TableDef, row: &[Value], old: Option<&[Value]>) -> Result<()> {
        if !self.session.foreign_keys {
            return Ok(());
        }
        for (i, r) in def.more.references.iter().enumerate() {
            if old.is_some_and(|old| r.columns.iter().all(|&c| old[c as usize] == row[c as usize])) {
                continue;
            }
            let values: Vec<Value> = r.columns.iter().map(|&c| row[c as usize].clone()).collect();
            if values.iter().any(Value::is_null) || parent_is_there(self.view(), def, r, &values)? {
                continue;
            }
            self.owe(Owed { table: def.id, reference: i, values }, r.deferred);
        }
        Ok(())
    }

    fn owe(&mut self, o: Owed, deferred: bool) {
        let list = if deferred || self.session.defer_foreign_keys { &mut self.ov.owed } else { &mut self.owed };
        if list.last() != Some(&o) {
            list.push(o);
        }
    }

    /// Whether the references a write of the table has to follow can be followed, as SQLite
    /// asks when it prepares the statement: those of the table, to a table that is there and
    /// to columns that are its key, and those to the table from others. An UPDATE that
    /// changes no column a reference names follows none, and an INSERT of one row follows
    /// only the deferred references to the table (`many`: it may write several rows).
    fn resolvable(&self, def: &TableDef, what: What<'_>, many: bool) -> Result<()> {
        self.resolvable_from(def, what, many, &mut Vec::new())
    }

    /// The same, and what the references to the table ask the rows that refer to its rows to
    /// go through (CASCADE, SET NULL, SET DEFAULT): SQLite prepares that with the statement as
    /// well. `seen`: the tables and the writes of them looked at already.
    fn resolvable_from(&self, def: &TableDef, what: What<'_>, many: bool, seen: &mut Vec<(u32, bool)>) -> Result<()> {
        if !self.session.foreign_keys {
            return Ok(());
        }
        let catalog = &self.ov.catalog;
        let referring: Vec<(&Arc<TableDef>, &Reference)> = catalog.tables.values().flat_map(|t| t.more.references.iter().filter(|r| same_name(&r.table, &def.name)).map(move |r| (t, r))).collect();
        let changes = |r: &Reference| match what {
            What::Update(cols) => r.columns.iter().any(|&c| cols.contains(&(c as usize))),
            _ => true,
        };
        let changes_parent = |r: &Reference| match what {
            What::Update(cols) => cols.iter().any(|&c| if r.parent.is_empty() { def.pk.contains(&(c as u32)) } else { r.parent.iter().any(|p| def.col(p) == Some(c)) }),
            _ => true,
        };
        if !def.more.references.iter().any(changes) && !referring.iter().any(|(_, r)| changes_parent(r)) {
            return Ok(());
        }
        let parents = || -> Result<()> {
            for (child, r) in &referring {
                if what != What::Insert || many || r.deferred || self.session.defer_foreign_keys {
                    parent_columns(child, def, r)?;
                }
            }
            Ok(())
        };
        if what != What::Insert {
            parents()?;
        }
        for r in def.more.references.iter().filter(|r| changes(r) || same_name(&r.table, &def.name)) {
            let parent = catalog.get(&r.table).ok_or_else(|| err(format!("no such table: {}.{}", schema_of(def), r.table)))?;
            parent_columns(def, parent, r)?;
        }
        if what == What::Insert {
            parents()?;
        }
        self.actions(def, what, &referring, seen)
    }

    /// Whether what the references to a table ask of the rows that refer to it on a DELETE or
    /// an UPDATE (of these columns) can be done.
    fn actions(&self, def: &TableDef, what: What<'_>, referring: &[(&Arc<TableDef>, &Reference)], seen: &mut Vec<(u32, bool)>) -> Result<()> {
        for (child, r) in referring {
            let action = match what {
                What::Insert => continue,
                What::Delete => r.on_delete,
                What::Update(cols) if cols.iter().any(|&c| if r.parent.is_empty() { def.pk.contains(&(c as u32)) } else { r.parent.iter().any(|p| def.col(p) == Some(c)) }) => r.on_update,
                What::Update(_) => continue,
            };
            let deletes = action == Action::Cascade && what == What::Delete;
            if matches!(action, Action::None | Action::Restrict) || seen.contains(&(child.id, deletes)) {
                continue;
            }
            seen.push((child.id, deletes));
            let cols: Vec<usize> = r.columns.iter().map(|&c| c as usize).collect();
            self.resolvable_from(child, if deletes { What::Delete } else { What::Update(&cols) }, false, seen)?;
        }
        Ok(())
    }

    /// The same for what the statements of the triggers a statement may set off write: SQLite
    /// prepares them with it.
    fn resolvable_in(&self, fires: &Fires) -> Result<()> {
        if !self.session.foreign_keys || (fires.none() && fires.instead.is_empty()) {
            return Ok(());
        }
        let catalog = &self.ov.catalog;
        for t in fires.before.iter().chain(&fires.after).chain(&fires.instead).filter_map(Weak::upgrade) {
            let stmt = t.statement()?;
            let Stmt::CreateTrigger(spec) = &*stmt else { continue };
            for s in &spec.body {
                match s {
                    Stmt::Insert(i) => match catalog.get(&i.table) {
                        Some(def) => self.resolvable(def, What::Insert, true)?,
                        None => continue,
                    },
                    Stmt::Update(u) => match catalog.get(&u.table) {
                        Some(def) => self.resolvable(def, What::Update(&u.sets.iter().filter_map(|(c, _)| def.col(c)).collect::<Vec<_>>()), false)?,
                        None => continue,
                    },
                    Stmt::Delete(d) => match catalog.get(&d.table) {
                        Some(def) => self.resolvable(def, What::Delete, false)?,
                        None => continue,
                    },
                    _ => continue,
                }
            }
        }
        Ok(())
    }

    /// What the DELETE of rows in the way of a REPLACE asks, which SQLite prepares with the
    /// statement whether a row is in the way or not: its references, and with `PRAGMA
    /// recursive_triggers` the triggers it sets off.
    fn replacing(&self, def: &TableDef) -> Result<()> {
        self.resolvable(def, What::Delete, false)?;
        if self.session.recursive_triggers {
            let fires = self.fires(def, What::Delete)?;
            self.prepared(def, &fires, What::Delete)?;
            self.resolvable_in(&fires)?;
        }
        Ok(())
    }

    /// The references to a table: the tables they are in, their number there, and the columns
    /// they name here. One that cannot be followed is passed over: a statement that has to
    /// follow it was refused (`resolvable`), and a table that is dropped does not.
    fn referencing(&self, def: &TableDef) -> Result<Vec<(Arc<TableDef>, usize, Vec<u32>)>> {
        let mut out = Vec::new();
        if !self.session.foreign_keys {
            return Ok(out);
        }
        for child in self.ov.catalog.tables.values() {
            for (i, r) in child.more.references.iter().enumerate().filter(|(_, r)| same_name(&r.table, &def.name)) {
                if let Ok(columns) = parent_columns(child, def, r) {
                    out.push((child.clone(), i, columns));
                }
            }
        }
        // (SQLite follows the latest first)
        out.sort_by_key(|(child, i, _)| std::cmp::Reverse((child.id, *i)));
        Ok(out)
    }

    /// Rows went, or became others: what that means for the rows that refer to them.
    fn left<'r>(&mut self, def: &Arc<TableDef>, rows: impl Iterator<Item = (&'r Row, Option<&'r Row>)> + Clone) -> Result<()> {
        for (child, i, columns) in self.referencing(def)? {
            let r = &child.more.references[i];
            let of = |row: &Row| -> Vec<Value> { columns.iter().map(|&c| row[c as usize].clone()).collect() };
            let mut keys = Vec::new();
            let mut updated = false;
            for (old, new) in rows.clone() {
                let (old, new) = (of(old), new.map(&of));
                updated |= new.is_some();
                if old.iter().any(Value::is_null) || new.as_ref() == Some(&old) {
                    continue;
                }
                keys.push((old, new));
            }
            if keys.is_empty() {
                continue;
            }
            match if updated { r.on_update } else { r.on_delete } {
                Action::None => {
                    for (values, _) in keys {
                        self.owe(Owed { table: child.id, reference: i, values }, r.deferred);
                    }
                }
                Action::Restrict => {
                    if !children(self.view(), &child, r, def, &columns, &keys, true)?.is_empty() {
                        return Err(failed("FOREIGN KEY constraint failed".into()));
                    }
                }
                action => self.work.push_back(Work { child: child.id, reference: i, action, keys }),
            }
        }
        Ok(())
    }

    /// Do what CASCADE, SET NULL and SET DEFAULT ask for, until nothing is left of it.
    fn drain(&mut self) -> Result<()> {
        if self.working {
            return Ok(());
        }
        self.working = true;
        while let Some(w) = self.work.pop_front() {
            if let Err(e) = self.follow(w) {
                self.working = false;
                return Err(e);
            }
        }
        self.working = false;
        Ok(())
    }

    fn follow(&mut self, w: Work) -> Result<()> {
        let catalog = &self.ov.catalog;
        let Some(child) = catalog.by_id(w.child).cloned() else { return Ok(()) };
        let r = child.more.references[w.reference].clone();
        // (a table that is dropped has left the catalog when its references are followed)
        let Some(parent) = catalog.get(&r.table).cloned() else { return Ok(()) };
        let columns = parent_columns(&child, &parent, &r)?;
        let found = children(self.view(), &child, &r, &parent, &columns, &w.keys, false)?;
        let cols: Vec<usize> = r.columns.iter().map(|&c| c as usize).collect();
        let deletes = w.action == Action::Cascade && w.keys.iter().all(|(_, new)| new.is_none());
        let what = if deletes { What::Delete } else { What::Update(&cols) };
        self.resolvable(&child, what, false)?;
        let fires = self.fires(&child, what)?;
        // a row that still names a key that went refers to nothing, as when there is no action:
        // a SET DEFAULT whose default is that key, or a row a trigger kept
        if w.action == Action::SetDefault || !fires.none() {
            for (values, _) in &w.keys {
                self.owe(Owed { table: child.id, reference: w.reference, values: values.clone() }, r.deferred);
            }
        }
        if deletes {
            if fires.none() {
                self.beside += found.len();
                let rows: Vec<(Vec<u8>, Row)> = found.into_iter().map(|(k, r, _)| (k, r)).collect();
                return self.delete_rows(&child, &rows);
            }
            for (key, row, _) in found {
                self.beside += self.delete_row(&child, &key, row, &fires, Some(OnFail::Abort))?.is_some() as usize;
            }
            return Ok(());
        }
        let mut changes = Vec::with_capacity(found.len());
        for (key, old, at) in found {
            let mut new = old.clone();
            for (j, &c) in cols.iter().enumerate() {
                new[c] = match (w.action, &w.keys[at].1) {
                    (Action::Cascade, Some(values)) => values[j].clone(),
                    (Action::SetDefault, _) => child.default_of(c)?,
                    _ => Value::Null,
                };
            }
            changes.push(Change { key, old, new });
        }
        if fires.none() {
            self.beside += changes.len();
            return self.update_rows(&child, changes, &cols, &mut |_| {});
        }
        for c in changes {
            // (whatever its constraints say of a conflict)
            self.beside += self.update_row(&child, c, &cols, &fires, Some(OnFail::Abort), None)?.is_some() as usize;
        }
        Ok(())
    }
}

/// The RETURNING of a statement.
struct Returning {
    items: Vec<B>,
    names: Vec<String>,
}

impl Returning {
    fn bind(cx: &Ctx, def: &TableDef, name: &str, items: &[Item]) -> Result<Returning> {
        if items.is_empty() {
            return Ok(Returning { items: Vec::new(), names: Vec::new() });
        }
        if items.iter().any(|i| matches!(i, Item::Star(Some(_)))) {
            return Err(err("RETURNING may not use \"TABLE.*\" wildcards"));
        }
        let (items, names) = Binder::over(cx, def, &[name]).returning(items)?;
        Ok(Returning { items, names })
    }

    fn keep(&self, done: &mut Vec<Row>, row: Row) {
        if !self.names.is_empty() {
            done.push(row);
        }
    }

    /// What the statement returns: its RETURNING over the rows, or how many there were.
    fn rows(&self, w: &Writer<'_>, outer: Option<Outer<'_>>, done: Vec<Row>, count: usize) -> Result<Rows> {
        super::eval::changed(count);
        let mut out = if self.names.is_empty() && w.counted {
            Rows::default()
        } else if self.names.is_empty() {
            rows_of(vec!["rows_affected".into()], vec![vec![Value::Int(count as i64)]])
        } else {
            let cx = w.cx(outer);
            let root = cx.root();
            let rows = done.iter().map(|row| self.items.iter().map(|b| cx.eval(b, &Env { row, up: Some(&root) })).collect()).collect::<Result<Vec<Row>>>()?;
            rows_of(self.names.clone(), rows)
        };
        out.changes = Some(count as u64);
        Ok(out)
    }
}

/// The column a statement names; one past the last for the number of a row without a column
/// for it.
fn column(def: &TableDef, name: &str) -> Result<usize> {
    if let Some(i) = def.col(name) {
        return Ok(i);
    }
    let number = ["rowid", "_rowid_", "oid"].iter().any(|n| same_name(n, name));
    if number && def.int_key() {
        return Ok(def.pk.first().map_or(def.columns.len(), |&c| c as usize));
    }
    Err(err(format!("table {} has no column named {name}", def.name)))
}

/// The key of a row as it is read: its primary key, or its number behind the columns.
fn key_of(def: &TableDef, row: &[Value]) -> Result<Vec<u8>> {
    if !def.pk.is_empty() {
        return def.key_of(row);
    }
    match row.get(def.columns.len()) {
        Some(Value::Int(id)) => Ok(rowid_key(*id)),
        Some(v) if !v.is_null() => Err(failed(format!("cannot store {} value in INTEGER column {}.rowid", v.type_name(), def.name))),
        _ => Err(err("a row without its row number")),
    }
}

/// The row as the table stores it: every value converted to its column's type, and the
/// generated columns computed from the others.
pub fn settle(def: &TableDef, row: &mut [Value]) -> Result<()> {
    if def.pk.is_empty() {
        if let Some(v) = row.get_mut(def.columns.len()) {
            *v = row_number(std::mem::replace(v, Value::Null))?;
        }
    }
    let mut generated = false;
    for (i, c) in def.columns.iter().enumerate() {
        if c.more.generated.is_some() {
            generated = true;
        } else {
            let v = std::mem::replace(&mut row[i], Value::Null);
            if !c.gone() {
                row[i] = store(def, c, v)?;
            }
        }
    }
    if generated {
        def.compiled()?.generate(def, row)?;
    }
    Ok(())
}

/// The row `excluded.*` names in a DO UPDATE, as SQLite has it where it finds the conflict.
/// Before it looks at an index (first at the one an ON CONFLICT names first), or where a
/// CHECK or a generated column is to see the row, the columns' types convert it; a conflict
/// over the row's number is found before that, and sees the row as `given` then, but for
/// that number, and with a REAL column reading an integer as a real.
fn excluded(def: &TableDef, row: &[Value], given: Option<&[Value]>, which: Unique, first: Option<Unique>) -> Row {
    let early = which == Unique::Key && def.int_key() && !matches!(first, Some(Unique::Index(_))) && def.more.checks.is_empty() && def.columns.iter().all(|c| c.more.generated.is_none());
    let Some(given) = given.filter(|_| early) else { return row.to_vec() };
    let mut out = given.to_vec();
    let number = def.pk.first().map_or(def.columns.len(), |&c| c as usize);
    out[number] = row[number].clone();
    for (v, c) in out.iter_mut().zip(&def.columns) {
        if let (Type::Real, Value::Int(i)) = (&c.ty, &*v) {
            *v = Value::Float(*i as f64);
        }
    }
    out
}

/// A row that is changed keeps a number: no OR IGNORE and no default helps where its INTEGER
/// PRIMARY KEY becomes NULL.
fn numbered(def: &TableDef, row: &[Value]) -> Result<()> {
    match def.pk.first().filter(|_| def.int_key()).map(|&c| c as usize) {
        Some(c) if row[c].is_null() => Err(failed(format!("NOT NULL constraint failed: {}.{}", def.name, def.columns[c].name))),
        None if row.get(def.columns.len()).is_some_and(Value::is_null) => Err(err("datatype mismatch")),
        _ => Ok(()),
    }
}

/// The number of a row as it is given: an integer, or a real or a text that is one (NULL:
/// the table gives one).
fn row_number(v: Value) -> Result<Value> {
    let whole = |f: f64| (f.fract() == 0.0 && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&f)).then_some(Value::Int(f as i64));
    let number = match &v {
        Value::Null | Value::Int(_) => return Ok(v),
        Value::Bool(b) => Some(Value::Int(*b as i64)),
        Value::Float(f) => whole(*f),
        Value::Text(t) => {
            let t = t.trim();
            t.parse::<i64>().ok().map(Value::Int).or_else(|| t.parse::<f64>().ok().filter(|_| t.bytes().any(|b| b.is_ascii_digit())).and_then(whole))
        }
        _ => None,
    };
    number.ok_or_else(|| err("datatype mismatch"))
}

/// A value as the column stores it.
pub fn store(def: &TableDef, c: &ColumnDef, v: Value) -> Result<Value> {
    c.ty.store(v).map_err(|e| {
        let column = format!("{}.{}", def.name, c.name);
        // (the words of SQLite for a STRICT table)
        failed(if e.starts_with("cannot store") { format!("{e} {column}") } else { format!("{column}: {e}") })
    })
}

/// The error text of two rows that share what is unique.
fn shared(def: &TableDef, which: Unique) -> String {
    let ix = match which {
        Unique::Key if def.pk.is_empty() => return format!("UNIQUE constraint failed: {}.rowid", def.name),
        Unique::Key => return format!("UNIQUE constraint failed: {}", columns_of(def, &def.pk)),
        Unique::Index(i) => &def.indexes[i],
    };
    not_unique(def, ix)
}

pub fn not_unique(def: &TableDef, ix: &IndexDef) -> String {
    if ix.columns.iter().any(|&c| c >= EXPR) {
        return format!("UNIQUE constraint failed: index '{}'", ix.name);
    }
    format!("UNIQUE constraint failed: {}", columns_of(def, &ix.columns))
}

fn columns_of(def: &TableDef, columns: &[u32]) -> String {
    columns.iter().map(|&c| format!("{}.{}", def.name, def.columns.get(c as usize).map_or("rowid", |c| &c.name))).collect::<Vec<_>>().join(", ")
}

/// Whether the key (the number of a row without a key column too), or an index that allows
/// no two rows the same, reads one of the columns.
fn moves(def: &TableDef, cols: &[usize]) -> bool {
    if def.pk.is_empty() && cols.contains(&def.columns.len()) {
        return true;
    }
    let reads = |columns: &[u32]| columns.iter().any(|&c| c >= EXPR || cols.contains(&(c as usize)) || def.columns.get(c as usize).is_some_and(|c| c.more.generated.is_some()));
    reads(&def.pk) || def.indexes.iter().any(|ix| ix.unique && (reads(&ix.columns) || def.more.indexes.get(&ix.id).is_some_and(|m| m.filter.is_some())))
}

/// Whether an INSERT may delete rows that are in its way: what SQLite prepares a DELETE for.
/// `numbered`: see there. The statement's OR REPLACE goes for every key it checks, without
/// a conflict clause of its own each key goes by what the table declares for it, and a key
/// an ON CONFLICT clause is about goes by that clause.
fn replaces_on_insert(def: &TableDef, or: Option<OnFail>, numbered: bool, upserts: &[Upsert]) -> bool {
    let replace = |key: Unique, fails: Option<OnFail>| {
        !upserts.iter().any(|u| u.target.is_none_or(|t| t == key)) && (or == Some(OnFail::Replace) || (or.is_none() && fails == Some(OnFail::Replace)))
    };
    (numbered && replace(Unique::Key, def.more.pk_fails))
        || def.indexes.iter().enumerate().any(|(i, ix)| ix.unique && replace(Unique::Index(i), def.more.indexes.get(&ix.id).and_then(|m| m.fails)))
}

/// The same of an UPDATE that sets `cols`. Without OR REPLACE it asks only the keys it
/// checks, and SQLite checks those the UPDATE changes, or all of them when what a row is
/// found by changes: a `UNIQUE ON CONFLICT REPLACE` it leaves alone prepares nothing.
fn replaces(def: &TableDef, or: Option<OnFail>, cols: &[usize]) -> bool {
    let replace = |fails: Option<OnFail>| fails == Some(OnFail::Replace);
    match or {
        Some(OnFail::Replace) => moves(def, cols),
        Some(_) => false,
        None => {
            let reads = |columns: &[u32]| columns.iter().any(|&c| c >= EXPR || cols.contains(&(c as usize)) || def.columns.get(c as usize).is_some_and(|c| c.more.generated.is_some()));
            // what a row is found by: `rowid`, an INTEGER PRIMARY KEY, the key WITHOUT ROWID
            let numbered = cols.contains(&def.columns.len()) || ((def.int_key() || def.more.without_rowid) && reads(&def.pk));
            (replace(def.more.pk_fails) && (numbered || reads(&def.pk)))
                || def.indexes.iter().any(|ix| ix.unique && def.more.indexes.get(&ix.id).is_some_and(|m| replace(m.fails) && (numbered || reads(&ix.columns) || m.filter.is_some())))
        }
    }
}

/// Whether the table itself says what to do about a conflict (`UNIQUE ON CONFLICT REPLACE`).
fn declares_conflicts(def: &TableDef) -> bool {
    def.more.pk_fails.is_some() || def.more.indexes.values().any(|m| m.fails.is_some()) || def.columns.iter().any(|c| c.more.null_fails.is_some())
}

/// The first row but `own` whose entry in the index starts with these values.
fn other_in(view: View<'_>, def: &TableDef, ix: &IndexDef, prefix: &[u8], own: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
    let mut end = prefix.to_vec();
    end.push(K_END);
    let mut other = None;
    view.index_scan(def.id, ix.id, Bound::Included(prefix), Bound::Excluded(&end), &mut |k| {
        let pk = &k[key_prefix_len(k, ix.columns.len())..];
        if Some(pk) != own {
            other = Some(pk.to_vec());
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(other)
}

/// Bind an ON CONFLICT clause.
fn bind_upsert(cx: &Ctx, def: &TableDef, name: &str, u: &parse::Upsert) -> Result<Upsert> {
    let target = match &u.target {
        None => None,
        Some(parts) => Some(arbiter(cx, def, name, parts, u.index_filter.as_ref())?),
    };
    let update = match &u.update {
        None => None,
        Some((sets, filter)) => {
            let mut b = Binder::over_both(cx, def, name);
            let (mut cols, mut exprs) = (Vec::new(), Vec::new());
            for (c, e) in sets {
                let at = column(def, c)?;
                if def.columns.get(at).is_none_or(|c| c.more.generated.is_some()) {
                    return Err(err(format!("cannot UPDATE generated column \"{c}\"")));
                }
                cols.push(at);
                exprs.push(b.expr(e)?);
            }
            Some((cols, exprs, filter.as_ref().map(|f| b.expr(f)).transpose()?))
        }
    };
    Ok(Upsert { target, update })
}

/// What an ON CONFLICT clause names: the primary key, or a unique index on exactly these
/// columns and expressions (and, for a partial one, with this condition).
fn arbiter(cx: &Ctx, def: &TableDef, name: &str, parts: &[Expr], filter: Option<&Expr>) -> Result<Unique> {
    if filter.is_some() || parts.iter().any(|p| !matches!(p, Expr::Col(..))) {
        // (what an index is made of is compared with the values as they are)
        cx.unkept();
    }
    let mut b = Binder::over(cx, def, &[name]);
    let n = def.columns.len();
    let (mut columns, mut exprs) = (Vec::new(), Vec::new());
    for p in parts {
        match p {
            Expr::Col(None, c) if column(def, c).is_ok() => columns.push(column(def, c)? as u32),
            p => {
                let (b, t) = b.known(p)?;
                match b {
                    // (a COLLATE that is the column's own says nothing new)
                    B::Col(0, c) if c < n && t.nocase() == def.columns[c].more.nocase => columns.push(c as u32),
                    b => exprs.push((b, t.nocase())),
                }
            }
        }
    }
    columns.sort_unstable();
    let same = |have: &[u32]| {
        let mut plain: Vec<u32> = have.iter().copied().filter(|&c| c < EXPR).collect();
        plain.sort_unstable();
        plain == columns
    };
    if exprs.is_empty() && same(&def.pk) && !def.pk.is_empty() {
        return Ok(Unique::Key);
    }
    if exprs.is_empty() && def.pk.is_empty() && columns == [n as u32] {
        return Ok(Unique::Key);
    }
    let filter = filter.map(|f| b.expr(f)).transpose()?;
    for (i, ix) in def.indexes.iter().enumerate().filter(|(_, ix)| ix.unique && same(&ix.columns)) {
        let coded: Vec<u32> = ix.columns.iter().filter(|c| **c >= EXPR).map(|c| c - EXPR).collect();
        if coded.len() != exprs.len() {
            continue;
        }
        let partial = def.more.indexes.get(&ix.id).is_some_and(|m| m.filter.is_some());
        if !coded.is_empty() || partial {
            let compiled = def.compiled()?;
            if !coded.iter().all(|&c| compiled.parts.get(c as usize).is_some_and(|(p, fold)| exprs.iter().any(|(e, f)| f == fold && p.same(e)))) {
                continue;
            }
            if partial && !filter.as_ref().is_some_and(|f| compiled.filter_is(ix.id, f)) {
                continue;
            }
        }
        return Ok(Unique::Index(i));
    }
    Err(err("ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"))
}

// ---- references ----

/// The columns of the parent a reference names.
fn parent_columns(child: &TableDef, parent: &TableDef, r: &Reference) -> Result<Vec<u32>> {
    let mismatch = || err(format!("foreign key mismatch - \"{}\" referencing \"{}\"", child.name, parent.name));
    let columns: Vec<u32> = if r.parent.is_empty() { parent.pk.clone() } else { r.parent.iter().map(|c| parent.col(c).map(|i| i as u32).ok_or_else(mismatch)).collect::<Result<_>>()? };
    if columns.len() != r.columns.len() || columns.is_empty() || parent_key(parent, &columns).is_none() {
        return Err(mismatch());
    }
    Ok(columns)
}

/// What finds a parent by these columns: its primary key (None) or a unique index.
fn parent_key<'d>(parent: &'d TableDef, columns: &[u32]) -> Option<Option<&'d IndexDef>> {
    let same = |have: &[u32]| have.len() == columns.len() && columns.iter().all(|c| have.contains(c));
    if same(&parent.pk) {
        return Some(None);
    }
    parent.indexes.iter().find(|ix| ix.unique && same(&ix.columns) && !parent.more.indexes.get(&ix.id).is_some_and(|m| m.filter.is_some())).map(Some)
}

/// Where SQLite looks for the table a reference names: where the table that refers is.
fn schema_of(child: &TableDef) -> &'static str {
    if child.is_temp() {
        "temp"
    } else {
        "main"
    }
}

/// Whether the row a reference names is there.
fn parent_is_there(view: View<'_>, child: &TableDef, r: &Reference, values: &[Value]) -> Result<bool> {
    let parent = view.catalog().get(&r.table).ok_or_else(|| err(format!("no such table: {}.{}", schema_of(child), r.table)))?;
    let columns = parent_columns(child, parent, r)?;
    let index = parent_key(parent, &columns).expect("checked with the columns");
    let order = index.map_or(&parent.pk, |ix| &ix.columns);
    let mut key = Vec::new();
    for c in order {
        let at = columns.iter().position(|p| p == c).expect("the same columns");
        match key_value(values[at].clone(), parent.key_type(*c)) {
            KeyVal::Val(v) => encode_key_as(&v, parent.key_as(*c), &mut key)?,
            _ => return Ok(false),
        }
    }
    match index {
        None => Ok(view.with(parent.id, &key, |_| Ok(()))?.is_some()),
        Some(ix) => Ok(other_in(view, parent, ix, &key, None)?.is_some()),
    }
}

/// The rows of `child` that refer through `r` to one of these keys of `parent`: their keys,
/// themselves, and which of the keys it is. `any`: one is enough.
#[allow(clippy::type_complexity)]
fn children(view: View<'_>, child: &TableDef, r: &Reference, parent: &TableDef, columns: &[u32], keys: &[(Vec<Value>, Option<Vec<Value>>)], any: bool) -> Result<Vec<(Vec<u8>, Row, usize)>> {
    let mut out = Vec::new();
    let whole = |key: &[u8], mut row: Row| {
        if child.pk.is_empty() {
            row.push(key_int(key).map_or(Value::Null, Value::Int));
        }
        row
    };
    // an index of the child that starts with the referring columns and compares them the same
    let k = r.columns.len();
    let alike = |have: &[u32]| have.len() >= k && have[..k].iter().all(|c| r.columns.iter().position(|o| o == c).is_some_and(|at| child.key_as(*c).fold == parent.key_as(columns[at]).fold));
    let path: Option<Option<&IndexDef>> = if alike(&child.pk) { Some(None) } else { child.indexes.iter().find(|ix| alike(&ix.columns) && !child.more.indexes.get(&ix.id).is_some_and(|m| m.filter.is_some())).map(Some) };
    if let Some(index) = path {
        let order = &index.map_or(&child.pk, |ix| &ix.columns)[..k];
        'keys: for (at, (values, _)) in keys.iter().enumerate() {
            let mut lo = Vec::new();
            for c in order {
                let i = r.columns.iter().position(|o| o == c).expect("the same columns");
                match key_value(values[i].clone(), child.key_type(*c)) {
                    KeyVal::Val(v) => encode_key_as(&v, child.key_as(*c), &mut lo)?,
                    _ => continue 'keys,
                }
            }
            let mut hi = lo.clone();
            hi.push(K_END);
            let mut pks: Vec<Vec<u8>> = Vec::new();
            match index {
                None => view.scan(child.id, Bound::Included(&lo), Bound::Excluded(&hi), &mut |key, _| {
                    pks.push(key.to_vec());
                    Ok(!any)
                })?,
                Some(ix) => view.index_scan(child.id, ix.id, Bound::Included(&lo), Bound::Excluded(&hi), &mut |key| {
                    pks.push(key[key_prefix_len(key, ix.columns.len())..].to_vec());
                    Ok(!any)
                })?,
            }
            for pk in pks {
                if let Some(row) = view.with(child.id, &pk, |row| child.decode_ref(&row, usize::MAX))? {
                    let row = whole(&pk, row);
                    out.push((pk, row, at));
                }
            }
            if any && !out.is_empty() {
                break;
            }
        }
        return Ok(out);
    }
    // otherwise the child is read once, whatever the number of keys
    let normal = |v: &Value, c: u32| {
        let col = &parent.columns[c as usize];
        let v = col.ty.store(v.clone()).unwrap_or_else(|_| v.clone());
        HKey::of(&if col.more.nocase { v.fold() } else { v })
    };
    let wanted: HashMap<Vec<HKey>, usize> = keys.iter().enumerate().map(|(at, (values, _))| (values.iter().zip(columns).map(|(v, &c)| normal(v, c)).collect(), at)).collect();
    view.scan(child.id, Bound::Unbounded, Bound::Unbounded, &mut |key, stored| {
        let row = child.decode_ref(&stored, usize::MAX)?;
        if r.columns.iter().any(|&c| row[c as usize].is_null()) {
            return Ok(true);
        }
        let named: Vec<HKey> = r.columns.iter().zip(columns).map(|(&c, &p)| normal(&row[c as usize], p)).collect();
        if let Some(&at) = wanted.get(&named) {
            out.push((key.to_vec(), whole(key, row), at));
            return Ok(!any);
        }
        Ok(true)
    })?;
    Ok(out)
}

/// Look at references that were noted: an error if one names a row that is not there and the
/// row that names it still is.
pub fn check(view: View<'_>, owed: &[Owed]) -> Result<()> {
    let mut missing: Vec<((u32, usize), Vec<(Vec<Value>, Option<Vec<Value>>)>)> = Vec::new();
    for o in owed {
        let Some(child) = view.catalog().by_id(o.table) else { continue };
        let Some(r) = child.more.references.get(o.reference) else { continue };
        if view.catalog().get(&r.table).is_some() && parent_is_there(view, child, r, &o.values)? {
            continue;
        }
        let of = (o.table, o.reference);
        match missing.iter_mut().find(|(m, _)| *m == of) {
            Some((_, keys)) => keys.push((o.values.clone(), None)),
            None => missing.push((of, vec![(o.values.clone(), None)])),
        }
    }
    for ((table, reference), keys) in missing {
        let child = view.catalog().by_id(table).expect("looked up above");
        let r = &child.more.references[reference];
        let left = match view.catalog().get(&r.table) {
            Some(parent) => children(view, child, r, parent, &parent_columns(child, parent, r)?, &keys, true)?,
            // (the parent was dropped: the rows that name it are looked for by their own values)
            None => children(view, child, r, child, &r.columns, &keys, true)?,
        };
        if !left.is_empty() {
            return Err(failed("FOREIGN KEY constraint failed".into()));
        }
    }
    Ok(())
}

/// The rows of a table (or of all) whose reference names nothing: the table, the number of
/// the row, the table it names and which of its references it is. Row after row, and the
/// references of each from the last declared, which is number 0 (as `foreign_key_list` has
/// them).
pub fn broken_references(view: View<'_>, only: Option<&str>) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    for def in view.catalog().tables.values().filter(|t| only.is_none_or(|o| same_name(o, &t.name))) {
        if def.more.references.is_empty() {
            continue;
        }
        view.scan(def.id, Bound::Unbounded, Bound::Unbounded, &mut |key, stored| {
            let row = def.decode_ref(&stored, usize::MAX)?;
            for (fkid, r) in def.more.references.iter().rev().enumerate() {
                let values: Vec<Value> = r.columns.iter().map(|&c| row[c as usize].clone()).collect();
                let fine = values.iter().any(Value::is_null) || (view.catalog().get(&r.table).is_some() && parent_is_there(view, def, r, &values)?);
                if !fine {
                    let number = if def.int_key() { key_int(key).map_or(Value::Null, Value::Int) } else { Value::Null };
                    out.push(vec![Value::Text(def.name.clone()), number, Value::Text(r.table.clone()), Value::Int(fkid as i64)]);
                }
            }
            Ok(true)
        })?;
    }
    Ok(out)
}

/// Bind a statement of a trigger as it would be run, without running it: for what ALTER
/// TABLE leaves behind.
pub fn probe(cx: &Ctx, spec: &TriggerSpec) -> Result<()> {
    if let Some(when) = &spec.when {
        Binder::new(cx).expr(when)?;
    }
    for s in &spec.body {
        let (with, table, alias, filter, exprs, columns, from): (&[parse::Cte], &str, Option<String>, Option<&Expr>, Vec<&Expr>, Vec<&String>, &[From]) = match s {
            Stmt::Query(q) => {
                Binder::new(cx).query(q)?;
                continue;
            }
            Stmt::Insert(i) => {
                if let Some(q) = &i.source {
                    let mut b = Binder::new(cx);
                    b.with(&i.with);
                    b.query(q)?;
                }
                if let Some(def) = cx.view().catalog().get(&i.table) {
                    for u in &i.upserts {
                        bind_upsert(cx, def, i.alias.as_deref().unwrap_or(&def.name), u)?;
                    }
                }
                (&i.with, &i.table, None, None, Vec::new(), i.columns.iter().flatten().collect(), &[])
            }
            Stmt::Update(u) => (&u.with, &u.table, u.alias.clone(), u.filter.as_ref(), u.sets.iter().map(|(_, e)| e).collect(), u.sets.iter().map(|(c, _)| c).collect(), &u.from),
            Stmt::Delete(d) => (&d.with, &d.table, d.alias.clone(), d.filter.as_ref(), Vec::new(), Vec::new(), &[]),
            _ => continue,
        };
        let mut items = vec![From::table(table, alias)];
        items.extend(from.iter().cloned());
        exec::bind_matching(cx, with, items, filter, &exprs)?;
        if let Some(def) = cx.view().catalog().get(table) {
            for c in columns {
                column(def, c)?;
            }
        }
    }
    Ok(())
}

/// What a write would read and how, without writing.
pub fn explain(cx: &Ctx, stmt: &Stmt) -> Result<Rows> {
    let (with, from, filter) = match stmt {
        Stmt::Insert(i) => {
            return match &i.source {
                Some(q) => {
                    let mut q = q.clone();
                    q.with.splice(0..0, i.with.iter().cloned());
                    exec::explain(cx, &q)
                }
                None => Ok(rows_of(vec!["step".into()], vec![vec![Value::Text("one row of defaults".into())]])),
            }
        }
        Stmt::Update(u) => {
            let mut from = vec![From::table(&u.table, u.alias.clone())];
            from.extend(u.from.iter().cloned());
            (&u.with, from, &u.filter)
        }
        Stmt::Delete(d) => (&d.with, vec![From::table(&d.table, d.alias.clone())], &d.filter),
        _ => return Err(err("EXPLAIN takes a SELECT, INSERT, UPDATE or DELETE")),
    };
    let items = vec![Item::Expr(Expr::Lit(Value::Int(1)), None, "1".into())];
    let select = Select { items, from, filter: filter.clone(), ..Select::default() };
    exec::explain(cx, &Query { with: with.clone(), ..Query::of(Body::Select(Box::new(select))) })
}

impl From {
    pub fn table(name: &str, alias: Option<String>) -> From {
        From { source: Source::Table(name.to_string()), alias, join: Join::Inner, on: None, using: Vec::new(), natural: false }
    }
}

/// Whether a value counts as false for a CHECK (NULL does not).
pub fn denies(v: &Value) -> Result<bool> {
    Ok(truth(v)? == Some(false))
}
