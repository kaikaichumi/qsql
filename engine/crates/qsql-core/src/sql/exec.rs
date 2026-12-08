//! Binding and execution of queries and of the statements that change tables.
//!
//! A query is first bound (`Binder`): every name is resolved to a position, every subquery
//! becomes a plan that knows which enclosing columns it reads, and every WHERE condition is
//! split into conjuncts that know which FROM items they touch. Execution (`Ctx`) then joins
//! the FROM items in the order written, applying each conjunct as soon as its items are
//! there: a condition on one table goes into that table's scan (through the primary key or
//! an index when its shape allows), an equality between two tables becomes an index lookup
//! or a hash join.
//!
//! A block whose FROM starts with `retrieve(...)` ranks before it joins: its WHERE conditions
//! and inner joins decide which chunks are eligible *before* the top k is taken (attribute
//! conditions as a column filter, joins and `IN (subquery)` on `doc_id` as a set of
//! documents), so the block returns k rows whenever k eligible chunks exist. A condition
//! that cannot be applied before the top k is an error, not a silent filter afterwards.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::rc::Rc;
use std::sync::Arc;

use super::eval::{agg_by_name, arith, call, cast, compare, err, from_truth, func_by_name, like, negate, truth, AggKind, AggState, Func};
use super::parse::{Body, ColumnSpec, Expr, Item, Join, OnConflict, Op, OrderItem, Query, RetrievalSpec, Select, SetOp, Source};
use crate::table::{Fill, TableOp};
use super::Rows;
use crate::bitmap::Bitmap;
use crate::db::Core as Database;
use crate::error::Result;
use crate::filter::{CmpOp, Filter, TENANT};
use crate::model::{AttrType, AttrValue, Channel, Fusion, Plan as SearchPlan, Query as Search};
use crate::retrieval;
use crate::state::{Space, State};
use crate::table::{rowid_key, Chunking, ColumnDef, IndexDef, Overlay, RetrievalDef, TableDef, VectorSource, View};
use crate::value::{encode_key, encode_keys, encode_row, encode_value, key_int, key_prefix_len, HKey, Type, Value, K_END, K_NOT_NULL, K_NULL};

pub type Row = Vec<Value>;

static NULL: Value = Value::Null;

/// The rows a bound expression can read: the current block's row and the rows of the blocks
/// around it.
#[derive(Clone, Copy)]
pub struct Env<'e> {
    row: &'e [Value],
    up: Option<&'e Env<'e>>,
}

impl Env<'_> {
    pub const ROOT: Env<'static> = Env { row: &[], up: None };

    fn get(&self, up: usize, idx: usize) -> &Value {
        let mut e = self;
        for _ in 0..up {
            match e.up {
                Some(p) => e = p,
                None => return &NULL,
            }
        }
        e.row.get(idx).unwrap_or(&NULL)
    }
}

/// A bound expression.
#[derive(Clone)]
pub enum B {
    Lit(Value),
    /// Column `1` of the row `0` blocks up.
    Col(usize, usize),
    Neg(Box<B>),
    Not(Box<B>),
    Bin(Op, Box<B>, Box<B>),
    IsNull(Box<B>, bool),
    InList(Box<B>, Vec<B>, bool),
    InSub(Box<B>, Rc<Plan>, bool),
    Like(Box<B>, Box<B>, bool, bool),
    Case(Option<Box<B>>, Vec<(B, B)>, Option<Box<B>>),
    Cast(Box<B>, Type),
    Func(Func, Vec<B>),
    Exists(Rc<Plan>),
    Scalar(Rc<Plan>),
}

/// A bound query.
pub struct Plan {
    id: usize,
    /// Columns of enclosing blocks the query reads: (blocks above the one it is evaluated
    /// in, column). Empty for a query that runs once.
    outer: Vec<(usize, usize)>,
    pub names: Vec<String>,
    body: PBody,
    /// For a set operation or VALUES; a SELECT orders itself.
    order: Vec<POrder>,
    limit: Option<B>,
    offset: Option<B>,
}

enum PBody {
    Select(Box<PSelect>),
    Set(SetOp, bool, Box<PBody>, Box<PBody>),
    Values(Vec<Vec<B>>),
}

/// `column op value` with the value free of the column's own FROM item: usable as a key.
#[derive(Clone)]
struct KeyCmp {
    col: usize,
    op: Op,
    val: B,
    mask: u64,
}

/// One conjunct of a WHERE or ON condition.
struct Conj {
    e: B,
    /// FROM items of this block the conjunct reads.
    mask: u64,
    keys: Vec<KeyCmp>,
    /// `column IN (values)`: the column, the values and the FROM items the values read.
    inlist: Option<(usize, Vec<B>, u64)>,
    /// For `a = b`: the FROM items each side reads.
    sides: Option<(u64, u64)>,
    /// Columns of the first FROM item the conjunct reads (for a retrieval's pushdown).
    first: Vec<usize>,
}

enum PKind {
    Table(Arc<TableDef>),
    Sub(Rc<Plan>),
    Retrieve,
}

struct PSource {
    name: String,
    kind: PKind,
    off: usize,
    width: usize,
    join: Join,
    /// The ON conjuncts of a LEFT JOIN (an inner join's are WHERE conjuncts).
    on: Vec<Conj>,
    /// Leading columns anything reads.
    need: usize,
    used: Vec<bool>,
}

enum OrderKey {
    Out(usize),
    Expr(B),
}

struct POrder {
    key: OrderKey,
    desc: bool,
    nulls_first: bool,
}

struct PAgg {
    kind: AggKind,
    arg: Option<B>,
    sep: Option<B>,
    distinct: bool,
}

struct PGroup {
    keys: Vec<B>,
    aggs: Vec<PAgg>,
    having: Option<B>,
}

struct PRetrieve {
    args: Vec<(String, B)>,
    fusion: Option<Fusion>,
    principal: Option<String>,
    approx: Option<f64>,
    /// The space searched: the documents' (0) or a retrieval index's.
    space: u32,
    /// A retrieval index over a table, with the table: its columns follow the retrieval's
    /// own in the item's row.
    index: Option<(Arc<RetrievalDef>, Arc<TableDef>)>,
    /// The number of the generation searched (1 for the documents).
    generation: u32,
}

/// What an inner join ties a retrieval to: its documents, its chunks, or a column of the
/// table the index is over.
#[derive(Clone, Copy, PartialEq)]
enum Tie {
    Doc,
    Chunk,
    Column(usize),
}

struct PSelect {
    sources: Vec<PSource>,
    width: usize,
    conj: Vec<Conj>,
    group: Option<PGroup>,
    items: Vec<B>,
    distinct: bool,
    order: Vec<POrder>,
    retrieve: Option<PRetrieve>,
}

// Columns of retrieve(): the ranking, then what is stored for the chunk.
const R_RANK: usize = 0;
const R_CHUNK: usize = 1;
const R_DOC: usize = 2;
const R_VERSION: usize = 3;
const R_SCORE: usize = 4;
const R_DETAILS: usize = 5;
const R_TEXT: usize = 6;
const R_TENANT: usize = 7;
const R_ORDINAL: usize = 8;
/// Whether the chunk has no vector yet (found by its text alone).
const R_PENDING: usize = 9;
/// The generation of the retrieval index that answered (1 for the documents).
const R_GENERATION: usize = 10;
/// The first attribute (the documents' space) or the first column of the table (an index).
const R_ATTR: usize = 11;
const R_NAMES: [&str; 11] = ["rank", "chunk_id", "doc_id", "version", "score", "details", "text", "tenant", "ordinal", "pending", "generation"];
/// What `*` means for a retrieval: the columns of a hit.
const R_STAR: [usize; 4] = [R_CHUNK, R_DOC, R_VERSION, R_SCORE];

/// How the last retrieval of a statement was answered.
pub struct Retrieval {
    pub strategy: String,
    pub plan: SearchPlan,
    pub eligible: usize,
    pub estimated_recall: f64,
    /// Set when it was answered by less than its default: why (see `Ctx::settle`).
    pub fallback: Option<String>,
}

pub struct Ctx<'a> {
    pub db: &'a Database,
    pub st: &'a State,
    pub view: View<'a>,
    pub params: &'a [Value],
    results: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
    sets: RefCell<HashMap<usize, Rc<(HashSet<HKey>, bool)>>>,
    next_plan: RefCell<usize>,
    pub steps: RefCell<Option<Vec<String>>>,
    pub retrieval: RefCell<Option<Retrieval>>,
    /// Why the retrieval being prepared is answered by less than its default (`settle` sets
    /// it, `retrieve_rows` takes it into `retrieval`).
    fallback: RefCell<Option<String>>,
}

// ---- binding ----

struct ScopeCol {
    table: String,
    name: String,
    /// None: the column is not available here (not a grouping key).
    idx: Option<usize>,
    /// Reachable only as `table.name` (a table column behind a retrieval column of the same
    /// name).
    qualified: bool,
}

#[derive(Default)]
struct Scope {
    cols: Vec<ScopeCol>,
}

struct AggCtx {
    depth: usize,
    group: Vec<Expr>,
    /// The block's rows before grouping, swapped in while an aggregate's argument is bound.
    input: Scope,
    aggs: Vec<PAgg>,
    inside: bool,
}

pub struct Binder<'c, 'a> {
    cx: &'c Ctx<'a>,
    scopes: Vec<Scope>,
    /// Every column resolved so far: (scope position, column).
    refs: Vec<(usize, usize)>,
    ctes: Vec<(String, Rc<Plan>)>,
    agg: Option<AggCtx>,
    /// Decode whole rows (the statement rewrites them).
    whole_rows: bool,
}

fn split(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Bin(Op::And, a, b) => {
            split(a, out);
            split(b, out);
        }
        Expr::Between(x, lo, hi, false) => {
            out.push(Expr::Bin(Op::Ge, x.clone(), lo.clone()));
            out.push(Expr::Bin(Op::Le, x.clone(), hi.clone()));
        }
        other => out.push(other.clone()),
    }
}

fn flip(op: Op) -> Op {
    match op {
        Op::Lt => Op::Gt,
        Op::Le => Op::Ge,
        Op::Gt => Op::Lt,
        Op::Ge => Op::Le,
        other => other,
    }
}

/// Whether the expression calls an aggregate outside any subquery.
fn has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Func { name, args, .. } => is_aggregate_name(name, args.len()) || args.iter().any(has_aggregate),
        Expr::Neg(x) | Expr::Not(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => has_aggregate(x),
        Expr::Bin(_, a, b) => has_aggregate(a) || has_aggregate(b),
        Expr::InList(x, list, _) => has_aggregate(x) || list.iter().any(has_aggregate),
        Expr::InQuery(x, _, _) => has_aggregate(x),
        Expr::Between(x, lo, hi, _) => has_aggregate(x) || has_aggregate(lo) || has_aggregate(hi),
        Expr::Like { expr, pattern, .. } => has_aggregate(expr) || has_aggregate(pattern),
        Expr::Case(op, whens, otherwise) => op.as_deref().is_some_and(has_aggregate) || whens.iter().any(|(w, t)| has_aggregate(w) || has_aggregate(t)) || otherwise.as_deref().is_some_and(has_aggregate),
        _ => false,
    }
}

fn is_aggregate_name(name: &str, nargs: usize) -> bool {
    matches!(name, "count" | "sum" | "avg" | "group_concat" | "string_agg") || (matches!(name, "min" | "max") && nargs == 1)
}

fn source_of(sources: &[PSource], idx: usize) -> Option<usize> {
    sources.iter().position(|s| idx >= s.off && idx < s.off + s.width)
}

/// FROM items of the current block a bound expression reads, and its columns of the first.
fn reads(b: &B, sources: &[PSource], mask: &mut u64, first: &mut Vec<usize>) {
    let col = |idx: usize, mask: &mut u64, first: &mut Vec<usize>| {
        if let Some(j) = source_of(sources, idx) {
            *mask |= 1 << j;
            if j == 0 {
                first.push(idx);
            }
        }
    };
    let plan = |p: &Plan, mask: &mut u64, first: &mut Vec<usize>| {
        for &(level, idx) in &p.outer {
            if level == 0 {
                col(idx, mask, first);
            }
        }
    };
    match b {
        B::Lit(_) => {}
        B::Col(0, idx) => col(*idx, mask, first),
        B::Col(..) => {}
        B::Neg(x) | B::Not(x) | B::IsNull(x, _) | B::Cast(x, _) => reads(x, sources, mask, first),
        B::Bin(_, a, c) | B::Like(a, c, _, _) => {
            reads(a, sources, mask, first);
            reads(c, sources, mask, first);
        }
        B::InList(x, list, _) => {
            reads(x, sources, mask, first);
            list.iter().for_each(|i| reads(i, sources, mask, first));
        }
        B::InSub(x, p, _) => {
            reads(x, sources, mask, first);
            plan(p, mask, first);
        }
        B::Case(op, whens, otherwise) => {
            if let Some(o) = op {
                reads(o, sources, mask, first);
            }
            for (w, t) in whens {
                reads(w, sources, mask, first);
                reads(t, sources, mask, first);
            }
            if let Some(o) = otherwise {
                reads(o, sources, mask, first);
            }
        }
        B::Func(_, args) => args.iter().for_each(|a| reads(a, sources, mask, first)),
        B::Exists(p) | B::Scalar(p) => plan(p, mask, first),
    }
}

fn mask_of(b: &B, sources: &[PSource]) -> u64 {
    let (mut mask, mut first) = (0, Vec::new());
    reads(b, sources, &mut mask, &mut first);
    mask
}

impl<'c, 'a> Binder<'c, 'a> {
    pub fn new(cx: &'c Ctx<'a>) -> Self {
        Binder { cx, scopes: Vec::new(), refs: Vec::new(), ctes: Vec::new(), agg: None, whole_rows: false }
    }

    fn column(&mut self, table: Option<&str>, name: &str) -> Result<B> {
        let depth = self.scopes.len();
        for pos in (0..depth).rev() {
            let mut found = None;
            let mut n = 0;
            for c in &self.scopes[pos].cols {
                let named = match table {
                    Some(t) => c.table == t,
                    None => !c.qualified,
                };
                if c.name == name && named && found != Some(c.idx) {
                    n += 1;
                    found = Some(c.idx);
                }
            }
            if n > 1 {
                return Err(err(format!("column {name} is ambiguous; qualify it with its table")));
            }
            if let Some(idx) = found {
                let idx = idx.ok_or_else(|| err(format!("column {name} must appear in GROUP BY or inside an aggregate")))?;
                self.refs.push((pos, idx));
                return Ok(B::Col(depth - 1 - pos, idx));
            }
        }
        Err(err(match table {
            Some(t) => format!("unknown column {t}.{name}"),
            None => format!("unknown column {name}"),
        }))
    }

    fn boxed(&mut self, e: &Expr) -> Result<Box<B>> {
        Ok(Box::new(self.expr(e)?))
    }

    fn expr(&mut self, e: &Expr) -> Result<B> {
        if let Some(a) = &self.agg {
            if !a.inside && self.scopes.len() == a.depth + 1 {
                if let Some(i) = a.group.iter().position(|g| g == e) {
                    return Ok(B::Col(0, i));
                }
            }
        }
        Ok(match e {
            Expr::Lit(v) => B::Lit(v.clone()),
            Expr::Param(n) => B::Lit(self.cx.params.get(*n).cloned().ok_or_else(|| err(format!("parameter ${} is not bound ({} given)", n + 1, self.cx.params.len())))?),
            Expr::Col(t, name) => self.column(t.as_deref(), name)?,
            Expr::Neg(x) => B::Neg(self.boxed(x)?),
            Expr::Not(x) => B::Not(self.boxed(x)?),
            Expr::Bin(op, a, b) => B::Bin(*op, self.boxed(a)?, self.boxed(b)?),
            Expr::IsNull(x, negated) => B::IsNull(self.boxed(x)?, *negated),
            Expr::InList(x, list, negated) => B::InList(self.boxed(x)?, list.iter().map(|i| self.expr(i)).collect::<Result<_>>()?, *negated),
            Expr::InQuery(x, q, negated) => {
                let x = self.boxed(x)?;
                let p = self.subquery(q)?;
                if p.names.len() != 1 {
                    return Err(err(format!("a subquery after IN must return one column, this one returns {}", p.names.len())));
                }
                B::InSub(x, p, *negated)
            }
            Expr::Between(x, lo, hi, negated) => {
                let x = self.expr(x)?;
                let both = B::Bin(Op::And, Box::new(B::Bin(Op::Ge, Box::new(x.clone()), self.boxed(lo)?)), Box::new(B::Bin(Op::Le, Box::new(x), self.boxed(hi)?)));
                if *negated {
                    B::Not(Box::new(both))
                } else {
                    both
                }
            }
            Expr::Like { expr, pattern, negated, fold } => B::Like(self.boxed(expr)?, self.boxed(pattern)?, *negated, *fold),
            Expr::Case(op, whens, otherwise) => B::Case(
                op.as_deref().map(|o| self.boxed(o)).transpose()?,
                whens.iter().map(|(w, t)| Ok((self.expr(w)?, self.expr(t)?))).collect::<Result<_>>()?,
                otherwise.as_deref().map(|o| self.boxed(o)).transpose()?,
            ),
            Expr::Cast(x, ty) => B::Cast(self.boxed(x)?, *ty),
            Expr::Func { name, args, distinct, star } => self.func(name, args, *distinct, *star)?,
            Expr::Exists(q) => B::Exists(self.subquery(q)?),
            Expr::Scalar(q) => {
                let p = self.subquery(q)?;
                if p.names.len() != 1 {
                    return Err(err(format!("a subquery used as a value must return one column, this one returns {}", p.names.len())));
                }
                B::Scalar(p)
            }
        })
    }

    fn func(&mut self, name: &str, args: &[Expr], distinct: bool, star: bool) -> Result<B> {
        if is_aggregate_name(name, args.len()) {
            let kind = agg_by_name(name, star, args.len())?.expect("an aggregate name");
            let here = self.scopes.len();
            let mut a = match self.agg.take() {
                Some(a) if !a.inside && a.depth + 1 == here => a,
                Some(a) if a.inside => {
                    self.agg = Some(a);
                    return Err(err(format!("{name}(): aggregates cannot be nested")));
                }
                other => {
                    self.agg = other;
                    return Err(err(format!("{name}() is an aggregate and cannot be used here (only in the select list, HAVING and ORDER BY)")));
                }
            };
            std::mem::swap(&mut self.scopes[a.depth], &mut a.input);
            a.inside = true;
            self.agg = Some(a);
            let bound: Result<Vec<B>> = args.iter().map(|x| self.expr(x)).collect();
            let mut a = self.agg.take().expect("set above");
            std::mem::swap(&mut self.scopes[a.depth], &mut a.input);
            a.inside = false;
            let mut bound = match bound {
                Ok(b) => b,
                Err(e) => {
                    self.agg = Some(a);
                    return Err(e);
                }
            };
            let sep = if bound.len() > 1 { bound.pop() } else { None };
            a.aggs.push(PAgg { kind, arg: bound.pop(), sep, distinct });
            let idx = a.group.len() + a.aggs.len() - 1;
            self.agg = Some(a);
            return Ok(B::Col(0, idx));
        }
        if distinct || star {
            return Err(err(format!("{name}() is not an aggregate; DISTINCT and * belong to aggregates")));
        }
        let f = func_by_name(name, args.len())?;
        Ok(B::Func(f, args.iter().map(|x| self.expr(x)).collect::<Result<_>>()?))
    }

    /// Bind a query nested in the current position; what it reads from the blocks around it
    /// is recorded in the plan.
    fn subquery(&mut self, q: &Query) -> Result<Rc<Plan>> {
        let saved = self.agg.take();
        let (mark, root) = (self.refs.len(), self.scopes.len());
        let plan = self.query(q);
        self.agg = saved;
        let mut plan = plan?;
        plan.outer = self.refs[mark..].iter().filter(|(pos, _)| *pos < root).map(|&(pos, idx)| (root - 1 - pos, idx)).collect();
        Ok(Rc::new(plan))
    }

