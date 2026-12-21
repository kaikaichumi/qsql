//! What a program gives SQL beside scalar functions (`Database::create_function`): aggregates,
//! which may also run over a window, and collations.
//!
//! A plan holds a program's aggregate by a weak reference and its collation by the number it
//! was registered under, so a kept plan keeps neither alive: what the program takes back is
//! gone at once, and giving it again makes the plans bound before be bound again
//! (`Functions::version`).
//!
//! A program's collation is a function of two texts. Sorting, comparing and grouping under it
//! do not call it for every pair of rows: each statement keeps the texts it has met in the
//! collation's order (`Order`), placing a new one by a binary search that calls the function,
//! and compares and groups texts by their places. Every comparison of a statement thus agrees
//! with one order whatever the function answers (Rust's sorts may panic on an order that
//! contradicts itself), and the function is called some log2(n) times for each distinct text
//! of the statement, not once for each comparison.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, PoisonError, RwLock, Weak};

use super::eval::{compare, compare_loose, err, holds, AggKind, AggState};
use super::parse::{AlterTable, Expr, Op, Stmt};
use crate::db::Core as Database;
use crate::error::{Error, Result};
use crate::value::{HKey, Value};

/// A collation a program gives to SQL: the order of two texts. What it fails with fails the
/// statement that compared them (the comparison counts as equal meanwhile).
pub type CollationFn = Arc<dyn Fn(&str, &str) -> Result<Ordering> + Send + Sync>;

/// An aggregate a program gives to SQL.
pub trait Aggregate: Send + Sync {
    /// The state of one group (or of a window's partition) before its first row. Nothing of
    /// the program needs to run yet: SQLite's aggregates make their state at the first row.
    fn start(&self) -> Box<dyn Accumulator>;

    /// Whether it has `value` and `inverse`, which a window function needs.
    fn window(&self) -> bool;
}

/// One group's state of an aggregate.
pub trait Accumulator {
    /// One row: the values of the arguments.
    fn step(&mut self, args: &[Value]) -> Result<()>;
    /// Take back a row `step` was given: the window's frame has moved past it.
    fn inverse(&mut self, args: &[Value]) -> Result<()>;
    /// The result of the rows so far; more may follow.
    fn value(&mut self) -> Result<Value>;
    /// The result; the state is not used again. Called also when no row came.
    fn finish(&mut self) -> Result<Value>;
}

pub type AggregateFn = Arc<dyn Aggregate>;

/// How texts are compared. Values of other types compare as they do without a collation,
/// before texts (numbers) or after them (BLOBs), as in SQLite. In the plans, fields named
/// `fold` hold one (they told NOCASE from BINARY before there were others).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Collation {
    #[default]
    Binary,
    /// A to Z as a to z.
    NoCase,
    /// Spaces at the end do not count.
    RTrim,
    /// A program's, by the number it was registered under (`Registered`).
    User(u32),
}

/// The collation a name names: a program's of that name before the built-in one, as in SQLite.
/// `db` is None for the expressions of a table's declaration, which have the built-in ones
/// only (they are bound where no program's are known, when the file is opened).
pub(super) fn collation(db: Option<&Database>, name: &str) -> Result<Collation> {
    let lower = name.to_ascii_lowercase();
    if let Some(slot) = db.and_then(|db| db.collation_slot(&lower)) {
        return Ok(Collation::User(slot));
    }
    match lower.as_str() {
        "binary" => Ok(Collation::Binary),
        "nocase" => Ok(Collation::NoCase),
        "rtrim" => Ok(Collation::RTrim),
        _ if db.is_none() => Err(err(format!("COLLATE {name}: a CHECK constraint, a generated column and an index compare by BINARY, NOCASE or RTRIM only"))),
        _ => Err(err(format!("no such collation sequence: {name}"))),
    }
}

/// The value standing for every value the collation finds equal to this one, for hashing
/// and equality: a text with A to Z in lower case (NOCASE), without its spaces at the end
/// (RTRIM), the first text of its kind the statement met (a program's).
pub fn key(c: Collation, v: Value) -> Value {
    match (c, v) {
        (Collation::NoCase, v) => v.fold(),
        (Collation::RTrim, Value::Text(mut t)) => {
            t.truncate(t.trim_end_matches(' ').len());
            Value::Text(t)
        }
        (Collation::User(slot), Value::Text(t)) => Value::Text(first_of_kind(slot, &t)),
        (_, v) => v,
    }
}