    pub fn query(&mut self, q: &Query) -> Result<Plan> {
        let ctes = self.ctes.len();
        for (name, cq) in &q.with {
            let p = self.subquery(cq)?;
            self.ctes.push((name.clone(), p));
        }
        let limit = q.limit.as_ref().map(|e| self.expr(e)).transpose()?;
        let offset = q.offset.as_ref().map(|e| self.expr(e)).transpose()?;
        let id = {
            let mut n = self.cx.next_plan.borrow_mut();
            *n += 1;
            *n
        };
        let plan = match &q.body {
            Body::Select(s) => {
                let (sel, names) = self.select(s, &q.order, q.approx)?;
                Plan { id, outer: Vec::new(), names, body: PBody::Select(Box::new(sel)), order: Vec::new(), limit, offset }
            }
            other => {
                if q.approx.is_some() {
                    return Err(err("FETCH APPROX needs retrieve(...) in FROM"));
                }
                let (body, names) = self.body(other)?;
                let mut order = Vec::new();
                for o in &q.order {
                    let idx = match &o.expr {
                        Expr::Lit(Value::Int(n)) if *n >= 1 && (*n as usize) <= names.len() => *n as usize - 1,
                        Expr::Col(None, name) => names.iter().position(|n| n == name).ok_or_else(|| err(format!("ORDER BY {name}: no such result column")))?,
                        _ => return Err(err("after UNION, EXCEPT, INTERSECT or VALUES, ORDER BY takes a result column's name or number")),
                    };
                    order.push(POrder { key: OrderKey::Out(idx), desc: o.desc, nulls_first: o.nulls_first.unwrap_or(!o.desc) });
                }
                Plan { id, outer: Vec::new(), names, body, order, limit, offset }
            }
        };
        self.ctes.truncate(ctes);
        Ok(plan)
    }

    fn body(&mut self, b: &Body) -> Result<(PBody, Vec<String>)> {
        match b {
            Body::Select(s) => {
                let (sel, names) = self.select(s, &[], None)?;
                Ok((PBody::Select(Box::new(sel)), names))
            }
            Body::Values(rows) => {
                let bound: Vec<Vec<B>> = rows.iter().map(|r| r.iter().map(|e| self.expr(e)).collect::<Result<_>>()).collect::<Result<_>>()?;
                let names = (1..=rows.first().map_or(0, Vec::len)).map(|i| format!("column{i}")).collect();
                Ok((PBody::Values(bound), names))
            }
            Body::Set(op, all, l, r) => {
                let (lb, ln) = self.body(l)?;
                let (rb, rn) = self.body(r)?;
                if ln.len() != rn.len() {
                    return Err(err(format!("the two sides of a set operation return {} and {} columns", ln.len(), rn.len())));
                }
                if *all && *op != SetOp::Union {
                    return Err(err("EXCEPT ALL and INTERSECT ALL are not supported"));
                }
                Ok((PBody::Set(*op, *all, Box::new(lb), Box::new(rb)), ln))
            }
        }
    }

    fn conjuncts(&mut self, e: &Expr, sources: &[PSource]) -> Result<Vec<Conj>> {
        let mut parts = Vec::new();
        split(e, &mut parts);
        parts.iter().map(|p| self.conjunct(p, sources)).collect()
    }

    fn conjunct(&mut self, e: &Expr, sources: &[PSource]) -> Result<Conj> {
        let b = self.expr(e)?;
        let (mut mask, mut first) = (0, Vec::new());
        reads(&b, sources, &mut mask, &mut first);
        let (mut keys, mut sides, mut inlist) = (Vec::new(), None, None);
        match &b {
            B::Bin(op @ (Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge), l, r) => {
                let (ml, mr) = (mask_of(l, sources), mask_of(r, sources));
                if *op == Op::Eq {
                    sides = Some((ml, mr));
                }
                for (col, val, vm, op) in [(&**l, &**r, mr, *op), (&**r, &**l, ml, flip(*op))] {
                    if let B::Col(0, c) = col {
                        if source_of(sources, *c).is_some_and(|j| vm & (1 << j) == 0) {
                            keys.push(KeyCmp { col: *c, op, val: val.clone(), mask: vm });
                        }
                    }
                }
            }
            B::InList(x, list, false) => {
                if let B::Col(0, c) = **x {
                    let vm = list.iter().fold(0, |m, i| m | mask_of(i, sources));
                    if source_of(sources, c).is_some_and(|j| vm & (1 << j) == 0) {
                        inlist = Some((c, list.clone(), vm));
                    }
                }
            }
            _ => {}
        }
        Ok(Conj { e: b, mask, keys, inlist, sides, first })
    }

    /// Bind one SELECT block. `order` and `approx` come from the query around it.
    fn select(&mut self, s: &Select, order: &[OrderItem], approx: Option<f64>) -> Result<(PSelect, Vec<String>)> {
        let depth = self.scopes.len();
        let mark = self.refs.len();
        let saved_agg = self.agg.take();
        let out = self.select_inner(s, order, approx, depth, mark);
        self.scopes.truncate(depth);
        self.agg = saved_agg;
        out
    }

    fn select_inner(&mut self, s: &Select, order: &[OrderItem], approx: Option<f64>, depth: usize, mark: usize) -> Result<(PSelect, Vec<String>)> {
        let catalog = self.cx.view.catalog();
        let mut sources: Vec<PSource> = Vec::new();
        let mut scope = Scope::default();
        // per source: the columns `*` stands for
        let mut stars: Vec<Vec<(String, String)>> = Vec::new();
        let mut retrieve = None;
        let mut off = 0;
        for (j, f) in s.from.iter().enumerate() {
            // for a retrieval over a table: the table's name
            let mut over: Option<String> = None;
            let (kind, name, cols, star): (PKind, String, Vec<String>, Vec<usize>) = match &f.source {
                Source::Table(t) => {
                    if let Some((_, p)) = self.ctes.iter().rev().find(|(n, _)| n == t) {
                        (PKind::Sub(p.clone()), f.alias.clone().unwrap_or_else(|| t.clone()), p.names.clone(), (0..p.names.len()).collect())
                    } else {
                        let def = catalog.get(t).ok_or_else(|| err(format!("no such table: {t}")))?;
                        let mut cols: Vec<String> = def.columns.iter().map(|c| c.name.clone()).collect();
                        let n = cols.len();
                        if def.pk.is_empty() {
                            cols.push(rowid_name(def));
                        }
                        (PKind::Table(def.clone()), f.alias.clone().unwrap_or_else(|| t.clone()), cols, (0..n).collect())
                    }
                }
                Source::Query(q) => {
                    let p = self.subquery(q)?;
                    let n = p.names.len();
                    (PKind::Sub(p.clone()), f.alias.clone().unwrap_or_default(), p.names.clone(), (0..n).collect())
                }
                Source::Retrieve(args, _) => {
                    if j != 0 {
                        return Err(err("retrieve(...) must be the first item in FROM; join the tables to it"));
                    }
                    let mut bound = Vec::new();
                    let mut fusion = None;
                    let mut index: Option<(Arc<RetrievalDef>, Arc<TableDef>)> = None;
                    let (mut index_name, mut generation): (Option<&String>, Option<u32>) = (None, None);
                    for (name, e) in args {
                        match name.as_str() {
                            "index" => match e {
                                Expr::Lit(Value::Text(t)) => index_name = Some(t),
                                _ => return Err(err("retrieve(): the index is named by an identifier or a string")),
                            },
                            "generation" => match e {
                                Expr::Lit(Value::Int(n)) if *n > 0 => generation = Some(*n as u32),
                                _ => return Err(err("retrieve(): generation is the number of a generation of the index")),
                            },
                            "fusion" => match e {
                                Expr::Lit(Value::Text(t)) => fusion = Some(Fusion::parse(t)?),
                                _ => return Err(err("retrieve(): bad fusion")),
                            },
                            "mode" | "text" | "vector" | "window" | "model" => bound.push((name.clone(), self.expr(e)?)),
                            _ => return Err(err(format!("unknown retrieve argument {name:?}; arguments: a retrieval index first, then mode, text, vector, fusion, window, model, generation"))),
                        }
                    }
                    // the generation that answers the index's queries, unless one is asked for
                    let mut number = 1;
                    match (index_name, generation) {
                        (Some(t), asked) => {
                            let def = match asked {
                                Some(n) => catalog.generation(t, n).ok_or_else(|| err(format!("retrieval index {t} has no generation {n}")))?,
                                None => catalog.serving(t).ok_or_else(|| err(format!("no such retrieval index: {t}")))?,
                            };
                            let table = catalog.by_id(def.table).ok_or_else(|| err(format!("retrieval index {t}: its table is gone")))?;
                            number = catalog.place(def.id).map_or(1, |(_, g, _)| g.number);
                            index = Some((def.clone(), table.clone()));
                        }
                        (None, Some(_)) => return Err(err("retrieve(): generation needs a retrieval index")),
                        (None, None) => {}
                    }
                    let mut cols: Vec<String> = R_NAMES.iter().map(|c| c.to_string()).collect();
                    let (space, star) = match &index {
                        Some((def, table)) => {
                            if self.cx.st.space(def.id).is_err() {
                                return Err(err(format!("retrieval index {} was created by this transaction; it can be searched once the transaction has committed", def.name)));
                            }
                            cols.extend(table.columns.iter().map(|c| c.name.clone()));
                            over = Some(table.name.clone());
                            let mut star: Vec<usize> = (R_ATTR..R_ATTR + table.columns.len()).collect();
                            star.push(R_SCORE);
                            (def.id, star)
                        }
                        None => {
                            for (a, _) in &self.cx.st.base().schema.attrs {
                                // an attribute named like a built-in column is reachable as attr_<name>
                                cols.push(if R_NAMES.contains(&a.as_str()) { format!("attr_{a}") } else { a.clone() });
                            }
                            (0, R_STAR.to_vec())
                        }
                    };
                    retrieve = Some(PRetrieve { args: bound, fusion, principal: s.principal.clone(), approx, space, index, generation: number });
                    (PKind::Retrieve, f.alias.clone().unwrap_or_else(|| "retrieve".into()), cols, star)
                }
            };
            if sources.iter().any(|x| x.name == name) {
                return Err(err(format!("{name} appears twice in FROM; give one of them an alias")));
            }
            for (i, c) in cols.iter().enumerate() {
                match &over {
                    // the table's columns of a retrieval over a table: by their name unless a
                    // retrieval column has it, and always as table.column
                    Some(t) if i >= R_ATTR => {
                        if !R_NAMES.contains(&c.as_str()) {
                            scope.cols.push(ScopeCol { table: name.clone(), name: c.clone(), idx: Some(off + i), qualified: false });
                        }
                        scope.cols.push(ScopeCol { table: t.clone(), name: c.clone(), idx: Some(off + i), qualified: true });
                    }
                    _ => scope.cols.push(ScopeCol { table: name.clone(), name: c.clone(), idx: Some(off + i), qualified: false }),
                }
            }
            stars.push(
                star.iter()
                    .map(|&i| {
                        let qualifier = match &over {
                            Some(t) if i >= R_ATTR => t.clone(),
                            _ => name.clone(),
                        };
                        (qualifier, cols[i].clone())
                    })
                    .collect(),
            );
            sources.push(PSource { name, kind, off, width: cols.len(), join: f.join, on: Vec::new(), need: 0, used: Vec::new() });
            off += cols.len();
        }
        if sources.len() > 60 {
            return Err(err("a query block joins at most 60 tables"));
        }
        if retrieve.is_none() && (s.principal.is_some() || approx.is_some()) {
            return Err(err("AS PRINCIPAL and FETCH APPROX need retrieve(...) in FROM"));
        }
        let width = off;
        self.scopes.push(scope);

        let mut conj = Vec::new();
        for (j, f) in s.from.iter().enumerate() {
            if let Some(on) = &f.on {
                let cs = self.conjuncts(on, &sources)?;
                if cs.iter().any(|c| c.mask >> (j + 1) != 0) {
                    return Err(err(format!("the ON condition of {} reads a table that is joined after it", sources[j].name)));
                }
                if f.join == Join::Left {
                    sources[j].on = cs;
                } else {
                    conj.extend(cs);
                }
            }
        }
        if let Some(w) = &s.filter {
            conj.extend(self.conjuncts(w, &sources)?);
        }

        // grouping: GROUP BY may name a select item by alias or position
        let item_exprs: Vec<(&Expr, Option<&String>)> = s.items.iter().filter_map(|i| if let Item::Expr(e, a, _) = i { Some((e, a.as_ref())) } else { None }).collect();
        let aggregated = !s.group.is_empty() || s.having.is_some() || item_exprs.iter().any(|(e, _)| has_aggregate(e)) || order.iter().any(|o| has_aggregate(&o.expr));
        if aggregated && retrieve.is_some() {
            return Err(err("a block with retrieve(...) returns ranked rows; to aggregate them, put it in a subquery: SELECT ... FROM (SELECT ... FROM retrieve(...) ...) AS r GROUP BY ..."));
        }
        if s.distinct && retrieve.is_some() {
            return Err(err("DISTINCT cannot be combined with retrieve(...) in one block; put the retrieval in a subquery"));
        }
        let mut group_keys = Vec::new();
        if aggregated {
            let mut group: Vec<Expr> = Vec::new();
            for g in &s.group {
                let resolved = match g {
                    Expr::Lit(Value::Int(n)) => match item_exprs.get((*n - 1).max(0) as usize) {
                        Some((e, _)) if *n >= 1 => (*e).clone(),
                        _ => return Err(err(format!("GROUP BY {n}: no such select item"))),
                    },
                    Expr::Col(None, name) if !self.scopes[depth].cols.iter().any(|c| &c.name == name) => match item_exprs.iter().find(|(_, a)| a.is_some_and(|a| a == name)) {
                        Some((e, _)) => (*e).clone(),
                        None => g.clone(),
                    },
                    other => other.clone(),
                };
                if has_aggregate(&resolved) {
                    return Err(err("GROUP BY cannot contain an aggregate"));
                }
                group.push(resolved);
            }
            for g in &group {
                group_keys.push(self.expr(g)?);
            }
            // after grouping a column is readable only if it is itself a grouping key
            let mut grouped = Scope::default();
            for c in &self.scopes[depth].cols {
                let idx = c.idx.and_then(|i| group_keys.iter().position(|k| matches!(k, B::Col(0, x) if *x == i)));
                grouped.cols.push(ScopeCol { table: c.table.clone(), name: c.name.clone(), idx, qualified: c.qualified });
            }
            let input = std::mem::replace(&mut self.scopes[depth], grouped);
            self.agg = Some(AggCtx { depth, group, input, aggs: Vec::new(), inside: false });
        }

        // the select list
        let mut items = Vec::new();
        let mut names = Vec::new();
        let mut item_asts: Vec<Option<&Expr>> = Vec::new();
        for item in &s.items {
            match item {
                Item::Star(t) => {
                    let mut any = false;
                    for (j, src) in sources.iter().enumerate() {
                        if t.as_ref().is_some_and(|t| *t != src.name) {
                            continue;
                        }
                        any = true;
                        for (qualifier, name) in &stars[j] {
                            items.push(self.column(Some(qualifier), name)?);
                            names.push(name.clone());
                            item_asts.push(None);
                        }
                    }
                    if !any {
                        return Err(err(match t {
                            Some(t) => format!("{t}.*: no such table in FROM"),
                            None => "SELECT * needs a FROM".into(),
                        }));
                    }
                }
                Item::Expr(e, alias, text) => {
                    items.push(self.expr(e)?);
                    names.push(match (alias, e) {
                        (Some(a), _) => a.clone(),
                        (None, Expr::Col(_, c)) => c.clone(),
                        _ => text.clone(),
                    });
                    item_asts.push(Some(e));
                }
            }
        }
        let having = s.having.as_ref().map(|h| self.expr(h)).transpose()?;

        let mut porder = Vec::new();
        for o in order {
            let out = match &o.expr {
                Expr::Lit(Value::Int(n)) => {
                    if *n < 1 || *n as usize > items.len() {
                        return Err(err(format!("ORDER BY {n}: no such select item")));
                    }
                    Some(*n as usize - 1)
                }
                Expr::Col(None, name) if s.items.iter().any(|i| matches!(i, Item::Expr(_, Some(a), _) if a == name)) => names.iter().position(|n| n == name),
                e => item_asts.iter().position(|a| *a == Some(e)),
            };
            let key = match out {
                Some(i) => OrderKey::Out(i),
                None if s.distinct => return Err(err("with SELECT DISTINCT, ORDER BY must name a select item")),
                None => OrderKey::Expr(self.expr(&o.expr)?),
            };
            porder.push(POrder { key, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(!o.desc) });
        }

        let group = match self.agg.take() {
            Some(a) => Some(PGroup { keys: group_keys, aggs: a.aggs, having }),
            None => None,
        };
        // which columns of each source anything reads (this block or a query nested in it)
        for src in &mut sources {
            src.used = vec![false; src.width];
        }
        for &(pos, idx) in &self.refs[mark..] {
            if pos == depth {
                if let Some(j) = source_of(&sources, idx) {
                    let local = idx - sources[j].off;
                    sources[j].used[local] = true;
                    sources[j].need = sources[j].need.max(local + 1);
                }
            }
        }
        if self.whole_rows {
            for src in &mut sources {
                src.need = src.width;
                src.used = vec![true; src.width];
            }
        }
        Ok((PSelect { sources, width, conj, group, items, distinct: s.distinct, order: porder, retrieve }, names))
    }

}

fn rowid_name(def: &TableDef) -> String {
    if def.col("rowid").is_some() {
        "\u{0}rowid".into()
    } else {
        "rowid".into()
    }
}

// ---- execution ----

enum Tail<'p> {
    None,
    In(&'p [B]),
    Range(Option<(&'p B, bool)>, Option<(&'p B, bool)>),
}

/// A way to reach a table's rows through its primary key or an index.
struct Path<'p> {
    index: Option<&'p IndexDef>,
    cols: Vec<u32>,
    eq: Vec<&'p B>,
    tail: Tail<'p>,
}

enum KeyVal {
    Null,
    Mismatch,
    Val(Value),
}

/// A comparison value as the column's key stores it; a value the column cannot hold exactly
/// cannot be looked up (the comparison is then evaluated row by row).
fn key_value(v: Value, ty: Type) -> KeyVal {
    if v.is_null() {
        return KeyVal::Null;
    }
    match ty.store(v.clone()) {
        Ok(stored) if stored.compare(&v) == Some(std::cmp::Ordering::Equal) => KeyVal::Val(stored),
        _ => KeyVal::Mismatch,
    }
}

/// A column or a literal by reference: reading it copies nothing.
fn peek<'v>(b: &'v B, env: &'v Env<'v>) -> Option<&'v Value> {
    match b {
        B::Lit(v) => Some(v),
        B::Col(up, idx) => Some(env.get(*up, *idx)),
        _ => None,
    }
}

fn cmp_sort(a: &Value, b: &Value, desc: bool, nulls_first: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a.is_null(), b.is_null()) {
        (true, true) => Equal,
        (true, false) => {
            if nulls_first {
                Less
            } else {
                Greater
            }
        }
        (false, true) => {
            if nulls_first {
                Greater
            } else {
                Less
            }
        }
        _ => {
            let o = a.sort_cmp(b);
            if desc {
                o.reverse()
            } else {
                o
            }
        }
    }
}

fn count_of(v: Value, what: &str) -> Result<usize> {
    match v {
        Value::Int(n) if n >= 0 => Ok(n as usize),
        other => Err(err(format!("{what} needs a count that is not negative, got {other:?}"))),
    }
}

impl<'a> Ctx<'a> {
    pub fn new(db: &'a Database, st: &'a State, view: View<'a>, params: &'a [Value]) -> Self {
        Ctx { db, st, view, params, results: RefCell::default(), sets: RefCell::default(), next_plan: RefCell::new(0), steps: RefCell::new(None), retrieval: RefCell::new(None), fallback: RefCell::new(None) }
    }

    fn note(&self, f: impl FnOnce() -> String) {
        if let Some(steps) = self.steps.borrow_mut().as_mut() {
            steps.push(f());
        }
    }

    fn is_true(&self, b: &B, env: &Env) -> Result<bool> {
        Ok(truth(&self.eval(b, env)?)? == Some(true))
    }

    /// The value of `b` by reference: in place for a column or a literal, computed into `slot`
    /// otherwise.
    fn value<'v>(&self, b: &'v B, env: &'v Env<'v>, slot: &'v mut Option<Value>) -> Result<&'v Value> {
        match peek(b, env) {
            Some(v) => Ok(v),
            None => Ok(slot.insert(self.eval(b, env)?)),
        }
    }