/// The hash key of a value under a collation.
#[inline]
pub fn hkey(c: Collation, v: Value) -> HKey {
    match c {
        Collation::Binary => HKey::of(&v),
        Collation::NoCase => HKey::of(&v.fold()),
        c => hkey_by(c, v),
    }
}

// (out of line: the loops that compare by BINARY and NOCASE stay as small as they were)
#[cold]
#[inline(never)]
fn hkey_by(c: Collation, v: Value) -> HKey {
    HKey::of(&key(c, v))
}

/// `Value::sort_cmp` under a collation.
#[inline]
pub fn sort_cmp(c: Collation, a: &Value, b: &Value) -> Ordering {
    match c {
        Collation::Binary => a.sort_cmp(b),
        Collation::NoCase => a.sort_cmp_nocase(b),
        c => sort_cmp_by(c, a, b),
    }
}

#[cold]
#[inline(never)]
fn sort_cmp_by(c: Collation, a: &Value, b: &Value) -> Ordering {
    match (c, a, b) {
        (Collation::RTrim, Value::Text(x), Value::Text(y)) => x.trim_end_matches(' ').cmp(y.trim_end_matches(' ')),
        (Collation::User(slot), Value::Text(x), Value::Text(y)) => cmp_texts(slot, x, y),
        _ => a.sort_cmp(b),
    }
}

/// `a op b` with `op` one of < <= > >= under a program's collation (`B::Collated`); with
/// another value than two texts as the comparison without a collation does.
pub fn compare_by(op: Op, a: &Value, b: &Value, slot: u32, loose: bool) -> Result<Value> {
    match (a, b) {
        (Value::Text(x), Value::Text(y)) => Ok(Value::Bool(holds(op, cmp_texts(slot, x, y)))),
        _ if loose => Ok(compare_loose(op, a, b)),
        _ => compare(op, a, b),
    }
}

// ---- the collations of programs ----

static NEXT: AtomicU32 = AtomicU32::new(0);

/// The functions of the collations programs registered, by their numbers: what a statement
/// finds a collation's function by, the plan holding the number alone.
static SLOTS: RwLock<BTreeMap<u32, CollationFn>> = RwLock::new(BTreeMap::new());

/// A program's collation as a database holds it under its name: its function can be found
/// by its number while this lives.
pub(crate) struct Registered(u32);

impl Registered {
    pub fn new(f: CollationFn) -> Registered {
        let slot = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
        SLOTS.write().unwrap_or_else(PoisonError::into_inner).insert(slot, f);
        Registered(slot)
    }

    pub fn slot(&self) -> u32 {
        self.0
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        SLOTS.write().unwrap_or_else(PoisonError::into_inner).remove(&self.0);
    }
}

/// The texts one collation compared in the statements running on a thread, in its order.
/// Texts it finds equal are of one kind (a class), which has the place of all of them.
#[derive(Default)]
struct Order {
    /// Each text met, and its kind.
    kind: HashMap<String, u32>,
    /// Each kind: the first text met of it, and its place among the kinds.
    kinds: Vec<(String, u32)>,
    /// The kinds from the least to the greatest.
    sorted: Vec<u32>,
}

impl Order {
    fn known(&self, t: &str) -> Option<u32> {
        self.kind.get(t).copied()
    }

    fn place(&self, kind: u32) -> u32 {
        self.kinds[kind as usize].1
    }

    /// The kind of a text: one the collation finds it equal to, or a new one put where a
    /// binary search among the kinds places it.
    fn kind_of(&mut self, t: &str, cmp: &mut dyn FnMut(&str, &str) -> Ordering) -> u32 {
        if let Some(k) = self.known(t) {
            return k;
        }
        let (mut lo, mut hi) = (0, self.sorted.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let k = self.sorted[mid];
            match cmp(t, &self.kinds[k as usize].0) {
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
                Ordering::Equal => {
                    self.kind.insert(t.to_owned(), k);
                    return k;
                }
            }
        }
        let k = self.kinds.len() as u32;
        self.kinds.push((t.to_owned(), lo as u32));
        self.sorted.insert(lo, k);
        for (p, &later) in self.sorted.iter().enumerate().skip(lo + 1) {
            self.kinds[later as usize].1 = p as u32;
        }
        self.kind.insert(t.to_owned(), k);
        k
    }
}

/// The orders of the statements running on a thread.
#[derive(Default)]
struct Orders {
    /// How deep statements are nested (a function a statement calls may run others): the
    /// orders are forgotten when the outermost ends.
    depth: usize,
    of: HashMap<u32, Order>,
    /// The first error a collation's function gave, and the depth of the statement it gave it
    /// to.
    failed: Option<(usize, Error)>,
}

thread_local! {
    static ORDERS: RefCell<Orders> = RefCell::default();
}

/// Run `f` with the order of the collation numbered `slot` and a comparison that calls its
/// function. The order is taken out meanwhile, since the function may run statements too.
fn with_order<T>(slot: u32, f: impl FnOnce(&mut Order, &mut dyn FnMut(&str, &str) -> Ordering) -> T) -> T {
    let mut order = ORDERS.with(|o| o.borrow_mut().of.remove(&slot)).unwrap_or_default();
    let func = SLOTS.read().unwrap_or_else(PoisonError::into_inner).get(&slot).cloned();
    let mut cmp = |a: &str, b: &str| match &func {
        Some(func) => func(a, b).unwrap_or_else(|e| {
            failed(e);
            Ordering::Equal
        }),
        None => {
            failed(err("a collation was taken back while a statement compared by it"));
            Ordering::Equal
        }
    };
    let out = f(&mut order, &mut cmp);
    ORDERS.with(|o| o.borrow_mut().of.insert(slot, order));
    out
}

fn failed(e: Error) {
    ORDERS.with(|o| {
        let mut o = o.borrow_mut();
        let depth = o.depth;
        o.failed.get_or_insert((depth, e));
    });
}

fn cmp_texts(slot: u32, a: &str, b: &str) -> Ordering {
    let known = ORDERS.with(|o| {
        let o = o.borrow();
        let order = o.of.get(&slot)?;
        Some(order.place(order.known(a)?).cmp(&order.place(order.known(b)?)))
    });
    known.unwrap_or_else(|| {
        with_order(slot, |order, cmp| {
            let (x, y) = (order.kind_of(a, cmp), order.kind_of(b, cmp));
            order.place(x).cmp(&order.place(y))
        })
    })
}

fn first_of_kind(slot: u32, t: &str) -> String {
    let known = ORDERS.with(|o| {
        let o = o.borrow();
        let order = o.of.get(&slot)?;
        Some(order.kinds[order.known(t)? as usize].0.clone())
    });
    known.unwrap_or_else(|| {
        with_order(slot, |order, cmp| {
            let k = order.kind_of(t, cmp);
            order.kinds[k as usize].0.clone()
        })
    })
}

/// While it lives a statement runs on this thread (`sql::execute`).
pub(crate) struct Statement(());

impl Statement {
    pub fn begin() -> Statement {
        ORDERS.with(|o| o.borrow_mut().depth += 1);
        Statement(())
    }

    /// The statement's result, unless a collation's function failed while it ran.
    pub fn end<T>(self, out: Result<T>) -> Result<T> {
        let failed = ORDERS.with(|o| {
            let mut o = o.borrow_mut();
            let depth = o.depth;
            if o.failed.as_ref().is_some_and(|(at, _)| *at == depth) {
                o.failed.take().map(|(_, e)| e)
            } else {
                None
            }
        });
        match failed {
            Some(e) => Err(e),
            None => out,
        }
    }
}

impl Drop for Statement {
    fn drop(&mut self) {
        let _ = ORDERS.try_with(|o| {
            let mut o = o.borrow_mut();
            o.depth -= 1;
            if o.depth == 0 {
                o.of.clear();
                o.failed = None;
            }
        });
    }
}

// ---- the aggregates of programs ----

/// A program's aggregate as a plan holds it.
#[derive(Clone)]
pub struct UserAgg {
    name: Arc<str>,
    f: Weak<dyn Aggregate>,
}

impl UserAgg {
    pub fn new(name: &str, f: &AggregateFn) -> UserAgg {
        UserAgg { name: name.into(), f: Arc::downgrade(f) }
    }

    pub(super) fn start(&self) -> Result<Box<dyn Accumulator>> {
        // (taken back while the statement ran: SQLite refuses to take back a function then)
        self.f.upgrade().map(|f| f.start()).ok_or_else(|| err(format!("no such function: {}", self.name)))
    }

    /// An error of the program's code, as the statement reports it (as for a scalar function).
    pub(super) fn failed(&self, e: Error) -> Error {
        err(format!("{}(): {}", self.name, e.said()))
    }
}

/// An aggregate while its group is read: a built-in one, or a program's.
pub(super) enum Acc {
    Built(AggState),
    User(Run),
}