    /// The value of `b` as a hash key; None for NULL.
    fn hkey(&self, b: &B, env: &Env) -> Result<Option<HKey>> {
        let mut slot = None;
        let v = self.value(b, env, &mut slot)?;
        Ok((!v.is_null()).then(|| HKey::of(v)))
    }

    pub fn eval(&self, b: &B, env: &Env) -> Result<Value> {
        Ok(match b {
            B::Lit(v) => v.clone(),
            B::Col(up, idx) => env.get(*up, *idx).clone(),
            B::Neg(x) => negate(&self.eval(x, env)?)?,
            B::Not(x) => from_truth(truth(&self.eval(x, env)?)?.map(|t| !t)),
            B::Bin(Op::And, l, r) => {
                let a = truth(&self.eval(l, env)?)?;
                if a == Some(false) {
                    return Ok(Value::Bool(false));
                }
                match (a, truth(&self.eval(r, env)?)?) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                }
            }
            B::Bin(Op::Or, l, r) => {
                let a = truth(&self.eval(l, env)?)?;
                if a == Some(true) {
                    return Ok(Value::Bool(true));
                }
                match (a, truth(&self.eval(r, env)?)?) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                }
            }
            B::Bin(op @ (Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge), l, r) => {
                let (mut a, mut b) = (None, None);
                compare(*op, self.value(l, env, &mut a)?, self.value(r, env, &mut b)?)?
            }
            B::Bin(op, l, r) => {
                let (mut a, mut b) = (None, None);
                arith(*op, self.value(l, env, &mut a)?, self.value(r, env, &mut b)?)?
            }
            B::IsNull(x, negated) => {
                let mut a = None;
                Value::Bool(self.value(x, env, &mut a)?.is_null() != *negated)
            }
            B::InList(x, list, negated) => {
                let mut a = None;
                let v = self.value(x, env, &mut a)?;
                if v.is_null() {
                    return Ok(if list.is_empty() { Value::Bool(*negated) } else { Value::Null });
                }
                let mut unknown = false;
                for item in list {
                    let mut b = None;
                    match compare(Op::Eq, v, self.value(item, env, &mut b)?)? {
                        Value::Bool(true) => return Ok(Value::Bool(!*negated)),
                        Value::Null => unknown = true,
                        _ => {}
                    }
                }
                if unknown {
                    Value::Null
                } else {
                    Value::Bool(*negated)
                }
            }
            B::InSub(x, p, negated) => {
                let mut a = None;
                let v = self.value(x, env, &mut a)?;
                let set = self.set_of(p, env)?;
                if set.0.is_empty() && !set.1 {
                    return Ok(Value::Bool(*negated));
                }
                if v.is_null() {
                    return Ok(Value::Null);
                }
                if set.0.contains(&HKey::of(v)) {
                    Value::Bool(!*negated)
                } else if set.1 {
                    Value::Null
                } else {
                    Value::Bool(*negated)
                }
            }
            B::Like(x, p, negated, fold) => {
                let (mut a, mut b) = (None, None);
                match (self.value(x, env, &mut a)?, self.value(p, env, &mut b)?) {
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (Value::Text(t), Value::Text(p)) => Value::Bool(like(t, p, *fold) != *negated),
                    (a, b) => return Err(err(format!("LIKE compares TEXT values, got {} and {}", a.type_name(), b.type_name()))),
                }
            }
            B::Case(op, whens, otherwise) => {
                let operand = op.as_ref().map(|o| self.eval(o, env)).transpose()?;
                for (w, t) in whens {
                    let hit = match &operand {
                        Some(o) => compare(Op::Eq, o, &self.eval(w, env)?)? == Value::Bool(true),
                        None => self.is_true(w, env)?,
                    };
                    if hit {
                        return self.eval(t, env);
                    }
                }
                match otherwise {
                    Some(o) => self.eval(o, env)?,
                    None => Value::Null,
                }
            }
            B::Cast(x, ty) => cast(self.eval(x, env)?, *ty)?,
            B::Func(f, args) => {
                let vals: Vec<Value> = args.iter().map(|a| self.eval(a, env)).collect::<Result<_>>()?;
                call(*f, &vals)?
            }
            B::Exists(p) => Value::Bool(!self.run(p, env)?.is_empty()),
            B::Scalar(p) => {
                let rows = self.run(p, env)?;
                match rows.len() {
                    0 => Value::Null,
                    1 => rows[0][0].clone(),
                    n => return Err(err(format!("a subquery used as a value returned {n} rows"))),
                }
            }
        })
    }

    /// The values a one-column subquery returns, as a set, and whether it returned a NULL.
    fn set_of(&self, p: &Rc<Plan>, env: &Env) -> Result<Rc<(HashSet<HKey>, bool)>> {
        if p.outer.is_empty() {
            if let Some(s) = self.sets.borrow().get(&p.id) {
                return Ok(s.clone());
            }
        }
        let rows = self.run(p, env)?;
        let mut set = HashSet::with_capacity(rows.len());
        let mut null = false;
        for r in rows.iter() {
            if r[0].is_null() {
                null = true;
            } else {
                set.insert(HKey::of(&r[0]));
            }
        }
        let out = Rc::new((set, null));
        if p.outer.is_empty() {
            self.sets.borrow_mut().insert(p.id, out.clone());
        }
        Ok(out)
    }

    /// The rows of a bound query; `env` is the row it is evaluated in. A query that reads
    /// nothing from outside runs once per statement.
    pub fn run(&self, p: &Rc<Plan>, env: &Env) -> Result<Rc<Vec<Row>>> {
        if p.outer.is_empty() {
            if let Some(r) = self.results.borrow().get(&p.id) {
                return Ok(r.clone());
            }
        }
        let limit = p.limit.as_ref().map(|b| count_of(self.eval(b, env)?, "FETCH FIRST / LIMIT")).transpose()?;
        let offset = p.offset.as_ref().map(|b| count_of(self.eval(b, env)?, "OFFSET")).transpose()?.unwrap_or(0);
        let fetch = limit.map(|l| l.saturating_add(offset));
        // (a block that knows the order of its rows as it reads them passes over the first
        // `offset` itself, without reading them)
        let (mut rows, passed) = match &p.body {
            PBody::Select(s) => self.run_select(s, env, fetch, offset)?,
            other => {
                let mut rows = self.run_body(other, env)?;
                if !p.order.is_empty() {
                    rows.sort_by(|a, b| {
                        p.order.iter().fold(std::cmp::Ordering::Equal, |acc, o| {
                            let OrderKey::Out(i) = o.key else { return acc };
                            acc.then_with(|| cmp_sort(&a[i], &b[i], o.desc, o.nulls_first))
                        })
                    });
                }
                (rows, 0)
            }
        };
        if offset > passed {
            rows.drain(..(offset - passed).min(rows.len()));
        }
        if let Some(l) = limit {
            rows.truncate(l);
        }
        let out = Rc::new(rows);
        if p.outer.is_empty() {
            self.results.borrow_mut().insert(p.id, out.clone());
        }
        Ok(out)
    }

    fn run_body(&self, body: &PBody, env: &Env) -> Result<Vec<Row>> {
        match body {
            PBody::Select(s) => Ok(self.run_select(s, env, None, 0)?.0),
            PBody::Values(rows) => rows.iter().map(|r| r.iter().map(|b| self.eval(b, env)).collect()).collect(),
            PBody::Set(op, all, l, r) => {
                let left = self.run_body(l, env)?;
                let right = self.run_body(r, env)?;
                let key = |row: &Row| -> Vec<HKey> { row.iter().map(HKey::of).collect() };
                if *op == SetOp::Union && *all {
                    return Ok(left.into_iter().chain(right).collect());
                }
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                match op {
                    SetOp::Union => {
                        for row in left.into_iter().chain(right) {
                            if seen.insert(key(&row)) {
                                out.push(row);
                            }
                        }
                    }
                    SetOp::Except | SetOp::Intersect => {
                        let other: HashSet<Vec<HKey>> = right.iter().map(key).collect();
                        for row in left {
                            let k = key(&row);
                            if other.contains(&k) == (*op == SetOp::Intersect) && seen.insert(k) {
                                out.push(row);
                            }
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    /// One block: join, group, project, order. `fetch` is the number of rows the query
    /// around it will keep (the k of a retrieval).
    ///
    /// A block that orders the rows of one table reads them in that order where a key gives
    /// it, and then stops at `fetch` (see `along`). Whichever way it reads them, rows with the
    /// same ORDER BY values come out by primary key (the greater first when the last ORDER BY
    /// key is DESC): the answer does not depend on the path taken, so the paths can be chosen
    /// by what they cost, and a page of a paged query never repeats or misses a row.
    ///
    /// `fetch` counts the `offset` rows the query around the block drops from the front. Where
    /// the rows are read in their final order the block drops them itself, without projecting
    /// them and, when no condition has to be checked on them, without reading them: it returns
    /// how many it has passed over.
    fn run_select(&self, s: &PSelect, env: &Env, fetch: Option<usize>, offset: usize) -> Result<(Vec<Row>, usize)> {
        let mut passed = 0;
        let plain = s.group.is_none() && !s.distinct && s.order.is_empty();
        // rows that are ordered, and not made distinct first: only the first `fetch` matter
        let top = if s.distinct || s.order.is_empty() { None } else { fetch };
        let mut out = Gather::new(s);
        if let Some(def) = single_table(s) {
            // one table: its rows go from the scan straight into the grouping or the
            // projection, without being collected first
            let src = &s.sources[0];
            let blank = vec![Value::Null; s.width];
            // the key's values were bound inside this block: they are read from a row of it
            // (none of its columns), not from the block around it
            let inside = Env { row: &blank, up: Some(env) };
            let mut any = true;
            for c in s.conj.iter().filter(|c| c.mask == 0) {
                any &= self.is_true(&c.e, &inside)?;
            }
            let pushed: Vec<&Conj> = s.conj.iter().filter(|c| c.mask == 1).collect();
            let mut grouper = s.group.as_ref().map(Grouper::new);
            if any {
                let ordered = s.group.is_none() && !s.distinct && !s.order.is_empty();
                let tie_desc = ordered && s.order.last().is_some_and(|o| o.desc);
                // the ORDER BY keys that are columns of the table
                let okeys: Vec<Option<(usize, bool, bool)>> = if ordered {
                    s.order
                        .iter()
                        .map(|o| {
                            let b = match &o.key {
                                OrderKey::Out(i) => &s.items[*i],
                                OrderKey::Expr(b) => b,
                            };
                            match b {
                                B::Col(0, c) if *c >= src.off && *c - src.off < src.width => Some((*c - src.off, o.desc, o.nulls_first)),
                                _ => None,
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                // a column every row of the answer has the same value in, and one none of them has NULL in
                let fixed = |col: usize| pushed.iter().flat_map(|c| c.keys.iter()).any(|k| k.col == src.off + col && k.op == Op::Eq && k.mask == 0);
                let never_null = |col: usize| {
                    def.columns.get(col).is_none_or(|c| c.not_null)
                        || def.pk.contains(&(col as u32))
                        || pushed.iter().any(|c| c.keys.iter().any(|k| k.col == src.off + col) || c.inlist.as_ref().is_some_and(|(ic, _, _)| *ic == src.off + col))
                };
                let order_of = |index: Option<&IndexDef>, cols: &[u32], eq: usize, open: bool| -> Along {
                    if ordered {
                        along(def, index, cols, eq, open, &okeys, tie_desc, &fixed, &never_null)
                    } else {
                        Along::default()
                    }
                };
                let likes = |p: &Path<'_>| order_of(p.index, &p.cols, p.eq.len(), matches!(p.tail, Tail::None)).full;
                let path = find_path(def, src, &pushed, 0, if ordered { Some(&likes) } else { None });
                let ranges = match &path {
                    Some(p) => self.resolve(def, p, &inside)?,
                    None => None,
                };
                let rowid = [def.columns.len() as u32];
                let pk: &[u32] = if def.pk.is_empty() { &rowid } else { &def.pk };
                // the entries of a key whose next column is not NULL, then those where it is
                let nulls_last = |prefix: &[u8]| {
                    let with = |tag: u8| [prefix, &[tag]].concat();
                    vec![(with(K_NOT_NULL), with(K_END)), (with(K_NULL), with(K_NOT_NULL))]
                };
                // the way to read the table, and before it one that is given up when it turns out dear
                let mut walk: Option<Scan<'_>> = None;
                let scan = match (&path, ranges) {
                    (Some(p), Some(mut ranges)) => {
                        let a = order_of(p.index, &p.cols, p.eq.len(), matches!(p.tail, Tail::None));
                        if a.nulls_apart {
                            if let Some((prefix, _)) = ranges.first().cloned() {
                                ranges = nulls_last(&prefix);
                            }
                        }
                        if a.rev {
                            ranges.reverse();
                        }
                        Scan { index: p.index, ranges: Some(ranges), along: a, budget: None, via: Via::Path }
                    }
                    _ => {
                        let whole = order_of(None, pk, 0, true);
                        // No condition names a key, and the table's own order is not the one asked
                        // for: an index may hold it. Its entries are followed for the first `fetch`
                        // rows, as long as that is cheaper than reading the table (every entry
                        // costs a lookup of its row): when the conditions pass too few rows, the
                        // table is read instead.
                        if let (true, Some(n)) = (ordered && whole.sorted == 0, fetch) {
                            let mut best: Option<(&IndexDef, Along)> = None;
                            for ix in &def.indexes {
                                let a = order_of(Some(ix), &ix.columns, 0, true);
                                if a.sorted > 0 && best.as_ref().is_none_or(|(_, b)| (a.full, a.sorted) > (b.full, b.sorted)) {
                                    best = Some((ix, a));
                                }
                            }
                            let budget = self.view.rows(def.id) / WALK_SHARE + WALK_FLOOR;
                            if let (Some((ix, a)), true) = (best, n as u64 <= budget) {
                                let mut ranges = if a.nulls_apart { nulls_last(&[]) } else { vec![(Vec::new(), vec![K_END])] };
                                if a.rev {
                                    ranges.reverse();
                                }
                                walk = Some(Scan { index: Some(ix), ranges: Some(ranges), along: a, budget: Some(budget), via: Via::IndexOrder });
                            }
                        }
                        // the table in its own order, when that is the order asked for and only
                        // so many rows are wanted, is left as soon as there are enough of them
                        let via = if whole.sorted > 0 && fetch.is_some() { Via::TableOrder } else { Via::Full };
                        Scan { index: None, ranges: None, along: whole, budget: None, via }
                    }
                };
                for scan in walk.iter().chain([&scan]) {
                    let a = &scan.along;
                    // what is left to sort ends its ties by primary key. Rows of the table
                    // itself arrive by it, and when they arrived says which is first; the
                    // rows of an index bring their keys along
                    out.by_key = ordered && !a.full && scan.index.is_some();
                    out.tie_desc = ordered && if scan.index.is_some() { tie_desc } else { a.rev != tie_desc };
                    out.keep = if ordered && !a.full { top } else { None };
                    out.in_order = ordered && a.full;
                    // rows that arrive in their final order: the first `offset` are not wanted
                    let over = if (plain || a.full) && grouper.is_none() { offset } else { 0 };
                    let (mut skip_entries, mut skip_rows) = if pushed.is_empty() { (over, 0) } else { (0, over) };
                    let stop = if plain || (ordered && a.sorted > 0) { fetch.map(|n| n - over.min(n)) } else { None };
                    self.note(|| {
                        let how = match (&scan.via, &path, scan.index) {
                            (Via::Path, Some(p), _) => format!("read by {}", path_name(def, p)),
                            (Via::IndexOrder, _, Some(ix)) => format!("read in the order of index {}", ix.name),
                            (Via::TableOrder, ..) => format!("read in the order of the {}", if def.pk.is_empty() { "row number" } else { "primary key" }),
                            _ => format!("full scan ({} rows)", self.view.rows(def.id)),
                        };
                        // (the direction is said where it gives the order; all of a table is also
                        // read from its end, for the rows that are equal in a descending sort)
                        format!("{}: {how}{}", src.name, if a.rev && a.sorted > 0 { ", from the last entry down" } else { "" })
                    });
                    let (mut read, mut hits, mut gave_up) = (0u64, 0u64, false);
                    let wanted = fetch.unwrap_or(0) as u64;
                    self.table_rows_dir(def, src, scan.index, scan.ranges.as_deref(), a.rev, &mut skip_entries, &mut |key, row| {
                        if let Some(limit) = scan.budget {
                            // Over the limit, or on the way there: the rows found so far say
                            // how many entries the others will take (none found in `read`
                            // entries is taken for one in twice as many).
                            if read >= limit || (read >= WALK_FLOOR && read % 64 == 0 && wanted * read * 2 / (hits * 2).max(1) > limit) {
                                gave_up = true;
                                return Ok(false);
                            }
                        }
                        read += 1;
                        let row: &[Value] = row;
                        let e = Env { row, up: Some(env) };
                        for c in &pushed {
                            if !self.is_true(&c.e, &e)? {
                                return Ok(true);
                            }
                        }
                        hits += 1;
                        if let Some(g) = &mut grouper {
                            g.add(self, row, env)?;
                            return Ok(true);
                        }
                        if skip_rows > 0 {
                            skip_rows -= 1;
                            return Ok(true);
                        }
                        let kept = out.make(self, row, env, key)?;
                        if let Some(n) = stop {
                            // Enough rows, and (when rows equal in the leading keys still have
                            // to be sorted) this one starts the next run of them. The last row
                            // kept is the latest one, or after the worse rows were dropped the
                            // worst of those kept: either way none kept is beyond it in the
                            // leading keys.
                            if out.len() >= n && (plain || a.full || out.rows.last().is_none_or(|last| out.cmp_keys(last, &kept, a.sorted) != std::cmp::Ordering::Equal)) {
                                return Ok(false);
                            }
                        }
                        out.push(kept);
                        Ok(!(stop.is_some_and(|n| (plain || a.full) && out.len() >= n)))
                    })?;
                    if gave_up {
                        self.note(|| format!("{}: given up after {read} entries (only {hits} row(s) of {wanted} found): too few rows pass the conditions for this to be the cheaper way", src.name));
                        out.restart();
                        continue;
                    }
                    passed = over - skip_entries - skip_rows;
                    if ordered && a.sorted > 0 {
                        self.note(|| {
                            if a.full {
                                let over = if passed > 0 { format!("{passed} passed over, ") } else { String::new() };
                                format!("{}: the rows come in the order asked for: {over}{} read, nothing to sort", src.name, read - (if pushed.is_empty() { 0 } else { passed as u64 }))
                            } else {
                                format!("{}: the rows come ordered by the first {} of {} ORDER BY key(s): {} read", src.name, a.sorted, s.order.len(), read)
                            }
                        });
                    }
                    break;
                }
            }
            if let Some(g) = grouper {
                out.keep = top;
                for row in g.finish(self, env)? {
                    let kept = out.make(self, &row, env, &[])?;
                    out.push(kept);
                }
            }
        } else {
            let rows = self.join(s, env, fetch, if plain { fetch } else { None })?;
            let rows = match &s.group {
                Some(g) => self.group(g, rows, env)?,
                None => rows,
            };
            out.keep = top;
            if s.order.is_empty() {
                out.bare.reserve(rows.len());
            } else {
                out.rows.reserve(if top.is_some() { 0 } else { rows.len() });
            }
            for row in &rows {
                let kept = out.make(self, row, env, &[])?;
                out.push(kept);
            }
        }
        let (seen, sorts) = (out.taken, !s.order.is_empty() && !out.in_order);
        let rows = out.finish();
        if sorts {
            self.note(|| match top {
                Some(n) if (n as u64) < seen => format!("sort: the first {n} of {seen} row(s) kept"),
                _ => format!("sort: {seen} row(s)"),
            });
        }
        Ok((rows, passed))
    }

    fn group(&self, g: &PGroup, rows: Vec<Row>, env: &Env) -> Result<Vec<Row>> {
        let mut grouper = Grouper::new(g);
        for row in &rows {
            grouper.add(self, row, env)?;
        }
        grouper.finish(self, env)
    }

    fn filter(&self, rows: Vec<Row>, c: &Conj, env: &Env) -> Result<Vec<Row>> {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if self.is_true(&c.e, &Env { row: &row, up: Some(env) })? {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// The block's FROM and WHERE: full-width rows that pass every conjunct.
    fn join(&self, s: &PSelect, env: &Env, k: Option<usize>, hint: Option<usize>) -> Result<Vec<Row>> {
        let mut applied = vec![false; s.conj.len()];
        let all: Vec<usize> = (0..s.conj.len()).collect();
        if s.sources.is_empty() {
            return self.join_set(s, &[], vec![Vec::new()], 0, &all, &mut applied, env, None);
        }
        if let Some(r) = &s.retrieve {
            let rows = self.retrieve_rows(s, r, env, k.unwrap_or(10), &mut applied)?;
            let order: Vec<usize> = (1..s.sources.len()).collect();
            return self.join_set(s, &order, rows, 1, &all, &mut applied, env, None);
        }
        let order: Vec<usize> = (0..s.sources.len()).collect();
        self.join_set(s, &order, vec![vec![Value::Null; s.width]], 0, &all, &mut applied, env, hint)
    }

    /// Join the FROM items `order` onto `rel` (whose rows hold the items in `joined`),
    /// applying each conjunct of `conjs` as soon as the items it reads are there.
    #[allow(clippy::too_many_arguments)]
    fn join_set(&self, s: &PSelect, order: &[usize], mut rel: Vec<Row>, mut joined: u64, conjs: &[usize], applied: &mut [bool], env: &Env, hint: Option<usize>) -> Result<Vec<Row>> {
        for &ci in conjs {
            if !applied[ci] && s.conj[ci].mask & !joined == 0 {
                applied[ci] = true;
                rel = self.filter(rel, &s.conj[ci], env)?;
            }
        }
        for (n, &j) in order.iter().enumerate() {
            let bit = 1u64 << j;
            // stopping early is right only if nothing filters after this item's scan
            let stop = if n + 1 == order.len() && joined == 0 && s.sources[j].join == Join::Inner && conjs.iter().all(|&ci| applied[ci] || s.conj[ci].mask == bit) { hint } else { None };
            rel = self.join_one(s, j, rel, joined, conjs, applied, env, stop)?;
            joined |= bit;
            for &ci in conjs {
                if !applied[ci] && s.conj[ci].mask & !joined == 0 {
                    applied[ci] = true;
                    rel = self.filter(rel, &s.conj[ci], env)?;
                }
            }
        }
        Ok(rel)
    }

    #[allow(clippy::too_many_arguments)]
    fn join_one(&self, s: &PSelect, j: usize, left: Vec<Row>, joined: u64, conjs: &[usize], applied: &mut [bool], env: &Env, stop: Option<usize>) -> Result<Vec<Row>> {
        let src = &s.sources[j];
        let bit = 1u64 << j;
        let inner = src.join == Join::Inner;
        // conditions this item decides alone go into its scan; the others link it to the rows so far
        let (mut pushed, mut link): (Vec<&Conj>, Vec<&Conj>) = (Vec::new(), Vec::new());
        if inner {
            for &ci in conjs {
                let c = &s.conj[ci];
                if applied[ci] {
                    continue;
                }
                if c.mask == bit {
                    pushed.push(c);
                    applied[ci] = true;
                } else if c.mask & bit != 0 && c.mask & !(joined | bit) == 0 {
                    link.push(c);
                }
            }
        } else {
            for c in &src.on {
                if c.mask == bit {
                    pushed.push(c);
                } else {
                    link.push(c);
                }
            }
        }
        let (off, width) = (src.off, src.width);
        let mut out = Vec::new();
        let accepts = |row: &Row, checks: &[&Conj]| -> Result<bool> {
            let e = Env { row, up: Some(env) };
            for c in checks {
                if !self.is_true(&c.e, &e)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };

        // an index lookup per row so far, when there are few of them
        if let PKind::Table(def) = &src.kind {
            let candidates: Vec<&Conj> = pushed.iter().chain(link.iter()).copied().collect();
            if let Some(path) = find_path(def, src, &candidates, joined, None) {
                let total = self.view.rows(def.id);
                if left.len() <= 16 || (left.len() as u64).saturating_mul(8) <= total {
                    self.note(|| format!("{}: {} by {} for {} row(s)", src.name, if joined == 0 { "read" } else { "join" }, path_name(def, &path), left.len()));
                    let checks: Vec<&Conj> = if inner { pushed.clone() } else { candidates.clone() };
                    for l in &left {
                        let ranges = self.resolve(def, &path, &Env { row: l, up: Some(env) })?;
                        let mut matched = false;
                        let mut failure = None;
                        self.table_rows(def, src, path.index, ranges.as_deref(), &mut |local| {
                            let mut row = l.clone();
                            for (slot, v) in row[off..off + width].iter_mut().zip(local.drain(..)) {
                                *slot = v;
                            }
                            match accepts(&row, &checks) {
                                Ok(true) => {
                                    matched = true;
                                    out.push(row);
                                    Ok(stop.is_none_or(|n| out.len() < n))
                                }
                                Ok(false) => Ok(true),
                                Err(e) => {
                                    failure = Some(e);
                                    Ok(false)
                                }
                            }
                        })?;
                        if let Some(e) = failure {
                            return Err(e);
                        }
                        if !inner && !matched {
                            out.push(l.clone());
                        }
                        if stop.is_some_and(|n| out.len() >= n) {
                            break;
                        }
                    }
                    return Ok(out);
                }
            }
        }

        // otherwise read the item once (its own conditions applied) ...
        let mut scratch = vec![Value::Null; s.width];
        let mut locals: Vec<Row> = Vec::new();
        let first = joined == 0 && left.len() == 1;
        match &src.kind {
            PKind::Table(def) => {
                let path = find_path(def, src, &pushed, 0, None);
                let ranges = match &path {
                    Some(p) => self.resolve(def, p, &Env { row: &scratch, up: Some(env) })?,
                    None => None,
                };
                self.note(|| match (&path, &ranges) {
                    (Some(p), Some(_)) => format!("{}: read by {}", src.name, path_name(def, p)),
                    _ => format!("{}: full scan ({} rows)", src.name, self.view.rows(def.id)),
                });
                let mut failure = None;
                self.table_rows(def, src, path.as_ref().and_then(|p| p.index), ranges.as_deref(), &mut |local| {
                    let verdict = if pushed.is_empty() {
                        Ok(true)
                    } else {
                        scratch[off..off + width].swap_with_slice(local);
                        let v = accepts(&scratch, &pushed);
                        scratch[off..off + width].swap_with_slice(local);
                        v
                    };
                    match verdict {
                        Ok(true) => {
                            locals.push(std::mem::take(local));
                            Ok(!(first && stop.is_some_and(|n| locals.len() >= n)))
                        }
                        Ok(false) => Ok(true),
                        Err(e) => {
                            failure = Some(e);
                            Ok(false)
                        }
                    }
                })?;
                if let Some(e) = failure {
                    return Err(e);
                }
            }
            PKind::Sub(p) => {
                let rows = self.run(p, env)?;
                self.note(|| format!("{}: subquery ({} rows)", src.name, rows.len()));
                for local in rows.iter() {
                    scratch[off..off + width].clone_from_slice(local);
                    if accepts(&scratch, &pushed)? {
                        locals.push(local.clone());
                    }
                }
            }
            PKind::Retrieve => return Err(err("retrieve(...) must be the first item in FROM")),
        }

        // the first item's rows are the rows so far
        if first && inner {
            if off == 0 && width == s.width {
                return Ok(locals);
            }
            let blank = &left[0];
            return Ok(locals
                .into_iter()
                .map(|local| {
                    let mut row = blank.clone();
                    for (slot, v) in row[off..off + width].iter_mut().zip(local) {
                        *slot = v;
                    }
                    row
                })
                .collect());
        }
        // ... and match it: by hash on the equalities, else row by row
        let mut pairs: Vec<(&B, &B)> = Vec::new();
        for c in &link {
            if let (B::Bin(Op::Eq, l, r), Some((ml, mr))) = (&c.e, c.sides) {
                if ml & bit == 0 && mr == bit {
                    pairs.push((l, r));
                } else if mr & bit == 0 && ml == bit {
                    pairs.push((r, l));
                }
            }
        }
        let mut table: HashMap<Vec<HKey>, Vec<usize>> = HashMap::new();
        if !pairs.is_empty() {
            for (i, local) in locals.iter_mut().enumerate() {
                scratch[off..off + width].swap_with_slice(local);
                let e = Env { row: &scratch, up: Some(env) };
                let key: Result<Option<Vec<HKey>>> = pairs.iter().map(|(_, r)| self.hkey(r, &e)).collect();
                scratch[off..off + width].swap_with_slice(local);
                if let Some(key) = key? {
                    table.entry(key).or_default().push(i);
                }
            }
            self.note(|| format!("{}: hash join on {} key(s), {} row(s) hashed, {} probing", src.name, pairs.len(), locals.len(), left.len()));
        } else if joined != 0 {
            self.note(|| format!("{}: nested loop, {} x {} rows", src.name, left.len(), locals.len()));
        }
        let every: Vec<usize> = (0..locals.len()).collect();
        for l in &left {
            let found: &[usize] = if pairs.is_empty() {
                &every
            } else {
                let e = Env { row: l, up: Some(env) };
                let key: Option<Vec<HKey>> = pairs.iter().map(|(a, _)| self.hkey(a, &e)).collect::<Result<_>>()?;
                match key {
                    Some(key) => table.get(&key).map_or(&[][..], Vec::as_slice),
                    None => &[],
                }
            };
            let mut matched = false;
            for &i in found {
                let mut row = l.clone();
                row[off..off + width].clone_from_slice(&locals[i]);
                if !inner && !accepts(&row, &link)? {
                    continue;
                }
                matched = true;
                out.push(row);
            }
            if !inner && !matched {
                out.push(l.clone());
            }
        }
        Ok(out)
    }

    /// The key ranges a path covers for the values in `env`: None if a value does not fit the
    /// key (read everything and compare row by row), an empty list if nothing can match.
    fn resolve(&self, def: &TableDef, path: &Path<'_>, env: &Env) -> Result<Option<Vec<(Vec<u8>, Vec<u8>)>>> {
        let ty = |i: usize| def.columns.get(path.cols[i] as usize).map_or(Type::Int, |c| c.ty);
        let mut prefix = Vec::new();
        for (i, b) in path.eq.iter().enumerate() {
            match key_value(self.eval(b, env)?, ty(i)) {
                KeyVal::Null => return Ok(Some(Vec::new())),
                KeyVal::Mismatch => return Ok(None),
                KeyVal::Val(v) => encode_key(&v, &mut prefix)?,
            }
        }
        let end = |mut k: Vec<u8>| {
            k.push(K_END);
            k
        };
        let next = path.eq.len();
        Ok(Some(match &path.tail {
            Tail::None => vec![(prefix.clone(), end(prefix))],
            Tail::In(vals) => {
                let mut keys = BTreeSet::new();
                for b in vals.iter() {
                    match key_value(self.eval(b, env)?, ty(next)) {
                        KeyVal::Null => {}
                        KeyVal::Mismatch => return Ok(None),
                        KeyVal::Val(v) => {
                            let mut k = prefix.clone();
                            encode_key(&v, &mut k)?;
                            keys.insert(k);
                        }
                    }
                }
                keys.into_iter().map(|k| (k.clone(), end(k))).collect()
            }
            Tail::Range(lo, hi) => {
                let mut from = prefix.clone();
                if let Some((b, inclusive)) = lo {
                    match key_value(self.eval(b, env)?, ty(next)) {
                        KeyVal::Null => return Ok(Some(Vec::new())),
                        KeyVal::Mismatch => return Ok(None),
                        KeyVal::Val(v) => {
                            encode_key(&v, &mut from)?;
                            if !inclusive {
                                from.push(K_END);
                            }
                        }
                    }
                }
                let mut to = prefix.clone();
                match hi {
                    Some((b, inclusive)) => match key_value(self.eval(b, env)?, ty(next)) {
                        KeyVal::Null => return Ok(Some(Vec::new())),
                        KeyVal::Mismatch => return Ok(None),
                        KeyVal::Val(v) => {
                            encode_key(&v, &mut to)?;
                            if *inclusive {
                                to.push(K_END);
                            }
                        }
                    },
                    None => to.push(K_END),
                }
                vec![(from, to)]
            }
        }))
    }

    /// Call `f` with each row of the table in the key ranges (all rows when None), as the
    /// item's local row: the columns anything reads, the rest NULL, then the row number of a
    /// table without a primary key.
    fn table_rows(&self, def: &TableDef, src: &PSource, index: Option<&IndexDef>, ranges: Option<&[(Vec<u8>, Vec<u8>)]>, f: &mut dyn FnMut(&mut Row) -> Result<bool>) -> Result<()> {
        self.table_rows_dir(def, src, index, ranges, false, &mut 0, &mut |_, row| f(row))
    }

    /// `table_rows` with each row's primary key. The ranges are read in the order given, and
    /// every one of them from its last key down when `rev`. The first `skip` entries are
    /// passed over without their rows being read (`skip` is counted down).
    #[allow(clippy::too_many_arguments)]
    fn table_rows_dir(&self, def: &TableDef, src: &PSource, index: Option<&IndexDef>, ranges: Option<&[(Vec<u8>, Vec<u8>)]>, rev: bool, skip: &mut usize, f: &mut dyn FnMut(&[u8], &mut Row) -> Result<bool>) -> Result<()> {
        let n = def.columns.len();
        let used = &src.used[..n.min(src.used.len())];
        let hidden = def.pk.is_empty();
        // one buffer for every row; a consumer that keeps a row takes it out
        let mut buf: Row = Vec::new();
        let local = |key: &[u8], vals: &mut Row| {
            vals.resize(n, Value::Null);
            if hidden {
                vals.push(key_int(key).map_or(Value::Null, Value::Int));
            }
        };
        let Some(ranges) = ranges else {
            return self.view.scan_dir(def.id, Bound::Unbounded, Bound::Unbounded, rev, &mut |k, r| {
                if *skip > 0 {
                    *skip -= 1;
                    return Ok(true);
                }
                def.decode_used(&r, used, &mut buf)?;
                local(k, &mut buf);
                f(k, &mut buf)
            });
        };
        for (lo, hi) in ranges {
            let mut go = true;
            match index {
                None => self.view.scan_dir(def.id, Bound::Included(lo.as_slice()), Bound::Excluded(hi.as_slice()), rev, &mut |k, r| {
                    if *skip > 0 {
                        *skip -= 1;
                        return Ok(true);
                    }
                    def.decode_used(&r, used, &mut buf)?;
                    local(k, &mut buf);
                    go = f(k, &mut buf)?;
                    Ok(go)
                })?,
                Some(ix) => self.view.index_scan_dir(def.id, ix.id, Bound::Included(lo.as_slice()), Bound::Excluded(hi.as_slice()), rev, &mut |k| {
                    if *skip > 0 {
                        *skip -= 1;
                        return Ok(true);
                    }
                    let pk = &k[key_prefix_len(k, ix.columns.len())..];
                    // the row where it lies: only the columns that are read are decoded
                    self.view.with(def.id, pk, |r| def.decode_used(&r, used, &mut buf))?.ok_or_else(|| crate::error::Error::Corrupt(format!("index {}", ix.name), "an entry without its row".into()))?;
                    local(pk, &mut buf);
                    go = f(pk, &mut buf)?;
                    Ok(go)
                })?,
            }
            if !go {
                break;
            }
        }
        Ok(())
    }

    // ---- retrieval ----

    /// A condition on the retrieval's attributes (for an index over a table: its FILTER
    /// columns and its tenant column) as a column filter, if it has that shape.
    fn as_filter(&self, b: &B, s: &PSelect, env: &Env) -> Result<Option<Filter>> {
        let Some(r) = &s.retrieve else { return Ok(None) };
        let schema = &self.st.space(r.space)?.schema;
        let field = |b: &B| -> Option<(usize, AttrType, String)> {
            match b {
                B::Col(0, R_TENANT) => Some((TENANT, AttrType::Text, "tenant".into())),
                B::Col(0, c) if *c >= R_ATTR && *c < s.sources[0].width => match &r.index {
                    None => {
                        let (name, ty) = &schema.attrs[*c - R_ATTR];
                        Some((*c - R_ATTR, *ty, name.clone()))
                    }
                    Some((def, table)) => {
                        let col = (*c - R_ATTR) as u32;
                        if def.tenant == Some(col) && table.columns[col as usize].ty == Type::Text {
                            return Some((TENANT, AttrType::Text, table.columns[col as usize].name.clone()));
                        }
                        def.filters.iter().position(|f| *f == col).map(|p| (p, schema.attrs[p].1, schema.attrs[p].0.clone()))
                    }
                },
                _ => None,
            }
        };
        let constant = |b: &B, ty: AttrType, name: &str| -> Result<Option<AttrValue>> {
            if mask_of(b, &s.sources) != 0 {
                return Ok(None);
            }
            match (self.eval(b, &Env { row: &[], up: Some(env) })?, ty) {
                (Value::Int(i), AttrType::Int) => Ok(Some(AttrValue::Int(i))),
                (Value::Bool(b), AttrType::Int) => Ok(Some(AttrValue::Int(b as i64))),
                (Value::Text(t), AttrType::Text) => Ok(Some(AttrValue::Text(t))),
                (Value::Null, _) => Err(err(format!("retrieve(): a comparison of {name} with NULL is never true"))),
                (v, AttrType::Int) => Err(err(format!("retrieve(): {name} is an integer attribute; expected an integer, got {}", v.type_name()))),
                (v, AttrType::Text) => Err(err(format!("retrieve(): {name} is a text attribute; expected a string, got {}", v.type_name()))),
            }
        };
        Ok(match b {
            B::Bin(Op::And, l, r) | B::Bin(Op::Or, l, r) => match (self.as_filter(l, s, env)?, self.as_filter(r, s, env)?) {
                (Some(a), Some(c)) => Some(if matches!(b, B::Bin(Op::And, ..)) { Filter::And(vec![a, c]) } else { Filter::Or(vec![a, c]) }),
                _ => None,
            },
            B::Not(x) => self.as_filter(x, s, env)?.map(|f| Filter::Not(Box::new(f))),
            B::Bin(op @ (Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge), l, r) => {
                let (col, val, op) = match (field(l), field(r)) {
                    (Some(c), None) => (c, r, *op),
                    (None, Some(c)) => (c, l, flip(*op)),
                    _ => return Ok(None),
                };
                let Some(v) = constant(val, col.1, &col.2)? else { return Ok(None) };
                let cmp = match op {
                    Op::Eq => CmpOp::Eq,
                    Op::Ne => CmpOp::Ne,
                    Op::Lt => CmpOp::Lt,
                    Op::Le => CmpOp::Le,
                    Op::Gt => CmpOp::Gt,
                    _ => CmpOp::Ge,
                };
                Some(Filter::Cmp(cmp, col.0, v))
            }
            B::InList(x, list, negated) => {
                let Some(col) = field(x) else { return Ok(None) };
                let mut values = Vec::with_capacity(list.len());
                for item in list {
                    match constant(item, col.1, &col.2)? {
                        Some(v) => values.push(v),
                        None => return Ok(None),
                    }
                }
                let f = Filter::In(col.0, values);
                Some(if *negated { Filter::Not(Box::new(f)) } else { f })
            }
            _ => None,
        })
    }

    /// A condition that names documents or chunks: `doc_id = x`, `doc_id IN (...)`,
    /// `doc_id IN (subquery)` and the same for `chunk_id`. Returns (chunks?, ids).
    fn as_ids(&self, b: &B, s: &PSelect, env: &Env) -> Result<Option<(bool, Vec<String>)>> {
        let id_col = |b: &B| match b {
            B::Col(0, R_DOC) => Some(false),
            B::Col(0, R_CHUNK) => Some(true),
            _ => None,
        };
        let e = Env { row: &[], up: Some(env) };
        let text = |v: Value, out: &mut Vec<String>| -> Result<()> {
            match v {
                Value::Text(t) => out.push(t),
                Value::Null => {}
                other => return Err(err(format!("retrieve(): doc_id and chunk_id are TEXT, got {}; use CAST", other.type_name()))),
            }
            Ok(())
        };
        let mut ids = Vec::new();
        let chunks = match b {
            B::Bin(Op::Eq, l, r) => {
                let (kind, val) = match (id_col(l), id_col(r)) {
                    (Some(k), None) => (k, r),
                    (None, Some(k)) => (k, l),
                    _ => return Ok(None),
                };
                if mask_of(val, &s.sources) != 0 {
                    return Ok(None);
                }
                text(self.eval(val, &e)?, &mut ids)?;
                kind
            }
            B::InList(x, list, false) => {
                let Some(kind) = id_col(x) else { return Ok(None) };
                if list.iter().any(|i| mask_of(i, &s.sources) != 0) {
                    return Ok(None);
                }
                for item in list {
                    text(self.eval(item, &e)?, &mut ids)?;
                }
                kind
            }
            B::InSub(x, p, false) => {
                let Some(kind) = id_col(x) else { return Ok(None) };
                if p.outer.iter().any(|(level, _)| *level == 0) {
                    return Ok(None);
                }
                for row in self.run(p, &e)?.iter() {
                    text(row[0].clone(), &mut ids)?;
                }
                kind
            }
            _ => return Ok(None),
        };
        Ok(Some((chunks, ids)))
    }

    fn slots(&self, sp: &Space, chunks: bool, ids: &[String]) -> Result<Bitmap> {
        if !chunks {
            return sp.slots_of_docs(ids);
        }
        let mut b = Bitmap::new(sp.slot_count());
        for id in ids {
            if let Some(slot) = sp.slot_of(id)? {
                b.set(slot as usize);
            }
        }
        Ok(b)
    }

    /// Settle a retrieval's channel and query vector. Over the documents' space the default
    /// is hybrid, as before. Over an index it follows from what was given: text and a vector
    /// are fused, a vector alone is dense, and a text alone is embedded by the index's
    /// model when that model is registered here (hybrid), or searched lexically when the
    /// index has no model. Vectors of different models are never compared.
    fn settle(&self, sp: &Space, r: &PRetrieve, q: &mut Search, mode: Option<Channel>, model: Option<String>) -> Result<()> {
        let declared = r.index.as_ref().and_then(|(def, _)| def.model.as_deref());
        match (&model, declared) {
            (Some(m), Some(d)) if m != d => {
                return Err(err(format!("retrieve(): the index holds vectors of the model {d:?}; a query vector from {m:?} cannot be compared with them, even if the dimensions match")));
            }
            (Some(m), None) => return Err(err(format!("retrieve(): model => {m:?}, but what is searched declares no embedding model"))),
            (None, Some(d)) if q.vector.is_some() => {
                return Err(err(format!(
                    "retrieve(): the index holds vectors of the model {d:?}; add model => '{d}' to confirm the query vector comes from the same model (vectors of different models cannot be compared, even with equal dimensions), or pass only the text and let the registered model embed it"
                )));
            }
            _ => {}
        }
        let Some((def, _)) = &r.index else {
            q.channel = mode.unwrap_or(Channel::Hybrid);
            return Ok(());
        };
        let can_embed = declared.is_some_and(|m| self.db.embedder(m).is_some());
        let asked = mode;
        q.channel = match mode {
            Some(c) => c,
            None if sp.schema.dim == 0 => {
                if q.vector.is_some() {
                    return Err(err(format!("retrieve(): index {} holds no vectors; search it by text", def.name)));
                }
                if q.text.is_none() {
                    return Err(err("retrieve() needs text => ..."));
                }
                Channel::Lexical
            }
            None => match (q.text.is_some(), q.vector.is_some()) {
                (true, true) => Channel::Hybrid,
                (false, true) => Channel::Dense,
                (true, false) if can_embed => Channel::Hybrid,
                (true, false) if matches!(def.vectors, VectorSource::Model { .. }) => {
                    return Err(err(format!(
                        "retrieve(): index {} embeds with the model {:?}, which is not registered in this process; pass vector => ... with model => ..., or ask for mode => 'lexical'",
                        def.name,
                        declared.unwrap_or_default()
                    )));
                }
                (true, false) => Channel::Lexical,
                (false, false) => return Err(err("retrieve() needs text => ... or vector => ...")),
            },
        };
        if matches!(q.channel, Channel::Dense | Channel::Hybrid) && q.vector.is_none() && can_embed {
            if let (Some(text), Some(m)) = (&q.text, declared) {
                match self.db.embed_query(m, sp.schema.dim, text)? {
                    Ok(v) => q.vector = Some(v),
                    // The caller left the channel to the engine and the model failed this
                    // call (down, rate-limited, rejecting the text): the text alone still
                    // answers, and the result says that it did. This was an error once, so
                    // a search by text stopped working whenever the model did.
                    Err(why) if asked.is_none() => {
                        q.channel = Channel::Lexical;
                        *self.fallback.borrow_mut() = Some(format!("answered from the text alone: {why}"));
                    }
                    Err(why) => {
                        let mode = if q.channel == Channel::Dense { "dense" } else { "hybrid" };
                        return Err(err(format!("{why} (the query asks for mode => '{mode}'; with no mode given it is answered from the text alone while the model fails)")));
                    }
                }
            }
        }
        Ok(())
    }

    /// The chunks of the rows of an index's table that satisfy conditions on the table's own
    /// columns: the rows whose values in `cols` are one of `tuples` (when given) and for
    /// which every conjunct in `local` holds. The committed rows are read, like the index.
    /// Tuples over exactly the primary key name the rows directly. Otherwise the table is
    /// read through its primary key or an index when the conditions (or few enough tuples)
    /// fit one, and whole when they do not.
    #[allow(clippy::too_many_arguments)]
    fn rows_allowed(&self, sp: &Space, s: &PSelect, table: &Arc<TableDef>, cols: &[usize], tuples: Option<&[Vec<Value>]>, local: &[usize], env: &Env) -> Result<Bitmap> {
        let mut names: Vec<String> = Vec::new();
        let by_key = local.is_empty() && !table.pk.is_empty() && cols.len() == table.pk.len() && cols.iter().zip(&table.pk).all(|(c, p)| *c == *p as usize);
        if let (true, Some(tuples)) = (by_key, tuples) {
            'tuples: for t in tuples {
                let mut key = Vec::new();
                for (v, &c) in t.iter().zip(&table.pk) {
                    match key_value(v.clone(), table.columns[c as usize].ty) {
                        KeyVal::Val(v) => encode_key(&v, &mut key)?,
                        _ => continue 'tuples,
                    }
                }
                names.push(retrieval::doc_name(table, &key)?);
            }
            self.note(|| format!("retrieve: {} row(s) of {} named by their key", names.len(), table.name));
            return sp.slots_of_docs(&names);
        }
        let allowed: Option<HashSet<Vec<HKey>>> = tuples.map(|ts| ts.iter().map(|t| t.iter().map(HKey::of).collect()).collect());
        let n = table.columns.len();
        let hidden = table.pk.is_empty();
        let mut used = vec![false; n];
        cols.iter().for_each(|&c| used[c] = true);
        table.pk.iter().for_each(|&c| used[c as usize] = true);
        for &ci in local {
            for &c in &s.conj[ci].first {
                if c >= R_ATTR && c - R_ATTR < n {
                    used[c - R_ATTR] = true;
                }
            }
        }
        // the table as a FROM item whose columns sit where the retrieval's row has them
        let need = used.iter().rposition(|u| *u).map_or(0, |i| i + 1);
        let src = PSource { name: table.name.clone(), kind: PKind::Table(table.clone()), off: R_ATTR, width: n + hidden as usize, join: Join::Inner, on: Vec::new(), need, used };
        let blank: Row = vec![Value::Null; s.width];
        let conjs: Vec<&Conj> = local.iter().map(|&ci| &s.conj[ci]).collect();
        // a key range from the conditions, or one range per tuple when an index starts with
        // the tied columns and the tuples are few
        let path = find_path(table, &src, &conjs, 0, None);
        let (mut index, mut ranges) = (None, None);
        if let Some(p) = &path {
            ranges = self.resolve(table, p, &Env { row: &blank, up: Some(env) })?;
            index = p.index;
        }
        let mut how = match (&path, &ranges) {
            (Some(p), Some(_)) => format!("by {}", path_name(table, p)),
            _ => "whole".to_string(),
        };
        if let (None, Some(tuples)) = (&ranges, tuples) {
            let starts = |key: &[u32]| key.len() >= cols.len() && key.iter().zip(cols).all(|(k, c)| *k as usize == *c);
            let by = if !hidden && starts(&table.pk) { Some(None) } else { table.indexes.iter().find(|ix| starts(&ix.columns)).map(Some) };
            if let (Some(ix), true) = (by, !cols.is_empty() && (tuples.len() as u64).saturating_mul(16) <= self.view.base.rows(table.id)) {
                let mut keys = BTreeSet::new();
                let mut exact = true;
                'tuples: for t in tuples {
                    let mut key = Vec::new();
                    for (v, &c) in t.iter().zip(cols) {
                        match key_value(v.clone(), table.columns[c].ty) {
                            KeyVal::Val(v) => encode_key(&v, &mut key)?,
                            KeyVal::Null => continue 'tuples,
                            KeyVal::Mismatch => {
                                exact = false;
                                break 'tuples;
                            }
                        }
                    }
                    keys.insert(key);
                }
                if exact {
                    ranges = Some(
                        keys.into_iter()
                            .map(|k| {
                                let mut end = k.clone();
                                end.push(K_END);
                                (k, end)
                            })
                            .collect(),
                    );
                    index = ix;
                    how = format!("by {} lookup(s) through {}", tuples.len(), ix.map_or("the primary key", |i| i.name.as_str()));
                }
            }
        }
        // the committed rows, like the index
        let committed = Ctx::new(self.db, self.st, View { base: self.view.base, overlay: None }, self.params);
        let mut scratch: Row = vec![Value::Null; s.width];
        let mut read = 0usize;
        committed.table_rows(table, &src, index, ranges.as_deref(), &mut |row| {
            read += 1;
            if let Some(a) = &allowed {
                if cols.iter().any(|&c| row[c].is_null()) || !a.contains(&cols.iter().map(|&c| HKey::of(&row[c])).collect::<Vec<_>>()) {
                    return Ok(true);
                }
            }
            let key = if hidden {
                match row.get(n) {
                    Some(Value::Int(i)) => rowid_key(*i),
                    _ => return Ok(true),
                }
            } else {
                table.key_of(row)?
            };
            if !local.is_empty() {
                scratch[R_ATTR..R_ATTR + n].swap_with_slice(&mut row[..n]);
                let e = Env { row: &scratch, up: Some(env) };
                let mut pass = true;
                for &ci in local {
                    if truth(&self.eval(&s.conj[ci].e, &e)?)? != Some(true) {
                        pass = false;
                        break;
                    }
                }
                scratch[R_ATTR..R_ATTR + n].swap_with_slice(&mut row[..n]);
                if !pass {
                    return Ok(true);
                }
            }
            names.push(retrieval::doc_name(table, &key)?);
            Ok(true)
        })?;
        self.note(|| format!("retrieve: {} of {read} row(s) of {} read {how} pass the conditions on columns that are not FILTER columns", names.len(), table.name));
        sp.slots_of_docs(&names)
    }

    /// The search a retrieval block asks for: its arguments, and every WHERE condition and
    /// inner join as a restriction of the eligible chunks (applied before the top k). The
    /// conjuncts turned into restrictions are marked in `applied`.
    fn retrieve_request(&self, s: &PSelect, r: &PRetrieve, env: &Env, k: usize, applied: &mut [bool]) -> Result<(Search, Option<Arc<Bitmap>>)> {
        let sp = self.st.space(r.space)?;
        let mut q = Search { channel: Channel::Hybrid, k, principal: r.principal.clone(), text: None, vector: None, filter: None, approx: r.approx, fusion: r.fusion.clone(), window: None };
        let (mut mode, mut model) = (None, None);
        for (name, b) in &r.args {
            match (name.as_str(), self.eval(b, env)?) {
                ("mode", Value::Text(m)) => mode = Some(Channel::parse(&m)?),
                ("text", Value::Text(t)) => q.text = Some(t),
                ("text", Value::Null) => {}
                ("vector", Value::Vector(v)) => q.vector = Some(v),
                ("vector", Value::Null) => {}
                ("window", Value::Int(w)) if w >= 0 => q.window = Some(w as usize),
                ("model", Value::Text(m)) => model = Some(m),
                (name, v) => return Err(err(format!("retrieve(): {name} cannot be {}", v.type_name()))),
            }
        }
        self.settle(sp, r, &mut q, mode, model)?;
        let (mut left, mut inner) = (0u64, 0u64);
        for (j, src) in s.sources.iter().enumerate().skip(1) {
            match src.join {
                Join::Left => left |= 1 << j,
                Join::Inner => inner |= 1 << j,
            }
        }
        let before = if r.index.is_some() {
            "retrieve(): this condition cannot be applied before the top k (conditions on the table's columns, doc_id or chunk_id = / IN (...), and inner joins on them can; conditions mixing them with the chunk's text, ordinal or version cannot); to filter the k results afterwards, put the retrieval in a subquery"
        } else {
            "retrieve(): this condition cannot be applied before the top k (conditions on attributes and tenant, doc_id or chunk_id = / IN (...), and inner joins on doc_id or chunk_id can); to filter the k results afterwards, put the retrieval in a subquery"
        };
        let mut filters = Vec::new();
        let mut allow: Option<Bitmap> = None;
        let mut restrict = |b: Bitmap| match &mut allow {
            Some(a) => a.and(&b),
            None => allow = Some(b),
        };
        // (what the join ties, the other side of the equality)
        let mut semi: Vec<(Tie, &B)> = Vec::new();
        // conditions on the table's columns that are not column filters
        let mut local: Vec<usize> = Vec::new();
        let tie = |b: &B| match b {
            B::Col(0, R_DOC) => Some(Tie::Doc),
            B::Col(0, R_CHUNK) => Some(Tie::Chunk),
            B::Col(0, c) if *c >= R_ATTR && r.index.is_some() => Some(Tie::Column(*c - R_ATTR)),
            _ => None,
        };
        for (ci, c) in s.conj.iter().enumerate() {
            if c.mask & left != 0 {
                return Err(err(
                    "retrieve(): a WHERE condition on a LEFT JOINed table would filter after the top k; use an inner JOIN (it restricts the candidates before the top k) or put the retrieval in a subquery",
                ));
            }
            if c.mask & 1 == 0 {
                continue;
            }
            // conditions on the ranking itself cut the ranked list
            if c.first.iter().all(|&col| matches!(col, R_RANK | R_SCORE | R_DETAILS | R_PENDING | R_GENERATION)) {
                continue;
            }
            if c.mask == 1 {
                if let Some(f) = self.as_filter(&c.e, s, env)? {
                    filters.push(f);
                } else if let Some((chunks, ids)) = self.as_ids(&c.e, s, env)? {
                    restrict(self.slots(sp, chunks, &ids)?);
                } else if r.index.is_some() && c.first.iter().all(|&col| col >= R_ATTR) {
                    local.push(ci);
                } else {
                    return Err(err(before));
                }
                applied[ci] = true;
                continue;
            }
            let key: Option<(Tie, &B)> = match (&c.e, c.sides) {
                (B::Bin(Op::Eq, l, r2), Some((ml, mr))) => match (tie(l), tie(r2)) {
                    (Some(t), _) if mr & 1 == 0 => Some((t, &**r2)),
                    (_, Some(t)) if ml & 1 == 0 => Some((t, &**l)),
                    _ => None,
                },
                _ => None,
            };
            match key {
                Some(k) => semi.push(k),
                None => return Err(err(before)),
            }
        }
        // the columns of the index's table that joins tie, in the order they first appear
        let mut tied: Vec<usize> = Vec::new();
        for (t, _) in &semi {
            if let Tie::Column(c) = t {
                if !tied.contains(c) {
                    tied.push(*c);
                }
            }
        }
        let by_id = semi.iter().any(|(t, _)| !matches!(t, Tie::Column(_)));
        if by_id && !tied.is_empty() {
            return Err(err("retrieve(): join the other tables either on doc_id / chunk_id or on the columns of the index's table, not on both in one block"));
        }
        let mut tuples: Vec<Vec<Value>> = Vec::new();
        if !semi.is_empty() {
            // the joined tables alone, with the conditions among themselves
            let order: Vec<usize> = (1..s.sources.len()).filter(|j| inner & (1 << j) != 0).collect();
            let conjs: Vec<usize> = (0..s.conj.len()).filter(|&ci| s.conj[ci].mask & 1 == 0 && s.conj[ci].mask & !inner == 0).collect();
            let mut scratch = vec![false; s.conj.len()];
            let rows = self.join_set(s, &order, vec![vec![Value::Null; s.width]], 0, &conjs, &mut scratch, env, None)?;
            let by_chunk = semi.iter().any(|(t, _)| *t == Tie::Chunk);
            let mut ids: Vec<String> = Vec::new();
            let mut seen: HashSet<Vec<HKey>> = HashSet::new();
            'rows: for row in &rows {
                let e = Env { row, up: Some(env) };
                let (mut doc, mut chunk): (Option<String>, Option<String>) = (None, None);
                let mut tuple: Vec<Value> = vec![Value::Null; tied.len()];
                for (t, b) in &semi {
                    let v = self.eval(b, &e)?;
                    if v.is_null() {
                        continue 'rows;
                    }
                    match t {
                        Tie::Column(c) => {
                            let at = tied.iter().position(|x| x == c).unwrap_or(0);
                            if !tuple[at].is_null() && HKey::of(&tuple[at]) != HKey::of(&v) {
                                continue 'rows;
                            }
                            tuple[at] = v;
                        }
                        _ => {
                            let Value::Text(v) = v else {
                                return Err(err(format!("retrieve(): doc_id and chunk_id are TEXT, the joined value is {}; use CAST", v.type_name())));
                            };
                            let slot = if *t == Tie::Chunk { &mut chunk } else { &mut doc };
                            if slot.as_ref().is_some_and(|x| *x != v) {
                                continue 'rows;
                            }
                            *slot = Some(v);
                        }
                    }
                }
                if !tied.is_empty() {
                    if seen.insert(tuple.iter().map(HKey::of).collect()) {
                        tuples.push(tuple);
                    }
                    continue;
                }
                match (doc, chunk) {
                    (Some(d), Some(c)) => {
                        if c.rsplitn(3, '#').nth(2) == Some(d.as_str()) {
                            ids.push(c);
                        }
                    }
                    (None, Some(c)) | (Some(c), None) => ids.push(c),
                    (None, None) => {}
                }
            }
            if by_id {
                ids.sort_unstable();
                ids.dedup();
                self.note(|| format!("retrieve: the joined tables allow {} {}", ids.len(), if by_chunk { "chunk(s)" } else { "document(s)" }));
                restrict(self.slots(sp, by_chunk, &ids)?);
            } else {
                self.note(|| format!("retrieve: the joined tables allow {} value(s) of the index's table", tuples.len()));
            }
        }
        if let Some((_, table)) = &r.index {
            if !tied.is_empty() || !local.is_empty() {
                restrict(self.rows_allowed(sp, s, table, &tied, if tied.is_empty() { None } else { Some(&tuples) }, &local, env)?);
            }
        }
        q.filter = match filters.len() {
            0 => None,
            1 => filters.pop(),
            _ => Some(Filter::And(filters)),
        };
        Ok((q, allow.map(Arc::new)))
    }

    fn retrieve_rows(&self, s: &PSelect, r: &PRetrieve, env: &Env, k: usize, applied: &mut [bool]) -> Result<Vec<Row>> {
        let sp = self.st.space(r.space)?;
        self.fallback.borrow_mut().take();
        let (q, allow) = self.retrieve_request(s, r, env, k, applied)?;
        let fallback = self.fallback.borrow_mut().take();
        let mut out = self.db.search_in(sp, &q, allow.as_ref())?;
        if let Some(why) = &fallback {
            out.strategy = format!("{why}; {}", out.strategy);
        }
        let used = &s.sources[0].used;
        let stored = used.iter().enumerate().any(|(i, u)| *u && (i == R_TEXT || i == R_TENANT || (i >= R_ATTR && r.index.is_none())));
        // an index over a table: the row's columns, as committed (like the index)
        let of_table: Option<(&TableDef, Vec<bool>)> = match &r.index {
            Some((_, table)) => {
                let cols: Vec<bool> = (0..table.columns.len()).map(|c| used.get(R_ATTR + c).copied().unwrap_or(false)).collect();
                cols.iter().any(|u| *u).then_some((&**table, cols))
            }
            None => None,
        };
        let committed = View { base: self.view.base, overlay: None };
        let mut buf: Row = Vec::new();
        let mut rows = Vec::with_capacity(out.hits.len());
        for (i, h) in out.hits.iter().enumerate() {
            let mut row = vec![Value::Null; s.width];
            row[R_RANK] = Value::Int(i as i64 + 1);
            row[R_CHUNK] = Value::Text(h.chunk_id.clone());
            row[R_DOC] = Value::Text(h.doc_id.clone());
            row[R_VERSION] = Value::Int(h.version);
            row[R_SCORE] = Value::Float(h.score);
            row[R_ORDINAL] = h.chunk_id.rsplit('#').next().and_then(|o| o.parse().ok()).map_or(Value::Null, Value::Int);
            row[R_PENDING] = Value::Bool(h.pending);
            row[R_GENERATION] = Value::Int(r.generation as i64);
            if used[R_DETAILS] {
                if let Some(d) = &h.details {
                    row[R_DETAILS] = Value::Json(serde_json::to_value(d).unwrap_or_default());
                }
            }
            if stored {
                if let Some(slot) = sp.slot_of(&h.chunk_id)? {
                    if used[R_TEXT] {
                        row[R_TEXT] = Value::Text(sp.text(slot)?);
                    }
                    let (attrs, tenant) = sp.slot_attrs(slot)?;
                    row[R_TENANT] = Value::Text(tenant);
                    if r.index.is_none() {
                        for (a, v) in attrs.into_iter().enumerate() {
                            row[R_ATTR + a] = match v {
                                AttrValue::Int(i) => Value::Int(i),
                                AttrValue::Text(t) => Value::Text(t),
                            };
                        }
                    }
                }
            }
            if let Some((table, cols)) = &of_table {
                let stored = match retrieval::key_of_name(table, &h.doc_id) {
                    Some(key) => committed.get(table.id, &key)?,
                    None => None,
                };
                if let Some(bytes) = stored {
                    table.decode_used(&crate::table::RowRef::Full(&bytes), cols, &mut buf)?;
                    for (c, v) in buf.drain(..).enumerate().take(cols.len()) {
                        row[R_ATTR + c] = v;
                    }
                }
            }
            rows.push(row);
        }
        self.note(|| format!("retrieve: {}", out.strategy));
        *self.retrieval.borrow_mut() = Some(Retrieval { strategy: out.strategy, plan: out.plan, eligible: out.eligible, estimated_recall: out.estimated_recall, fallback });
        Ok(rows)
    }
}

/// An index is followed for a block's order (when no condition names a key) while it has
/// read no more than one entry in `WALK_SHARE` of the table's rows, and `WALK_FLOOR` more.
/// Every entry costs a lookup of its row: about what a row of a scan costs while the pages
/// are in memory, many times that when they are not. Past the limit the table is read once
/// instead, and what was spent on the index is lost. So that this is little, the index is
/// also left once `WALK_FLOOR` entries were read and, at the rate rows were found among
/// them, the limit would not do.
const WALK_SHARE: u64 = 8;
const WALK_FLOOR: u64 = 1024;

/// How rows read along a key lie to a block's ORDER BY.
#[derive(Clone, Default)]
struct Along {
    /// The leading ORDER BY keys the rows come sorted by.
    sorted: usize,
    /// The rows come in the block's whole order, ties included: nothing is left to sort.
    full: bool,
    /// When the key is read from its last entry down.
    rev: bool,
    /// The key's first open column is the first ORDER BY key and its NULLs are asked for at
    /// the other end: they are read as a range of their own.
    nulls_apart: bool,
}

/// One way to read a block's table.
struct Scan<'p> {
    index: Option<&'p IndexDef>,
    /// The key ranges in the order they are read; None for the whole table.
    ranges: Option<Vec<(Vec<u8>, Vec<u8>)>>,
    along: Along,
    /// Give up after this many entries.
    budget: Option<u64>,
    via: Via,
}

/// What a scan follows, for EXPLAIN.
enum Via {
    /// The key the conditions name.
    Path,
    /// An index, for its order alone.
    IndexOrder,
    /// The table, for its order and only until there are rows enough.
    TableOrder,
    /// The table, all of it.
    Full,
}

/// How far rows read along a key come in the order `okeys` (per ORDER BY key: the table's
/// column, DESC, NULLS FIRST; None for a key that is not a column).
///
/// The key is `cols`, followed for an index by the primary key; its first `eq` columns are
/// held to one value and `open` says that nothing narrows the next one. Columns that are
/// `fixed` (equal to one value in every row of the answer) order nothing and are passed
/// over, in the key and in ORDER BY alike. Read forwards a key gives ascending values with
/// NULL first, read from its end descending values with NULL last: a key column matches an
/// ORDER BY key that asks for that, or whose column is `never_null`. Rows that are equal in
/// every ORDER BY key are to come by primary key, descending when `tie_desc`.
#[allow(clippy::too_many_arguments)]
fn along(def: &TableDef, index: Option<&IndexDef>, cols: &[u32], eq: usize, open: bool, okeys: &[Option<(usize, bool, bool)>], tie_desc: bool, fixed: &dyn Fn(usize) -> bool, never_null: &dyn Fn(usize) -> bool) -> Along {
    let rowid = [def.columns.len() as u32];
    let pk: &[u32] = if def.pk.is_empty() { &rowid } else { &def.pk };
    let key: Vec<usize> = cols.iter().chain(if index.is_some() { pk.iter() } else { [].iter() }).map(|&c| c as usize).collect();
    let (mut at, mut dir, mut sorted, mut nulls_apart) = (0, None, 0, false);
    let pass = |at: &mut usize| {
        while *at < key.len() && fixed(key[*at]) {
            *at += 1;
        }
    };
    for k in okeys {
        let Some((col, desc, nulls_first)) = *k else { break };
        if fixed(col) {
            sorted += 1;
            continue;
        }
        pass(&mut at);
        if at == key.len() || key[at] != col || dir.is_some_and(|d| d != desc) {
            break;
        }
        // NULLs at the end the key does not have them at
        if nulls_first == desc && !never_null(col) {
            if dir.is_none() && at == eq && at < cols.len() && open {
                nulls_apart = true;
            } else {
                break;
            }
        }
        dir = Some(desc);
        at += 1;
        sorted += 1;
    }
    pass(&mut at);
    // every column of the key is spoken for: no two rows are equal in what was matched
    let unique = at == key.len();
    if unique {
        sorted = okeys.len();
    }
    let mut rev = dir.unwrap_or(tie_desc);
    // rows equal in the ORDER BY keys follow each other by what is left of the key: that is
    // the primary key once the index's own columns are used up
    let ties_by_key = at >= cols.len() || index.is_none();
    let full = sorted == okeys.len() && (unique || (ties_by_key && rev == tie_desc));
    if dir.is_none() && !full {
        // only columns held to one value were matched: the key orders nothing of what is
        // asked, and there is no reason to read it from its end
        sorted = 0;
        rev = false;
    }
    Along { sorted, full, rev, nulls_apart }
}

/// A row on its way out of a block that orders its rows: the projected row, after it its
/// ORDER BY values that are not select items, and what ends a tie: when the row arrived, or
/// where its primary key lies in `Gather::pks` (the place above the low 16 bits, the length
/// in them). Kept small: a sort moves these.
struct Kept {
    row: Row,
    tie: u64,
}

/// The rows of a block as they are projected, and the order they leave in.
struct Gather<'s> {
    s: &'s PSelect,
    /// The rows of a block with an ORDER BY.
    rows: Vec<Kept>,
    /// The rows of a block without one, as they leave: no tie to end, nothing to move, and
    /// the vector is the result (turning `rows` into one costs a reallocation, which a
    /// lookup of one row by its key would pay every time).
    bare: Vec<Row>,
    /// The values of a projected row, and the ORDER BY values that follow them.
    width: usize,
    extra: usize,
    seq: u64,
    /// Rows taken in so far.
    taken: u64,
    /// Rows equal in every ORDER BY key go by primary key; otherwise by when they arrived.
    by_key: bool,
    /// Of such rows, the one with the greater key (or the one that arrived later) is first.
    tie_desc: bool,
    /// The primary keys of the rows held, one after the other (`by_key`).
    pks: Vec<u8>,
    /// Only the first this many are wanted: the others are dropped as the rows come.
    keep: Option<usize>,
    /// Rows were dropped: those held are no longer in the order they arrived.
    pruned: bool,
    /// The rows arrive in the order they leave in.
    in_order: bool,
}

impl<'s> Gather<'s> {
    fn new(s: &'s PSelect) -> Self {
        let extra = s.order.iter().filter(|o| matches!(o.key, OrderKey::Expr(_))).count();
        Gather { s, rows: Vec::new(), bare: Vec::new(), width: s.items.len(), extra, seq: 0, taken: 0, by_key: false, tie_desc: false, pks: Vec::new(), keep: None, pruned: false, in_order: false }
    }

    fn restart(&mut self) {
        self.rows.clear();
        self.bare.clear();
        self.pks.clear();
        self.seq = 0;
        self.taken = 0;
        self.pruned = false;
    }

    /// The order of two rows by the first `upto` ORDER BY keys.
    fn cmp_keys(&self, a: &Kept, b: &Kept, upto: usize) -> std::cmp::Ordering {
        let mut extra = self.width;
        for o in &self.s.order[..upto] {
            let i = match &o.key {
                OrderKey::Out(i) => *i,
                OrderKey::Expr(_) => {
                    extra += 1;
                    extra - 1
                }
            };
            let c = cmp_sort(&a.row[i], &b.row[i], o.desc, o.nulls_first);
            if c != std::cmp::Ordering::Equal {
                return c;
            }
        }
        std::cmp::Ordering::Equal
    }

    fn pk(&self, k: &Kept) -> &[u8] {
        let at = (k.tie >> 16) as usize;
        &self.pks[at..at + (k.tie & 0xFFFF) as usize]
    }

    /// The order two rows leave in. No two rows are equal.
    fn cmp(&self, a: &Kept, b: &Kept) -> std::cmp::Ordering {
        self.cmp_keys(a, b, self.s.order.len()).then_with(|| {
            let o = if self.by_key { self.pk(a).cmp(self.pk(b)) } else { a.tie.cmp(&b.tie) };
            if self.tie_desc {
                o.reverse()
            } else {
                o
            }
        })
    }

    /// Project a row of the block; `pk` is its primary key when the block reads one table.
    fn make(&mut self, cx: &Ctx, row: &[Value], env: &Env, pk: &[u8]) -> Result<Kept> {
        let e = Env { row, up: Some(env) };
        let mut out = Row::with_capacity(self.width + self.extra);
        for b in &self.s.items {
            out.push(cx.eval(b, &e)?);
        }
        if self.extra > 0 {
            for o in &self.s.order {
                if let OrderKey::Expr(b) = &o.key {
                    out.push(cx.eval(b, &e)?);
                }
            }
        }
        self.seq += 1;
        let tie = if self.by_key {
            // a key is at most `MAX_KEY` bytes: its length fits the low 16 bits
            self.pks.extend_from_slice(pk);
            (((self.pks.len() - pk.len()) as u64) << 16) | pk.len() as u64
        } else {
            self.seq
        };
        Ok(Kept { row: out, tie })
    }

    /// Rows held.
    fn len(&self) -> usize {
        self.rows.len() + self.bare.len()
    }

    fn push(&mut self, kept: Kept) {
        self.taken += 1;
        if self.s.order.is_empty() {
            self.bare.push(kept.row);
            return;
        }
        self.rows.push(kept);
        if let Some(n) = self.keep {
            // twice what is wanted, then the better half is kept: a pass over them per `n` rows
            if self.rows.len() >= n.saturating_mul(2).saturating_add(64) {
                let mut rows = std::mem::take(&mut self.rows);
                if n > 0 {
                    rows.select_nth_unstable_by(n - 1, |a, b| self.cmp(a, b));
                }
                rows.truncate(n);
                if self.by_key {
                    // the keys of the rows that are left, and no others
                    let mut pks = Vec::with_capacity(self.pks.len() / 2);
                    for k in &mut rows {
                        let key = self.pk(k);
                        let tie = ((pks.len() as u64) << 16) | key.len() as u64;
                        pks.extend_from_slice(key);
                        k.tie = tie;
                    }
                    self.pks = pks;
                }
                self.rows = rows;
                self.pruned = true;
            }
        }
    }

    fn finish(mut self) -> Vec<Row> {
        if self.s.order.is_empty() {
            let mut rows = std::mem::take(&mut self.bare);
            if self.s.distinct {
                let mut seen = HashSet::new();
                rows.retain(|r| seen.insert(r.iter().map(HKey::of).collect::<Vec<_>>()));
            }
            return rows;
        }
        let mut rows = std::mem::take(&mut self.rows);
        if self.s.distinct {
            let mut seen = HashSet::new();
            rows.retain(|k| seen.insert(k.row[..self.width].iter().map(HKey::of).collect::<Vec<_>>()));
        }
        if !self.s.order.is_empty() && !self.in_order {
            if self.by_key || self.pruned {
                rows.sort_unstable_by(|a, b| self.cmp(a, b));
            } else {
                // the rows are held as they arrived, and a stable sort leaves equal rows as
                // they are held: the later first once they are turned round
                if self.tie_desc {
                    rows.reverse();
                }
                rows.sort_by(|a, b| self.cmp_keys(a, b, self.s.order.len()));
            }
            if let Some(n) = self.keep {
                rows.truncate(n);
            }
        }
        if self.extra > 0 {
            for k in &mut rows {
                k.row.truncate(self.width);
            }
        }
        rows.into_iter().map(|k| k.row).collect()
    }
}

/// The table of a block that reads one table and nothing else.
fn single_table(s: &PSelect) -> Option<&Arc<TableDef>> {
    if s.retrieve.is_some() || s.sources.len() != 1 || s.conj.iter().any(|c| c.mask > 1) {
        return None;
    }
    match &s.sources[0].kind {
        PKind::Table(def) => Some(def),
        _ => None,
    }
}

/// GROUP BY, one row at a time: the groups in the order they first appear.
struct Grouper<'g> {
    g: &'g PGroup,
    index: HashMap<Vec<HKey>, usize>,
    groups: Vec<(Row, Vec<AggState>)>,
}

impl<'g> Grouper<'g> {
    fn new(g: &'g PGroup) -> Self {
        Grouper { g, index: HashMap::new(), groups: Vec::new() }
    }

    fn fresh(&self) -> Vec<AggState> {
        self.g.aggs.iter().map(|a| AggState::new(a.kind, a.distinct)).collect()
    }

    fn add(&mut self, cx: &Ctx, row: &[Value], env: &Env) -> Result<()> {
        let e = Env { row, up: Some(env) };
        let mut hk: Vec<HKey> = Vec::with_capacity(self.g.keys.len());
        for k in &self.g.keys {
            hk.push(cx.hkey(k, &e)?.unwrap_or(HKey::Null));
        }
        // without GROUP BY there is one group and nothing to look up
        let found = if self.g.keys.is_empty() && !self.groups.is_empty() { Some(0) } else { self.index.get(&hk).copied() };
        let gi = match found {
            Some(i) => i,
            None => {
                let keys: Row = self.g.keys.iter().map(|k| cx.eval(k, &e)).collect::<Result<_>>()?;
                let fresh = self.fresh();
                self.groups.push((keys, fresh));
                self.index.insert(hk, self.groups.len() - 1);
                self.groups.len() - 1
            }
        };
        for (a, state) in self.g.aggs.iter().zip(&mut self.groups[gi].1) {
            let v = match &a.arg {
                Some(x) => cx.eval(x, &e)?,
                None => Value::Null,
            };
            let sep = a.sep.as_ref().map(|x| cx.eval(x, &e)).transpose()?;
            state.update(v, sep)?;
        }
        Ok(())
    }

    fn finish(mut self, cx: &Ctx, env: &Env) -> Result<Vec<Row>> {
        if self.groups.is_empty() && self.g.keys.is_empty() {
            let fresh = self.fresh();
            self.groups.push((Vec::new(), fresh));
        }
        let mut out = Vec::with_capacity(self.groups.len());
        for (mut keys, states) in self.groups {
            for s in states {
                keys.push(s.finish()?);
            }
            let keep = match &self.g.having {
                Some(h) => cx.is_true(h, &Env { row: &keys, up: Some(env) })?,
                None => true,
            };
            if keep {
                out.push(keys);
            }
        }
        Ok(out)
    }
}

fn path_name(def: &TableDef, p: &Path<'_>) -> String {
    let how = match p.tail {
        Tail::None => "",
        Tail::In(_) => " and a list",
        Tail::Range(..) => " and a range",
    };
    let on = match p.index {
        Some(ix) => format!("index {}", ix.name),
        None if def.pk.is_empty() => "row number".into(),
        None => "primary key".into(),
    };
    format!("{on} ({} equal column(s){how})", p.eq.len())
}

/// The best way to reach the table's rows given conditions whose values may read the FROM
/// items in `avail`: the key with the longest prefix of equalities, then a list or a range
/// on the next column. Of two keys that are equally good, the one `prefer` likes.
fn find_path<'p>(def: &'p TableDef, src: &PSource, conjs: &[&'p Conj], avail: u64, prefer: Option<&dyn Fn(&Path<'p>) -> bool>) -> Option<Path<'p>> {
    let rowid = [def.columns.len() as u32];
    let mut keys: Vec<(Option<&IndexDef>, &[u32])> = Vec::new();
    keys.push((None, if def.pk.is_empty() { &rowid[..] } else { &def.pk[..] }));
    for ix in &def.indexes {
        keys.push((Some(ix), &ix.columns[..]));
    }
    let mut best: Option<(usize, Path<'p>)> = None;
    for (index, cols) in keys {
        let usable = |col: usize, ops: &[Op]| conjs.iter().flat_map(|c| c.keys.iter()).find(|k| k.col == col && ops.contains(&k.op) && k.mask & !avail == 0);
        let mut eq = Vec::new();
        for &c in cols {
            match usable(src.off + c as usize, &[Op::Eq]) {
                Some(k) => eq.push(&k.val),
                None => break,
            }
        }
        let mut tail = Tail::None;
        if eq.len() < cols.len() {
            let col = src.off + cols[eq.len()] as usize;
            if let Some((_, vals, _)) = conjs.iter().filter_map(|c| c.inlist.as_ref()).find(|(c, _, m)| *c == col && m & !avail == 0) {
                tail = Tail::In(vals);
            } else {
                let lo = usable(col, &[Op::Gt, Op::Ge]).map(|k| (&k.val, k.op == Op::Ge));
                let hi = usable(col, &[Op::Lt, Op::Le]).map(|k| (&k.val, k.op == Op::Le));
                if lo.is_some() || hi.is_some() {
                    tail = Tail::Range(lo, hi);
                }
            }
        }
        let whole = eq.len() == cols.len() && index.is_none_or(|ix| ix.unique);
        let score = eq.len() * 8
            + match tail {
                Tail::None => 0,
                Tail::In(_) => 4,
                Tail::Range(..) => 2,
            }
            + whole as usize;
        if score > 0 {
            let path = Path { index, cols: cols.to_vec(), eq, tail };
            if best.as_ref().is_none_or(|(s, b)| score > *s || (score == *s && prefer.is_some_and(|likes| likes(&path) && !likes(b)))) {
                best = Some((score, path));
            }
        }
    }
    best.map(|(_, p)| p)
}

// ---- statements ----

fn rows_of(columns: Vec<String>, rows: Vec<Row>) -> Rows {
    Rows { columns, rows, ..Rows::default() }
}

fn affected(n: usize) -> Rows {
    rows_of(vec!["rows_affected".into()], vec![vec![Value::Int(n as i64)]])
}

pub fn query(cx: &Ctx, q: &Query) -> Result<Rows> {
    let plan = Rc::new(Binder::new(cx).query(q)?);
    let rows = cx.run(&plan, &Env::ROOT)?;
    cx.results.borrow_mut().clear();
    let rows = Rc::try_unwrap(rows).unwrap_or_else(|rc| (*rc).clone());
    let mut out = rows_of(plan.names.clone(), rows);
    if let Some(r) = cx.retrieval.borrow_mut().take() {
        out.strategy = Some(r.strategy);
        out.plan = Some(r.plan);
        out.eligible = Some(r.eligible);
        out.estimated_recall = Some(r.estimated_recall);
        out.fallback = r.fallback;
    }
    Ok(out)
}

/// Run the query and report how it was answered: for a retrieval the strategy and the plan,
/// and for every query the steps taken (scans, lookups, joins).
pub fn explain(cx: &Ctx, q: &Query) -> Result<Rows> {
    *cx.steps.borrow_mut() = Some(Vec::new());
    let plan = Rc::new(Binder::new(cx).query(q)?);
    let rows = cx.run(&plan, &Env::ROOT)?;
    let mut steps = cx.steps.borrow_mut().take().unwrap_or_default();
    steps.push(format!("result: {} row(s)", rows.len()));
    let steps_json = Value::Json(serde_json::Value::from(steps.clone()));
    match cx.retrieval.borrow_mut().take() {
        Some(r) => Ok(Rows {
            columns: ["strategy", "plan", "eligible", "estimated_recall", "steps"].iter().map(|c| c.to_string()).collect(),
            rows: vec![vec![Value::Text(r.strategy.clone()), Value::Json(serde_json::to_value(&r.plan).unwrap_or_default()), Value::Int(r.eligible as i64), Value::Float(r.estimated_recall), steps_json]],
            strategy: Some(r.strategy),
            plan: Some(r.plan),
            eligible: Some(r.eligible),
            estimated_recall: Some(r.estimated_recall),
            fallback: r.fallback,
        }),
        None => Ok(rows_of(vec!["step".into()], steps.into_iter().map(|s| vec![Value::Text(s)]).collect())),
    }
}

/// WHY NOT 'chunk' <retrieval>: the first stage that keeps the chunk out of the answer.
pub fn why_not(cx: &Ctx, chunk: &str, q: &Query) -> Result<Rows> {
    why_not_bound(cx, &Binder::new(cx).query(q)?, |_| Ok(Some(chunk.to_string())))
}

/// WHY NOT ROW (key) [CHUNK n] <retrieval over a table's index>: the same for the chunk of
/// the row with this primary key. A row that is not there gets the answer of a chunk that
/// does not exist.
pub fn why_not_row(cx: &Ctx, key: &[Value], ordinal: u32, q: &Query) -> Result<Rows> {
    why_not_bound(cx, &Binder::new(cx).query(q)?, |r| {
        let Some((_, table)) = &r.index else { return Err(err("WHY NOT ROW needs a retrieval over a table's index; name a chunk of the documents by its id")) };
        let types: Vec<Type> = if table.pk.is_empty() { vec![Type::Int] } else { table.pk.iter().map(|&c| table.columns[c as usize].ty).collect() };
        if key.len() != types.len() {
            return Err(err(format!("WHY NOT ROW: the key of {} has {} column(s), {} given", table.name, types.len(), key.len())));
        }
        let mut bytes = Vec::new();
        for (v, ty) in key.iter().zip(types) {
            match key_value(v.clone(), ty) {
                KeyVal::Val(v) => encode_key(&v, &mut bytes)?,
                _ => return Ok(None),
            }
        }
        cx.st.space(r.space)?.chunk_of(&retrieval::doc_name(table, &bytes)?, ordinal)
    })
}

fn why_not_bound(cx: &Ctx, plan: &Plan, chunk: impl FnOnce(&PRetrieve) -> Result<Option<String>>) -> Result<Rows> {
    let PBody::Select(s) = &plan.body else { return Err(err("WHY NOT needs a SELECT ... FROM retrieve(...)")) };
    let Some(r) = &s.retrieve else { return Err(err("WHY NOT needs a SELECT ... FROM retrieve(...)")) };
    // no chunk id holds this character, so the answer is that of a chunk that does not exist
    let chunk = chunk(r)?.unwrap_or_else(|| "\u{0}".to_string());
    let chunk = chunk.as_str();
    let limit = plan.limit.as_ref().map(|b| count_of(cx.eval(b, &Env::ROOT)?, "FETCH FIRST / LIMIT")).transpose()?;
    let offset = plan.offset.as_ref().map(|b| count_of(cx.eval(b, &Env::ROOT)?, "OFFSET")).transpose()?.unwrap_or(0);
    let mut applied = vec![false; s.conj.len()];
    let (search, allow) = cx.retrieve_request(s, r, &Env::ROOT, limit.map_or(10, |l| l.saturating_add(offset)), &mut applied)?;
    let w = cx.db.why_not_in(cx.st.space(r.space)?, &search, chunk, allow.as_ref())?;
    Ok(rows_of(
        ["stage", "detail", "csn", "explain_version"].iter().map(|c| c.to_string()).collect(),
        vec![vec![Value::Text(w.stage.to_string()), w.detail.clone().map_or(Value::Null, Value::Json), Value::Int(w.csn as i64), Value::Int(w.explain_version as i64)]],
    ))
}

/// The rows a statement targets (whole, with their keys), and expressions bound in the
/// table's scope: `exprs` first, then the RETURNING items.
struct Target {
    def: Arc<TableDef>,
    rows: Vec<(Vec<u8>, Row)>,
    exprs: Vec<B>,
    returning: Vec<B>,
    names: Vec<String>,
}

fn target(cx: &Ctx, table: &str, alias: Option<&String>, filter: Option<&Expr>, exprs: &[&Expr], returning: &[Item], scan: bool) -> Result<Target> {
    let def = cx.view.catalog().get(table).cloned().ok_or_else(|| err(format!("no such table: {table}")))?;
    let mut items: Vec<Item> = exprs.iter().map(|e| Item::Expr((*e).clone(), None, String::new())).collect();
    items.extend(returning.iter().cloned());
    if items.is_empty() {
        items.push(Item::Expr(Expr::Lit(Value::Null), None, String::new()));
    }
    let from = super::parse::From { source: Source::Table(table.to_string()), alias: alias.cloned(), join: Join::Inner, on: None, at: 0 };
    let select = Select { items, from: vec![from], filter: filter.cloned(), ..Select::default() };
    let mut binder = Binder::new(cx);
    binder.whole_rows = true;
    let (sel, mut names) = binder.select(&select, &[], None)?;
    let mut bound = sel.items.clone();
    let returning_b = bound.split_off(exprs.len().min(bound.len()));
    let names = names.split_off(exprs.len().min(names.len()));
    let mut rows = Vec::new();
    if scan {
        let n = def.columns.len();
        for row in cx.join(&sel, &Env::ROOT, None, None)? {
            let key = if def.pk.is_empty() {
                match &row[n] {
                    Value::Int(id) => rowid_key(*id),
                    _ => return Err(err("a row without its row number")),
                }
            } else {
                def.key_of(&row)?
            };
            rows.push((key, row));
        }
    }
    let (returning_b, names) = if returning.is_empty() { (Vec::new(), Vec::new()) } else { (returning_b, names) };
    Ok(Target { def, rows, exprs: bound, returning: returning_b, names })
}

/// The row as the table stores it: every value converted to its column's type, NOT NULL and
/// the primary key checked.
fn store_row(def: &TableDef, row: &mut [Value]) -> Result<()> {
    for (i, c) in def.columns.iter().enumerate() {
        let v = c.ty.store(std::mem::replace(&mut row[i], Value::Null)).map_err(|e| err(format!("{}.{}: {e}", def.name, c.name)))?;
        if v.is_null() && (c.not_null || def.pk.contains(&(i as u32))) {
            return Err(err(format!("{}.{} must not be NULL", def.name, c.name)));
        }
        row[i] = v;
    }
    Ok(())
}

/// The rows that hold the same values as `row` in a unique index: (index, their key).
fn unique_conflicts(view: View, def: &TableDef, row: &[Value], key: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    for ix in def.indexes.iter().filter(|ix| ix.unique) {
        if ix.columns.iter().any(|&c| row[c as usize].is_null()) {
            continue;
        }
        let prefix = encode_keys(&ix.columns.iter().map(|&c| row[c as usize].clone()).collect::<Vec<_>>())?;
        let mut end = prefix.clone();
        end.push(K_END);
        let mut other = None;
        view.index_scan(def.id, ix.id, Bound::Included(&prefix), Bound::Excluded(&end), &mut |k| {
            if &k[prefix.len()..] != key {
                other = Some(k[prefix.len()..].to_vec());
                return Ok(false);
            }
            Ok(true)
        })?;
        if let Some(pk) = other {
            out.push((ix.name.clone(), pk));
        }
    }
    Ok(out)
}

/// The constraint an ON CONFLICT clause names.
enum Arbiter {
    Any,
    Key,
    Index(String),
}

fn conflict_target(def: &TableDef, cols: Option<&Vec<String>>) -> Result<Arbiter> {
    let Some(cols) = cols else { return Ok(Arbiter::Any) };
    let mut want: Vec<u32> = cols.iter().map(|c| def.col(c).map(|i| i as u32).ok_or_else(|| err(format!("{}: no such column {c}", def.name)))).collect::<Result<_>>()?;
    want.sort_unstable();
    let same = |have: &[u32]| {
        let mut have = have.to_vec();
        have.sort_unstable();
        have == want
    };
    if !def.pk.is_empty() && same(&def.pk) {
        return Ok(Arbiter::Key);
    }
    match def.indexes.iter().find(|ix| ix.unique && same(&ix.columns)) {
        Some(ix) => Ok(Arbiter::Index(ix.name.clone())),
        None => Err(err(format!("ON CONFLICT ({}): {} has no primary key or unique index on exactly these columns", cols.join(", "), def.name))),
    }
}

fn duplicate(def: &TableDef, index: Option<&str>) -> crate::error::Error {
    match index {
        None => err(format!("{}: a row with this primary key already exists", def.name)),
        Some(ix) => err(format!("{}: a row with the same values already exists (unique index {ix})", def.name)),
    }
}

/// Put a new row, failing on a duplicate.
fn put_new(st: &State, ov: &mut Overlay, def: &TableDef, key: Vec<u8>, row: &[Value]) -> Result<()> {
    let view = View { base: &st.tables, overlay: Some(&*ov) };
    if view.get(def.id, &key)?.is_some() {
        return Err(duplicate(def, None));
    }
    if let Some((ix, _)) = unique_conflicts(view, def, row, &key)?.first() {
        return Err(duplicate(def, Some(ix)));
    }
    ov.put(def, key, None, row, encode_row(&row[..def.columns.len()]))
}

fn returning_rows(db: &Database, st: &State, ov: &Overlay, params: &[Value], t: &Target, rows: &[Row]) -> Result<Rows> {
    let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(&*ov) }, params);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let e = Env { row, up: None };
        out.push(t.returning.iter().map(|b| cx.eval(b, &e)).collect::<Result<Row>>()?);
    }
    Ok(rows_of(t.names.clone(), out))
}

#[allow(clippy::too_many_arguments)]
pub fn insert(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], table: &str, columns: Option<&Vec<String>>, source: &Query, on_conflict: Option<&OnConflict>, returning: &[Item]) -> Result<Rows> {
    // read: the rows to insert, and the expressions an upsert evaluates
    let (t, incoming, upsert) = {
        let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(&*ov) }, params);
        let t = target(&cx, table, None, None, &[], returning, false)?;
        let def = &t.def;
        let positions: Vec<usize> = match columns {
            Some(cols) => {
                let mut seen = HashSet::new();
                cols.iter()
                    .map(|c| {
                        let i = def.col(c).ok_or_else(|| err(format!("{}: no such column {c}", def.name)))?;
                        if !seen.insert(i) {
                            return Err(err(format!("column {c} is given twice")));
                        }
                        Ok(i)
                    })
                    .collect::<Result<_>>()?
            }
            None => (0..def.columns.len()).collect(),
        };
        let plan = Rc::new(Binder::new(&cx).query(source)?);
        let default_values = matches!(&source.body, Body::Values(rows) if rows.len() == 1 && rows[0].is_empty());
        if !default_values && plan.names.len() != positions.len() {
            return Err(err(format!("{} value(s) for {} column(s)", plan.names.len(), positions.len())));
        }
        let incoming: Vec<Row> = cx
            .run(&plan, &Env::ROOT)?
            .iter()
            .map(|r| {
                let mut row: Row = def.columns.iter().map(ColumnDef::default_value).collect();
                if !default_values {
                    for (v, &p) in r.iter().zip(&positions) {
                        row[p] = v.clone();
                    }
                }
                row
            })
            .collect();
        let upsert = match on_conflict {
            Some(OnConflict::Update(_, sets, filter)) => {
                // the existing row, then the row that could not be inserted as "excluded"
                let n = def.columns.len();
                let mut scope = Scope::default();
                for (i, c) in def.columns.iter().enumerate() {
                    scope.cols.push(ScopeCol { table: def.name.clone(), name: c.name.clone(), idx: Some(i), qualified: false });
                }
                for (i, c) in def.columns.iter().enumerate() {
                    scope.cols.push(ScopeCol { table: "excluded".into(), name: c.name.clone(), idx: Some(n + i), qualified: false });
                }
                let mut b = Binder::new(&cx);
                b.scopes.push(scope);
                let mut bound = Vec::new();
                for (c, e) in sets {
                    let i = def.col(c).ok_or_else(|| err(format!("{}: no such column {c}", def.name)))?;
                    bound.push((i, b.expr(e)?));
                }
                Some((bound, filter.as_ref().map(|f| b.expr(f)).transpose()?))
            }
            _ => None,
        };
        (t, incoming, upsert)
    };
    let def = t.def.clone();
    let n = def.columns.len();
    let auto = def.pk.len() == 1 && def.columns[def.pk[0] as usize].ty == Type::Int;
    let target = match on_conflict {
        Some(OnConflict::Nothing(cols)) | Some(OnConflict::Update(cols, ..)) => conflict_target(&def, cols.as_ref())?,
        _ => Arbiter::Any,
    };
    let mut done: Vec<Row> = Vec::new();
    for mut row in incoming {
        let view = View { base: &st.tables, overlay: Some(&*ov) };
        if auto && row[def.pk[0] as usize].is_null() {
            row[def.pk[0] as usize] = Value::Int(view.next_rowid(def.id));
        }
        store_row(&def, &mut row)?;
        let key = if def.pk.is_empty() {
            let id = view.next_rowid(def.id);
            row.push(Value::Int(id));
            rowid_key(id)
        } else {
            def.key_of(&row)?
        };
        let existing = view.get(def.id, &key)?.is_some();
        let others = unique_conflicts(view, &def, &row, &key)?;
        if !existing && others.is_empty() {
            ov.put(&def, key, None, &row, encode_row(&row[..n]))?;
            done.push(row);
            continue;
        }
        // the row in the way that ON CONFLICT names; a conflict it does not name is an error
        let named: Option<Vec<u8>> = match &target {
            Arbiter::Any if existing => Some(key.clone()),
            Arbiter::Any => others.first().map(|(_, pk)| pk.clone()),
            Arbiter::Key => existing.then(|| key.clone()),
            Arbiter::Index(ix) => others.iter().find(|(name, _)| name == ix).map(|(_, pk)| pk.clone()),
        };
        let unnamed = || duplicate(&def, if existing && !matches!(target, Arbiter::Key) { None } else { others.iter().map(|(name, _)| name.as_str()).find(|name| !matches!(&target, Arbiter::Index(ix) if ix == name)) });
        match on_conflict {
            None => return Err(duplicate(&def, if existing { None } else { others.first().map(|(name, _)| name.as_str()) })),
            Some(OnConflict::Nothing(_)) => {
                if named.is_none() {
                    return Err(unnamed());
                }
            }
            Some(OnConflict::Replace) => {
                // every row in the way goes: the one with this key and those with the same unique values
                loop {
                    let view = View { base: &st.tables, overlay: Some(&*ov) };
                    let victim = match view.get(def.id, &key)? {
                        Some(old) => Some((key.clone(), old)),
                        None => match unique_conflicts(view, &def, &row, &key)?.pop() {
                            Some((_, pk)) => view.get(def.id, &pk)?.map(|old| (pk, old)),
                            None => None,
                        },
                    };
                    let Some((pk, old)) = victim else { break };
                    ov.delete(&def, pk, &def.decode(&old, n)?)?;
                }
                ov.put(&def, key, None, &row, encode_row(&row[..n]))?;
                done.push(row);
            }
            Some(OnConflict::Update(..)) => {
                let Some(other_key) = named else { return Err(unnamed()) };
                let (sets, filter) = upsert.as_ref().expect("bound above");
                let old_bytes = View { base: &st.tables, overlay: Some(&*ov) }.get(def.id, &other_key)?.ok_or_else(|| err("the conflicting row disappeared"))?;
                let old = def.decode(&old_bytes, n)?;
                let mut both = old.clone();
                both.extend(row[..n].iter().cloned());
                let mut new = old.clone();
                {
                    let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(&*ov) }, params);
                    let e = Env { row: &both, up: None };
                    if let Some(f) = filter {
                        if !cx.is_true(f, &e)? {
                            continue;
                        }
                    }
                    for (i, b) in sets {
                        new[*i] = cx.eval(b, &e)?;
                    }
                }
                store_row(&def, &mut new)?;
                let new_key = if def.pk.is_empty() { other_key.clone() } else { def.key_of(&new)? };
                if def.pk.is_empty() {
                    new.push(key_int(&other_key).map_or(Value::Null, Value::Int));
                }
                ov.delete(&def, other_key, &old)?;
                put_new(st, ov, &def, new_key, &new)?;
                done.push(new);
            }
        }
    }
    if returning.is_empty() {
        return Ok(affected(done.len()));
    }
    returning_rows(db, st, ov, params, &t, &done)
}

#[allow(clippy::too_many_arguments)]
pub fn update(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], table: &str, alias: Option<&String>, sets: &[(String, Expr)], filter: Option<&Expr>, returning: &[Item]) -> Result<Rows> {
    let (t, changes) = {
        let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(&*ov) }, params);
        let exprs: Vec<&Expr> = sets.iter().map(|(_, e)| e).collect();
        let t = target(&cx, table, alias, filter, &exprs, returning, true)?;
        let mut cols = Vec::new();
        for (c, _) in sets {
            let i = t.def.col(c).ok_or_else(|| err(format!("{}: no such column {c}", t.def.name)))?;
            if cols.contains(&i) {
                return Err(err(format!("column {c} is set twice")));
            }
            cols.push(i);
        }
        let mut changes = Vec::with_capacity(t.rows.len());
        for (key, old) in &t.rows {
            let e = Env { row: old, up: None };
            let mut new = old.clone();
            for (&i, b) in cols.iter().zip(&t.exprs) {
                new[i] = cx.eval(b, &e)?;
            }
            store_row(&t.def, &mut new)?;
            let new_key = if t.def.pk.is_empty() { key.clone() } else { t.def.key_of(&new)? };
            changes.push((key.clone(), new_key, new));
        }
        (t, changes)
    };
    // the old rows leave first, so the statement may move rows onto each other's old keys
    for (key, old) in &t.rows {
        ov.delete(&t.def, key.clone(), old)?;
    }
    let mut done = Vec::with_capacity(changes.len());
    for (_, new_key, new) in changes {
        put_new(st, ov, &t.def, new_key, &new)?;
        done.push(new);
    }
    if returning.is_empty() {
        return Ok(affected(done.len()));
    }
    returning_rows(db, st, ov, params, &t, &done)
}