/// A program's aggregate while its group is read; its state is made at the first row.
pub(super) struct Run {
    agg: UserAgg,
    state: Option<Box<dyn Accumulator>>,
    /// DISTINCT: the values seen, under the collation of the argument.
    seen: Option<HashSet<HKey>>,
    fold: Collation,
}

impl Run {
    fn state(&mut self) -> Result<&mut Box<dyn Accumulator>> {
        if self.state.is_none() {
            self.state = Some(self.agg.start()?);
        }
        Ok(self.state.as_mut().expect("made above"))
    }

    // (out of line, as the other paths of a program's collation: the loops of the built-in
    // aggregates stay as they were)
    #[inline(never)]
    fn update(&mut self, args: &[Value]) -> Result<()> {
        if let (Some(seen), Some(v)) = (&mut self.seen, args.first()) {
            // (NULL is given once, as in SQLite)
            if !seen.insert(hkey(self.fold, v.clone())) {
                return Ok(());
            }
        }
        let agg = self.agg.clone();
        self.state()?.step(args).map_err(|e| agg.failed(e))
    }

    fn finish(mut self) -> Result<Value> {
        let agg = self.agg.clone();
        self.state()?.finish().map_err(|e| agg.failed(e))
    }
}

impl Acc {
    pub fn new(kind: AggKind, distinct: bool, fold: Collation, user: Option<&UserAgg>) -> Acc {
        match user {
            Some(agg) => Acc::User(Run { agg: agg.clone(), state: None, seen: distinct.then(HashSet::new), fold }),
            None => Acc::Built(AggState::new(kind, distinct, fold)),
        }
    }

    #[inline]
    pub fn update(&mut self, args: &[Value]) -> Result<()> {
        match self {
            Acc::Built(s) => s.update(args),
            Acc::User(r) => r.update(args),
        }
    }

    /// `AggState::takes`: only min() and max() take a row's place.
    pub fn takes(&self, args: &[Value]) -> bool {
        match self {
            Acc::Built(s) => s.takes(args),
            Acc::User(_) => false,
        }
    }

    pub fn finish(self) -> Result<Value> {
        match self {
            Acc::Built(s) => s.finish(),
            Acc::User(r) => r.finish(),
        }
    }
}

// ---- what a table or an index declares ----

/// Refuse a collation a column or an index is declared with that it cannot keep: the file
/// keeps whether a column is NOCASE and no other collation, so RTRIM and a program's would
/// need another file format. One no program registered is unknown, as in SQLite. (BINARY and
/// NOCASE, and the expressions of CHECK and generated columns, are bound where they are kept.)
pub(super) fn refuse_declared(db: &Database, stmt: &Stmt) -> Result<()> {
    let refuse = |what: &str, name: &str, instead: &str| -> Result<()> {
        let lower = name.to_ascii_lowercase();
        if lower != "rtrim" && db.collation_slot(&lower).is_none() {
            return Err(err(format!("no such collation sequence: {name}")));
        }
        Err(err(format!("{what} can be declared COLLATE BINARY or NOCASE only: COLLATE {name} would need another file format; a query compares by it without one ({instead})")))
    };
    match stmt {
        Stmt::CreateTable(t) => {
            for c in &t.columns {
                if let Some(name) = &c.collation {
                    refuse("a column", name, &format!("{} COLLATE {name}", c.name))?;
                }
            }
        }
        Stmt::AlterTable(_, AlterTable::Add(c, ..), _) => {
            if let Some(name) = &c.collation {
                refuse("a column", name, &format!("{} COLLATE {name}", c.name))?;
            }
        }
        Stmt::CreateIndex(ix) => {
            fn named<'e>(e: &'e Expr, out: &mut Vec<&'e str>) {
                if let Expr::Collate(_, name) = e {
                    if !name.eq_ignore_ascii_case("binary") && !name.eq_ignore_ascii_case("nocase") {
                        out.push(name);
                    }
                }
                e.each(&mut |x| named(x, out));
            }
            for p in &ix.parts {
                let mut found = Vec::new();
                named(&p.expr, &mut found);
                if let Some(name) = found.first() {
                    refuse("an index", name, &format!("ORDER BY {}", p.text))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A bound expression stays the size it was before the nodes of collations came: a larger
    /// one made scans slower.
    #[test]
    fn bound_expressions_stay_small() {
        assert_eq!(std::mem::size_of::<super::super::exec::B>(), 72);
    }
}