pub fn delete(db: &Database, st: &State, ov: &mut Overlay, params: &[Value], table: &str, alias: Option<&String>, filter: Option<&Expr>, returning: &[Item]) -> Result<Rows> {
    let t = {
        let cx = Ctx::new(db, st, View { base: &st.tables, overlay: Some(&*ov) }, params);
        target(&cx, table, alias, filter, &[], returning, true)?
    };
    for (key, old) in &t.rows {
        ov.delete(&t.def, key.clone(), old)?;
    }
    if returning.is_empty() {
        return Ok(affected(t.rows.len()));
    }
    let rows: Vec<Row> = t.rows.iter().map(|(_, r)| r.clone()).collect();
    returning_rows(db, st, ov, params, &t, &rows)
}

fn check_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 128 || name.contains('\u{0}') {
        return Err(err(format!("bad {what} name {name:?}")));
    }
    Ok(())
}

fn column_def(table: &str, c: &ColumnSpec) -> Result<ColumnDef> {
    check_name("column", &c.name)?;
    let default = match &c.default {
        Some(v) => {
            let stored = c.ty.store(v.clone()).map_err(|e| err(format!("{table}.{}: the default is {e}", c.name)))?;
            let mut bytes = Vec::new();
            encode_value(&stored, &mut bytes);
            (!stored.is_null()).then_some(bytes)
        }
        None => None,
    };
    Ok(ColumnDef { name: c.name.clone(), ty: c.ty, not_null: c.not_null, default })
}

fn key_columns(def: &TableDef, cols: &[String], what: &str) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(cols.len());
    for c in cols {
        let i = def.col(c).ok_or_else(|| err(format!("{}: no such column {c}", def.name)))?;
        if matches!(def.columns[i].ty, Type::Vector(_) | Type::Json) {
            return Err(err(format!("{}.{c}: a {} column cannot be part of {what}", def.name, def.columns[i].ty.name())));
        }
        if out.contains(&(i as u32)) {
            return Err(err(format!("column {c} appears twice in {what}")));
        }
        out.push(i as u32);
    }
    Ok(out)
}

pub fn create_table(ov: &mut Overlay, name: &str, if_not_exists: bool, columns: &[ColumnSpec], pk: &[String], uniques: &[Vec<String>]) -> Result<Rows> {
    check_name("table", name)?;
    if ov.catalog.get(name).is_some() {
        if if_not_exists {
            return Ok(Rows::ok());
        }
        return Err(err(format!("table {name} already exists")));
    }
    if name == "retrieve" || name == "excluded" {
        return Err(err(format!("{name} is not available as a table name")));
    }
    let mut def = TableDef { id: 0, name: name.to_string(), columns: Vec::new(), pk: Vec::new(), indexes: Vec::new() };
    for c in columns {
        if def.col(&c.name).is_some() {
            return Err(err(format!("column {} is declared twice", c.name)));
        }
        def.columns.push(column_def(name, c)?);
    }
    let inline: Vec<String> = columns.iter().filter(|c| c.primary).map(|c| c.name.clone()).collect();
    if inline.len() > 1 || (!inline.is_empty() && !pk.is_empty()) {
        return Err(err("a table has one PRIMARY KEY; for several columns write PRIMARY KEY (a, b)"));
    }
    def.pk = key_columns(&def, if pk.is_empty() { &inline } else { pk }, "the primary key")?;
    def.id = ov.catalog.take_id();
    let mut unique_sets: Vec<Vec<String>> = columns.iter().filter(|c| c.unique).map(|c| vec![c.name.clone()]).collect();
    unique_sets.extend(uniques.iter().cloned());
    for cols in unique_sets {
        let columns = key_columns(&def, &cols, "a UNIQUE constraint")?;
        let ix = format!("{name}_{}_key", cols.join("_"));
        if ov.catalog.index_owner(&ix).is_some() || def.indexes.iter().any(|i| i.name == ix) {
            return Err(err(format!("index {ix} already exists")));
        }
        def.indexes.push(IndexDef { id: ov.catalog.take_id(), name: ix, columns, unique: true });
    }
    ov.create_table(def);
    Ok(Rows::ok())
}

pub fn drop_table(ov: &mut Overlay, name: &str, if_exists: bool) -> Result<Rows> {
    match ov.catalog.get(name).cloned() {
        Some(def) => {
            ov.drop_table(&def);
            Ok(Rows::ok())
        }
        None if if_exists => Ok(Rows::ok()),
        None => Err(err(format!("no such table: {name}"))),
    }
}

pub fn create_index(st: &State, ov: &mut Overlay, name: &str, table: &str, columns: &[String], unique: bool, if_not_exists: bool) -> Result<Rows> {
    check_name("index", name)?;
    if ov.catalog.retrievals.contains_key(name) {
        return Err(err(format!("{name} is a retrieval index")));
    }
    if ov.catalog.index_owner(name).is_some() {
        if if_not_exists {
            return Ok(Rows::ok());
        }
        return Err(err(format!("index {name} already exists")));
    }
    let def = ov.catalog.get(table).cloned().ok_or_else(|| err(format!("no such table: {table}")))?;
    let cols = key_columns(&def, columns, "an index")?;
    let ix = IndexDef { id: 0, name: name.to_string(), columns: cols, unique };
    // the entries of every row this transaction sees
    let view = View { base: &st.tables, overlay: Some(&*ov) };
    let want = ix.columns.iter().map(|&c| c as usize + 1).max().unwrap_or(0);
    let mut entries = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut clash = false;
    view.scan(def.id, Bound::Unbounded, Bound::Unbounded, &mut |k, r| {
        let row = def.decode_ref(&r, want)?;
        let entry = def.index_key(&ix, &row, k)?;
        if unique && !ix.columns.iter().any(|&c| row[c as usize].is_null()) && !seen.insert(entry[..entry.len() - k.len()].to_vec()) {
            clash = true;
            return Ok(false);
        }
        entries.push(entry);
        Ok(true)
    })?;
    if clash {
        return Err(err(format!("{table}: cannot create unique index {name}, two rows have the same values")));
    }
    let ix = IndexDef { id: ov.catalog.take_id(), ..ix };
    ov.create_index(&def, ix, entries);
    Ok(Rows::ok())
}

pub fn drop_index(ov: &mut Overlay, name: &str, if_exists: bool) -> Result<Rows> {
    let found = ov.catalog.index_owner(name).map(|(t, ix)| (t.clone(), ix.id));
    match found {
        Some((def, id)) => {
            ov.drop_index(&def, id);
            Ok(Rows::ok())
        }
        None if if_exists => Ok(Rows::ok()),
        None => Err(err(format!("no such index: {name}"))),
    }
}

pub fn add_column(st: &State, ov: &mut Overlay, table: &str, column: &ColumnSpec) -> Result<Rows> {
    let def = ov.catalog.get(table).cloned().ok_or_else(|| err(format!("no such table: {table}")))?;
    if def.col(&column.name).is_some() {
        return Err(err(format!("{table} already has a column {}", column.name)));
    }
    if column.primary || column.unique {
        return Err(err("an added column cannot be PRIMARY KEY or UNIQUE; create a unique index after adding it"));
    }
    let c = column_def(table, column)?;
    let rows = View { base: &st.tables, overlay: Some(&*ov) }.rows(def.id);
    if c.not_null && c.default.is_none() && rows > 0 {
        return Err(err(format!("{table}.{}: a NOT NULL column added to a table with rows needs a DEFAULT", c.name)));
    }
    ov.add_column(&def, c);
    Ok(Rows::ok())
}

/// CREATE RETRIEVAL INDEX: check the definition against the table and record it. The index's
/// documents are derived from the table's rows when the transaction commits.
pub fn create_retrieval(db: &Database, st: &State, ov: &mut Overlay, spec: &RetrievalSpec) -> Result<Rows> {
    let name = &spec.name;
    check_name("retrieval index", name)?;
    if ov.catalog.serving(name).is_some() || ov.catalog.generations.contains_key(name) {
        if spec.if_not_exists {
            return Ok(Rows::ok());
        }
        return Err(err(format!("retrieval index {name} already exists")));
    }
    if ov.catalog.index_owner(name).is_some() {
        return Err(err(format!("{name} is an index of a table; a retrieval index needs a name of its own")));
    }
    let def = define_retrieval(db, st, ov, spec, name)?;
    ov.create_retrieval(def);
    Ok(Rows::ok())
}

/// The definition `spec` asks for, checked against its table; `name` is the definition's own
/// name (the index's, or `index#number` for a later generation).
fn define_retrieval(db: &Database, st: &State, ov: &mut Overlay, spec: &RetrievalSpec, name: &str) -> Result<RetrievalDef> {
    let table = ov.catalog.get(&spec.table).cloned().ok_or_else(|| err(format!("no such table: {}", spec.table)))?;
    let col = |c: &str, what: &str| table.col(c).map(|i| i as u32).ok_or_else(|| err(format!("{}: no column {c} ({what})", table.name)));
    let ty = |c: u32| table.columns[c as usize].ty;
    if spec.columns.is_empty() {
        return Err(err("a retrieval index needs at least one text column"));
    }
    let mut text = Vec::new();
    for c in &spec.columns {
        let i = col(c, "a text column of the index")?;
        if ty(i) != Type::Text {
            return Err(err(format!("{}.{c} is {}; a retrieval index reads TEXT columns", table.name, ty(i).name())));
        }
        if text.contains(&i) {
            return Err(err(format!("column {c} given twice")));
        }
        text.push(i);
    }
    let chunking = match spec.chunk {
        Some((size, overlap)) if size > 0 => Chunking::Chars { size, overlap },
        _ => Chunking::Whole,
    };
    let (vectors, dim) = if let Some(v) = &spec.vector {
        let i = col(v, "the vector column")?;
        let Type::Vector(n) = ty(i) else { return Err(err(format!("{}.{v} is {}; VECTOR needs a VECTOR(n) column", table.name, ty(i).name()))) };
        if chunking != Chunking::Whole {
            return Err(err("a row brings one vector, so VECTOR column cannot be combined with CHUNK; use EMBED WITH to embed each chunk"));
        }
        (VectorSource::Column(i), n)
    } else if spec.embed {
        let model = spec.model.as_deref().unwrap_or_default();
        let registered = db.embedder(model).map(|e| e.dim() as u32);
        let dim = match (spec.dimension, registered) {
            (Some(d), Some(r)) if d != r => return Err(err(format!("DIMENSION {d}, but the registered model {model:?} returns {r} dimensions"))),
            (Some(d), _) => d,
            (None, Some(r)) => r,
            (None, None) => return Err(err(format!("the embedding model {model:?} is not registered in this process: say DIMENSION n, or register the model first"))),
        };
        if registered.is_none() && !spec.asynchronous {
            return Err(err(format!("the embedding model {model:?} is not registered in this process, so rows could not be embedded in their transaction; register it first or add ASYNC")));
        }
        (VectorSource::Model { asynchronous: spec.asynchronous }, dim)
    } else {
        (VectorSource::None, 0)
    };
    if vectors != VectorSource::None && (dim == 0 || dim as usize > crate::db::MAX_DIM) {
        return Err(err(format!("a vector dimension of {dim}; it must be between 1 and {}", crate::db::MAX_DIM)));
    }
    let mut filters = Vec::new();
    for c in &spec.filters {
        let i = col(c, "a FILTER column")?;
        if !matches!(ty(i), Type::Int | Type::Bool | Type::Text) {
            return Err(err(format!("{}.{c} is {}; FILTER columns are INTEGER, BOOLEAN or TEXT (a condition on any other column still applies before the top k, by reading the table)", table.name, ty(i).name())));
        }
        if filters.contains(&i) {
            return Err(err(format!("FILTER column {c} given twice")));
        }
        filters.push(i);
    }
    let tenant = spec.tenant.as_deref().map(|c| col(c, "the tenant column")).transpose()?;
    if let Some(t) = tenant {
        if !matches!(ty(t), Type::Text | Type::Int) {
            return Err(err(format!("the tenant column must be TEXT or INTEGER, {} is {}", table.columns[t as usize].name, ty(t).name())));
        }
    }
    let acl = spec.acl.as_deref().map(|c| col(c, "the ACL column")).transpose()?;
    if let Some(a) = acl {
        if !matches!(ty(a), Type::Text | Type::Json) {
            return Err(err(format!("the ACL column must be JSON (an array of group names) or TEXT (one group), {} is {}", table.columns[a as usize].name, ty(a).name())));
        }
    }
    let analyzer = spec.analyzer.clone().unwrap_or_else(|| st.base().schema.analyzer.clone());
    crate::Analyzer::by_name(&analyzer)?;
    let def = RetrievalDef { id: ov.catalog.take_id(), name: name.to_string(), table: table.id, text, chunking, vectors, dim, model: spec.model.clone(), filters, tenant, acl, analyzer };
    def.schema(&table)?;
    Ok(def)
}

/// Drop the index with every generation it has.
pub fn drop_retrieval(ov: &mut Overlay, name: &str, if_exists: bool) -> Result<Rows> {
    let defs = ov.catalog.definitions(name);
    if defs.is_empty() {
        return if if_exists { Ok(Rows::ok()) } else { Err(err(format!("no such retrieval index: {name}"))) };
    }
    for def in defs {
        ov.drop_retrieval(&def);
    }
    Ok(Rows::ok())
}

/// The committed retrieval index of this name: the generation that answers its queries, or,
/// for `name#n`, its generation n.
pub fn retrieval_named(st: &State, name: &str) -> Result<Arc<RetrievalDef>> {
    let catalog = &st.tables.catalog;
    let found = match name.rsplit_once('#') {
        Some((index, n)) => n.parse().ok().and_then(|n| catalog.generation(index, n)),
        None => catalog.serving(name),
    };
    found.cloned().ok_or_else(|| err(format!("no such retrieval index: {name}")))
}

/// `ALTER RETRIEVAL INDEX index REBUILD ...`: a new generation of the index with the settings
/// given; what is not given stays as in the generation that answers. The generation starts
/// empty, receives every write from its commit on, and is filled from the table in the
/// background; the index's queries are answered as before until `SWITCH`.
pub fn rebuild_retrieval(db: &Database, st: &State, ov: &mut Overlay, index: &str, spec: &RetrievalSpec) -> Result<Rows> {
    let cur = ov.catalog.serving(index).cloned().ok_or_else(|| err(format!("no such retrieval index: {index}")))?;
    if let Some(other) = ov.catalog.definitions(index).iter().find(|d| d.id != cur.id) {
        let n = ov.catalog.place(other.id).map_or(0, |(_, g, _)| g.number);
        return Err(err(format!(
            "retrieval index {index} has a generation {n} besides the one that answers, and keeps two at most: switch to it (ALTER RETRIEVAL INDEX {index} SWITCH) or drop it (ALTER RETRIEVAL INDEX {index} DROP GENERATION {n}) first"
        )));
    }
    let table = ov.catalog.by_id(cur.table).cloned().ok_or_else(|| err(format!("retrieval index {index}: its table is gone")))?;
    let column = |c: u32| table.columns[c as usize].name.clone();
    let mut full = spec.clone();
    full.table = table.name.clone();
    if full.columns.is_empty() {
        full.columns = cur.text.iter().map(|&c| column(c)).collect();
    }
    if full.chunk.is_none() {
        full.chunk = match cur.chunking {
            Chunking::Whole => None,
            Chunking::Chars { size, overlap } => Some((size, overlap)),
        };
    }
    if full.vector.is_none() && !full.embed {
        match cur.vectors {
            VectorSource::None => {}
            VectorSource::Column(c) => {
                full.vector = Some(column(c));
                full.model = cur.model.clone();
            }
            VectorSource::Model { asynchronous } => {
                full.embed = true;
                full.model = cur.model.clone();
                full.dimension = Some(cur.dim);
                full.asynchronous = asynchronous;
            }
        }
    }
    if full.filters.is_empty() {
        full.filters = cur.filters.iter().map(|&c| column(c)).collect();
    }
    if full.tenant.is_none() {
        full.tenant = cur.tenant.map(column);
    }
    if full.acl.is_none() {
        full.acl = cur.acl.map(column);
    }
    if full.analyzer.is_none() {
        full.analyzer = Some(cur.analyzer.clone());
    }
    let number = ov.catalog.generations.get(index).map_or(2, |g| g.next);
    let def = define_retrieval(db, st, ov, &full, &format!("{index}#{number}"))?;
    ov.generation(TableOp::CreateGeneration { index: index.to_string(), number, def });
    Ok(Rows::ok())
}

/// `SWITCH [FORCE]` (to the newer generation, once it is complete) and `ROLLBACK` (to the one
/// before): one commit that changes which generation answers the index's queries. Both
/// generations hold every write, so nothing is lost either way.
pub fn switch_generation(st: &State, ov: &mut Overlay, index: &str, back: bool, force: bool) -> Result<Rows> {
    let cur = ov.catalog.serving(index).cloned().ok_or_else(|| err(format!("no such retrieval index: {index}")))?;
    let place = |id: u32| ov.catalog.place(id).map(|(_, g, _)| g);
    let cur_n = place(cur.id).map_or(1, |g| g.number);
    let other = ov.catalog.definitions(index).into_iter().find(|d| d.id != cur.id).and_then(|d| place(d.id));
    let target = match (other, back) {
        (Some(g), false) if g.number > cur_n => g,
        (Some(g), true) if g.number < cur_n => g,
        (_, false) => return Err(err(format!("retrieval index {index} has no newer generation to switch to; start one with ALTER RETRIEVAL INDEX {index} REBUILD ..."))),
        (_, true) => return Err(err(format!("retrieval index {index} cannot go back: no generation before generation {cur_n} is kept. Nothing was changed"))),
    };
    if !back {
        let n = target.number;
        if target.fill != Fill::Done {
            return Err(err(format!("generation {n} of {index} is still being filled from the table ({} rows so far); retrieval_indexes() shows its progress", target.rows)));
        }
        let sp = st.space(target.id).map_err(|_| err(format!("generation {n} of {index} was started by this transaction; it can be switched to once it is built")))?;
        let (without, failed) = sp.unembedded();
        if without > failed {
            return Err(err(format!(
                "generation {n} of {index} still waits for {} embeddings (a switch embeds what is left itself only when it is little, and when the model is registered here and answers); retrieval_indexes() shows its progress",
                without - failed
            )));
        }
        if failed > 0 && !force {
            return Err(err(format!(
                "generation {n} of {index} has {failed} chunks whose embedding failed (they would be found by their text only): REFRESH RETRIEVAL INDEX {index} tries them again, ALTER RETRIEVAL INDEX {index} SWITCH FORCE switches as it is"
            )));
        }
    }
    ov.generation(TableOp::SwitchGeneration { index: index.to_string(), id: target.id });
    Ok(Rows::ok())
}

/// `DROP GENERATION n`: any generation but the one that answers.
pub fn drop_generation(ov: &mut Overlay, index: &str, number: u32) -> Result<Rows> {
    let cur = ov.catalog.serving(index).cloned().ok_or_else(|| err(format!("no such retrieval index: {index}")))?;
    let def = ov.catalog.generation(index, number).cloned().ok_or_else(|| err(format!("retrieval index {index} has no generation {number}")))?;
    if def.id == cur.id {
        return Err(err(format!("generation {number} answers the queries of {index}: switch away from it first (ALTER RETRIEVAL INDEX {index} SWITCH or ROLLBACK), or drop the index")));
    }
    ov.generation(TableOp::DropGeneration { index: index.to_string(), id: def.id });
    Ok(Rows::ok())
}

/// The tables of the database as rows: name, row count, columns, primary key and indexes.
pub fn tables(cx: &Ctx) -> Rows {
    let mut rows = Vec::new();
    for def in cx.view.catalog().tables.values() {
        let columns: Vec<serde_json::Value> = def.columns.iter().map(|c| serde_json::json!({ "name": c.name, "type": c.ty.name(), "not_null": c.not_null || def.pk.iter().any(|&p| def.columns[p as usize].name == c.name) })).collect();
        let pk: Vec<&str> = def.pk.iter().map(|&p| def.columns[p as usize].name.as_str()).collect();
        let indexes: Vec<serde_json::Value> =
            def.indexes.iter().map(|ix| serde_json::json!({ "name": ix.name, "unique": ix.unique, "columns": ix.columns.iter().map(|&c| def.columns[c as usize].name.as_str()).collect::<Vec<_>>() })).collect();
        let catalog = cx.view.catalog();
        let retrieval: Vec<String> = catalog.index_names().into_iter().filter(|n| catalog.serving(n).is_some_and(|r| r.table == def.id)).collect();
        rows.push(vec![Value::Text(def.name.clone()), Value::Int(cx.view.rows(def.id) as i64), Value::Json(columns.into()), Value::Json(pk.into()), Value::Json(indexes.into()), Value::Json(retrieval.into())]);
    }
    rows_of(["name", "rows", "columns", "primary_key", "indexes", "retrieval_indexes"].iter().map(|c| c.to_string()).collect(), rows)
}
