//! Binding and execution of queries and of the statements that change tables.
//!
//! A query is first bound (`Binder`): every name is resolved to a position, every subquery
//! becomes a plan that knows which enclosing columns it reads, and every WHERE condition is
//! split into conjuncts that know which FROM items they touch. A view, a WITH query or a
//! subquery in FROM that only picks and filters is not run by itself: its tables and its
//! conditions become those of the block around it, so an index serves a condition written
//! outside it. Execution (`Ctx`) then joins the FROM items in the order written, applying each
//! conjunct as soon as its items are there: a condition on one table goes into that table's
//! scan (through the primary key or an index when its shape allows), an equality between two
//! tables becomes an index lookup or a hash join.
//!
//! A block whose FROM starts with `retrieve(...)` ranks before it joins: its WHERE conditions
//! and inner joins decide which chunks are eligible *before* the top k is taken (attribute
//! conditions as a column filter, joins and `IN (subquery)` on `doc_id` as a set of
//! documents), so the block returns k rows whenever k eligible chunks exist. A condition
//! that cannot be applied before the top k is an error, not a silent filter afterwards.

use std::any::Any;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ops::Bound;
use std::rc::Rc;
use std::sync::{Arc, Mutex, Weak};

mod join;
mod keys;
mod order;
mod settle;

use super::eval::{agg_by_name, arith, call, cast, compare, compare_loose, err, escape_char, from_truth, func_by_name, glob, is_aggregate_name, is_func, like, negate, plain_text, truth, AggKind, Case, Func};
use super::json;
use super::parse::{self, Body, Expr, Item, Join, LikeKind, OnFail, Op, OrderItem, Query, RetrievalSpec, Select, SetOp, Source, WindowSpec};
use super::schema;
use super::user::{self, Acc, Collation, UserAgg};
use super::window::{self, WinFunc};
use super::{Given, Rows, ScalarFn};
use keys::{KeyRef, Keys};
use crate::bitmap::Bitmap;
use crate::db::Core as Database;
use crate::error::Result;
use crate::filter::{CmpOp, Filter, TENANT};
use crate::model::{AttrType, AttrValue, Channel, Fusion, Plan as SearchPlan, Query as Search};
use crate::retrieval;
use crate::state::{Space, State};
use crate::table::{rowid_key, Chunking, ColumnDef, Fill, IndexDef, Overlay, RetrievalDef, TableDef, TableOp, VectorSource, View, EXPR};
use crate::value::{encode_key_as, key_int, key_prefix_len, key_value_at, number_in, HKey, Type, Value, K_END, K_NOT_NULL, K_NULL};

pub type Row = Vec<Value>;

static NULL: Value = Value::Null;

/// The rows a bound expression can read: the current block's row and the rows of the blocks
/// around it.
#[derive(Clone, Copy)]
pub struct Env<'e> {
    pub row: &'e [Value],
    pub up: Option<&'e Env<'e>>,
}

impl Env<'_> {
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
    /// The value bound to a parameter, where the plan is kept for other values
    /// (`Ctx::keeps`).
    Param(usize, As),
    /// Column `1` of the row `0` blocks up.
    Col(usize, usize),
    /// The result of the block's window function `0` (while it is bound; then a column
    /// behind the others).
    Win(usize),
    Neg(Box<B>),
    Not(Box<B>),
    Bin(Op, Box<B>, Box<B>),
    /// A comparison with a value that may be of any type (`compare_loose`).
    Loose(Op, Box<B>, Box<B>),
    IsNull(Box<B>, bool),
    /// `a IS b`: equal, or both NULL. Negated; loose.
    Is(Box<B>, Box<B>, bool, bool),
    /// A text without regard to the case of A to Z.
    Fold(Box<B>),
    /// The value standing for those a collation (RTRIM, a program's) finds equal to this one
    /// (`user::key`): what equality and hashing go by.
    Key(Box<B>, Collation),
    /// `a op b` with `op` one of < <= > >= under a program's collation (by its number);
    /// loose.
    Collated(Op, Box<B>, Box<B>, u32, bool),
    /// The value as a comparison converts it (by an affinity).
    Conv(Box<B>, Conv),
    /// Negated; loose.
    InList(Box<B>, Vec<B>, bool, bool),
    /// The values (several for a row), the query, negated, and for each value the collation it
    /// is compared by (the value is `collated` by it already) and how the values of the query's
    /// column are converted to be compared with it.
    InSub(Vec<B>, Arc<Plan>, bool, Vec<(Collation, Option<Conv>)>),
    Like(Box<LikeOf>),
    /// The operand (whether it is compared loosely, and how it is converted to be compared
    /// with each branch's value), the branches, the rest.
    Case(Option<(Box<B>, bool, Box<[Option<Conv>]>)>, Vec<(B, B)>, Option<Box<B>>),
    Cast(Box<B>, Type),
    Func(Func, Vec<B>),
    /// A function the program registered.
    User(UserFn, Vec<B>),
    Exists(Arc<Plan>),
    /// Column `1` of the first row of a query.
    Scalar(Arc<Plan>, usize),
    /// `RAISE(...)` in a trigger.
    Raise(OnFail, Option<Box<B>>),
}

/// What becomes of a parameter's value before it is compared: what the binder does at once
/// to a literal (`B::beside`, `B::folded`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct As {
    /// A text that is a number is that number (1); a number is its text (2).
    to: u8,
    fold: bool,
}

impl As {
    const ALL: usize = 6;

    fn at(self) -> usize {
        self.to as usize * 2 + self.fold as usize
    }

    /// Whether it makes another value of this one.
    fn changes(self, v: &Value) -> bool {
        match v {
            Value::Text(_) => self.fold || self.to == 1,
            Value::Int(_) | Value::Float(_) | Value::Bool(_) => self.to == 2,
            _ => false,
        }
    }

    fn apply(self, v: &Value) -> Value {
        let v = match self.to {
            1 => Conv::Number.apply(v.clone()),
            2 => Conv::Text.apply(v.clone()),
            _ => v.clone(),
        };
        if self.fold {
            v.fold()
        } else {
            v
        }
    }
}

#[derive(Clone)]
pub struct LikeOf {
    text: B,
    pattern: B,
    escape: Option<B>,
    negated: bool,
    kind: LikeKind,
}

/// A function a program gave, under its name. (A plan that is kept does not keep the function:
/// what a program takes back is gone at once.)
#[derive(Clone)]
pub struct UserFn(Arc<str>, Weak<dyn Fn(&[Value]) -> Result<Value> + Send + Sync>);

impl B {
    /// The expressions this one is made of (queries inside it are not entered).
    pub fn each(&self, f: &mut dyn FnMut(&B)) {
        match self {
            B::Lit(_) | B::Param(..) | B::Col(..) | B::Win(_) | B::Exists(_) | B::Scalar(..) => {}
            B::Neg(x) | B::Not(x) | B::IsNull(x, _) | B::Fold(x) | B::Key(x, _) | B::Conv(x, _) | B::Cast(x, _) => f(x),
            B::Bin(_, a, b) | B::Loose(_, a, b) | B::Is(a, b, _, _) | B::Collated(_, a, b, ..) => {
                f(a);
                f(b);
            }
            B::InList(x, list, _, _) => {
                f(x);
                list.iter().for_each(f);
            }
            B::InSub(xs, ..) | B::Func(_, xs) | B::User(_, xs) => xs.iter().for_each(f),
            B::Like(l) => {
                f(&l.text);
                f(&l.pattern);
                l.escape.iter().for_each(f);
            }
            B::Raise(_, m) => m.iter().for_each(|m| f(m)),
            B::Case(op, whens, otherwise) => {
                op.iter().for_each(|(o, ..)| f(o));
                whens.iter().for_each(|(w, t)| {
                    f(w);
                    f(t);
                });
                otherwise.iter().for_each(|o| f(o));
            }
        }
    }

    fn each_mut(&mut self, f: &mut dyn FnMut(&mut B)) {
        match self {
            B::Lit(_) | B::Param(..) | B::Col(..) | B::Win(_) | B::Exists(_) | B::Scalar(..) => {}
            B::Neg(x) | B::Not(x) | B::IsNull(x, _) | B::Fold(x) | B::Key(x, _) | B::Conv(x, _) | B::Cast(x, _) => f(x),
            B::Bin(_, a, b) | B::Loose(_, a, b) | B::Is(a, b, _, _) | B::Collated(_, a, b, ..) => {
                f(a);
                f(b);
            }
            B::InList(x, list, _, _) => {
                f(x);
                list.iter_mut().for_each(f);
            }
            B::InSub(xs, ..) | B::Func(_, xs) | B::User(_, xs) => xs.iter_mut().for_each(f),
            B::Like(l) => {
                f(&mut l.text);
                f(&mut l.pattern);
                l.escape.iter_mut().for_each(f);
            }
            B::Raise(_, m) => m.iter_mut().for_each(|m| f(m)),
            B::Case(op, whens, otherwise) => {
                op.iter_mut().for_each(|(o, ..)| f(o));
                whens.iter_mut().for_each(|(w, t)| {
                    f(w);
                    f(t);
                });
                otherwise.iter_mut().for_each(|o| f(o));
            }
        }
    }

    /// Put another expression in the place of each one `f` returns one for.
    fn replace(&mut self, f: &dyn Fn(&B) -> Option<B>) {
        match f(self) {
            Some(b) => *self = b,
            None => self.each_mut(&mut |b| b.replace(f)),
        }
    }

    /// Whether the two are written the same, so that their values are the same.
    pub fn same(&self, other: &B) -> bool {
        self.same_at(other, 0)
    }

    /// The same where `other` reads a row in which this one's columns start at `off`.
    pub fn same_at(&self, other: &B, off: usize) -> bool {
        let all = |a: &[B], b: &[B]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same_at(b, off));
        match (self, other) {
            (B::Lit(a), B::Lit(b)) => a == b,
            (B::Param(a, x), B::Param(b, y)) => a == b && x == y,
            (B::Col(a, i), B::Col(b, j)) => a == b && i + off == *j,
            (B::Win(a), B::Win(b)) => a == b,
            (B::Neg(a), B::Neg(b)) | (B::Not(a), B::Not(b)) | (B::Fold(a), B::Fold(b)) => a.same_at(b, off),
            (B::Conv(a, x), B::Conv(b, y)) => x == y && a.same_at(b, off),
            (B::Bin(o, a, b), B::Bin(p, c, d)) | (B::Loose(o, a, b), B::Loose(p, c, d)) => o == p && a.same_at(c, off) && b.same_at(d, off),
            (B::Is(a, b, n, l), B::Is(c, d, m, k)) => n == m && l == k && a.same_at(c, off) && b.same_at(d, off),
            (B::IsNull(a, n), B::IsNull(b, m)) => n == m && a.same_at(b, off),
            (B::InList(x, a, n, l), B::InList(y, b, m, k)) => n == m && l == k && x.same_at(y, off) && all(a, b),
            (B::Cast(a, t), B::Cast(b, u)) => t == u && a.same_at(b, off),
            (B::Func(f, a), B::Func(g, b)) => f == g && !f.varies() && all(a, b),
            (B::Like(a), B::Like(b)) => {
                let escape = match (&a.escape, &b.escape) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.same_at(b, off),
                    _ => false,
                };
                a.negated == b.negated && a.kind == b.kind && escape && a.text.same_at(&b.text, off) && a.pattern.same_at(&b.pattern, off)
            }
            (B::Case(x, a, c), B::Case(y, b, d)) => {
                let operand = match (x, y) {
                    (None, None) => true,
                    (Some((x, l, p)), Some((y, k, q))) => l == k && p == q && x.same_at(y, off),
                    _ => false,
                };
                let rest = match (c, d) {
                    (None, None) => true,
                    (Some(c), Some(d)) => c.same_at(d, off),
                    _ => false,
                };
                operand && rest && a.len() == b.len() && a.iter().zip(b).all(|((w, t), (v, u))| w.same_at(v, off) && t.same_at(u, off))
            }
            _ => false,
        }
    }

    /// Whether it asks what statements before it did (`changes()` and its like).
    pub fn remembers(&self) -> bool {
        let mut found = matches!(self, B::Func(Func::Changes | Func::TotalChanges | Func::LastRowid, _));
        self.each(&mut |x| found |= x.remembers());
        found
    }

    /// The expression with its values converted as a comparison converts them: a literal at
    /// once, a parameter where its value is taken (`As`), anything else as it is computed
    /// (`B::Conv`). Nothing is done where `t` says that there is nothing to convert.
    fn converted(self, how: Conv, t: Trait) -> B {
        if t.holds(how) || self.never(how) {
            return self;
        }
        match self {
            B::Lit(v) => B::Lit(how.apply(v)),
            B::Param(n, a) => B::Param(n, As { to: if how == Conv::Number { 1 } else { 2 }, ..a }),
            B::Conv(x, c) if c == how => B::Conv(x, c),
            b => B::Conv(Box::new(b), how),
        }
    }

    /// Whether the expression never has a value that `how` converts: arithmetic and
    /// conditions have no texts, `||` no numbers.
    fn never(&self, how: Conv) -> bool {
        match self {
            B::Lit(v) => how.keeps(v),
            B::Bin(Op::Concat, ..) => how == Conv::Text,
            B::Bin(..) | B::Loose(..) | B::Neg(_) | B::Not(_) | B::IsNull(..) | B::Is(..) | B::InList(..) | B::InSub(..) | B::Like(_) | B::Exists(_) => how == Conv::Number,
            _ => false,
        }
    }

    /// Whether a function in it may return another value every time.
    pub fn varies(&self) -> bool {
        let mut found = matches!(self, B::Func(f, _) if f.varies()) || matches!(self, B::User(..));
        self.each(&mut |b| found |= b.varies());
        found
    }

    /// The expression as a block `up` levels further inside reads it.
    fn lifted(&self, up: usize) -> B {
        if up == 0 {
            return self.clone();
        }
        let mut b = self.clone();
        fn lift(b: &mut B, up: usize) {
            if let B::Col(level, _) = b {
                *level += up;
            }
            b.each_mut(&mut |b| lift(b, up));
        }
        lift(&mut b, up);
        b
    }

    fn folded(self) -> B {
        match self {
            B::Lit(v) => B::Lit(v.fold()),
            B::Param(n, a) => B::Param(n, As { fold: true, ..a }),
            B::Fold(_) => self,
            b => B::Fold(Box::new(b)),
        }
    }

    /// The expression as a collation compares it for equality: `folded` for NOCASE.
    fn collated(self, c: Collation) -> B {
        match (c, self) {
            (Collation::Binary, b) => b,
            (Collation::NoCase, b) => b.folded(),
            // (a program's collation knows a text by what the statement met first, so a kept
            // plan keeps its literals as they are)
            (Collation::RTrim, B::Lit(v)) => B::Lit(user::key(c, v)),
            (c, b) => B::Key(Box::new(b), c),
        }
    }
}

/// The affinity of an expression (SQLite's): what a comparison makes of the value on its other
/// side. A column has the affinity of its type, as does a CAST; any other expression has
/// none (`None`), which is less than a column without a type's (`Blob`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Aff {
    #[default]
    None,
    Blob,
    Text,
    /// INTEGER, REAL and NUMERIC: they compare alike.
    Numeric,
}

impl Aff {
    /// The affinity SQLite gives a declared type: by the words it contains.
    fn of_name(name: &str) -> Aff {
        let name = name.to_ascii_lowercase();
        let has = |w: &str| name.contains(w);
        if has("int") {
            Aff::Numeric
        } else if has("char") || has("clob") || has("text") {
            Aff::Text
        } else if has("blob") || name.trim().is_empty() {
            Aff::Blob
        } else {
            Aff::Numeric
        }
    }

    /// The affinity of a comparison between expressions of these affinities: of two columns
    /// a numeric one's if one is (else none), of a column and another expression the column's.
    fn of_comparison(a: Aff, b: Aff) -> Aff {
        if a > Aff::None && b > Aff::None {
            if a == Aff::Numeric || b == Aff::Numeric {
                Aff::Numeric
            } else {
                Aff::Blob
            }
        } else {
            a.max(b)
        }
    }
}

/// What is known of an expression's value before it is computed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Trait {
    /// Its collation: a column's own (false), or one given by COLLATE (true).
    coll: Option<(bool, Collation)>,
    /// It may be of any type.
    any: bool,
    /// The type of the column it is.
    ty: Option<Type>,
    aff: Aff,
    /// Every value it has is of its affinity's kind (a number for NUMERIC, a text for TEXT)
    /// or NULL: a comparison has nothing to convert on its side.
    pure: bool,
}

impl Trait {
    /// What a comparison with `right` goes by: a collation given by COLLATE before a column's
    /// own, and of two such the left one.
    fn with(self, right: Trait) -> Trait {
        let given = |t: Trait| t.coll.filter(|c| c.0);
        Trait { coll: given(self).or(given(right)).or(self.coll).or(right.coll), any: self.any || right.any, ..Trait::default() }
    }

    pub fn nocase(self) -> bool {
        matches!(self.coll, Some((_, Collation::NoCase)))
    }

    pub fn collation(self) -> Collation {
        self.coll.map_or(Collation::Binary, |(_, c)| c)
    }

    /// The same for a column made from the expression.
    fn column(self) -> Trait {
        Trait { coll: self.coll.map(|(_, c)| (false, c)), ..self }
    }

    /// The same for a column of a query read in FROM: like a table's column it has a
    /// collation of its own, BINARY where the expression has none, so in `x = y` it is the
    /// left column's that counts, as in SQLite.
    fn read(self) -> Trait {
        Trait { coll: Some((false, self.collation())), ..self }
    }

    /// Whether its values need no conversion of this kind.
    fn holds(self, how: Conv) -> bool {
        self.pure && self.aff == if how == Conv::Number { Aff::Numeric } else { Aff::Text }
    }

    /// What is known of a value of a type: a column's (with the type as it was declared) or
    /// a CAST's.
    fn of_type(ty: Type, declared: Option<&str>) -> Trait {
        let (aff, pure) = match ty {
            Type::Int | Type::Real | Type::Numeric | Type::Bool => (Aff::Numeric, true),
            Type::Text => (Aff::Text, true),
            Type::Blob | Type::Vector(_) | Type::Json => (Aff::Blob, false),
            // (a column of a type that has no rules here holds what it is given, of any type)
            Type::Any => (declared.filter(|d| !d.eq_ignore_ascii_case("any")).map_or(Aff::Blob, Aff::of_name), false),
        };
        Trait { any: ty == Type::Any, ty: Some(ty), aff, pure, ..Trait::default() }
    }
}

/// What a comparison converts a value to (`B::Conv`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conv {
    /// A text that is a number all of it becomes that number.
    Number,
    /// A number becomes its text.
    Text,
}

impl Conv {
    pub fn apply(self, v: Value) -> Value {
        match (self, v) {
            (Conv::Number, Value::Text(t)) => number_in(&t).unwrap_or(Value::Text(t)),
            (Conv::Text, v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => Value::Text(super::plain_text(&v)),
            (_, v) => v,
        }
    }

    /// Whether it leaves the value as it is.
    fn keeps(self, v: &Value) -> bool {
        match self {
            Conv::Number => !matches!(v, Value::Text(_)),
            Conv::Text => !matches!(v, Value::Int(_) | Value::Float(_) | Value::Bool(_)),
        }
    }
}

/// The two sides of a comparison, converted as its affinity says: with a numeric one a text
/// that is a number becomes that number, with TEXT a number becomes its text.
fn convert_pair(l: B, lt: Trait, r: B, rt: Trait) -> (B, B) {
    match Aff::of_comparison(lt.aff, rt.aff) {
        Aff::Numeric => (l.converted(Conv::Number, lt), r.converted(Conv::Number, rt)),
        Aff::Text => (l.converted(Conv::Text, lt), r.converted(Conv::Text, rt)),
        _ => (l, r),
    }
}

/// A comparison of two bound expressions with what is known of them.
fn comparison(op: Op, l: B, lt: Trait, r: B, rt: Trait) -> B {
    let t = lt.with(rt);
    let (l, r) = convert_pair(l, lt, r, rt);
    let (l, r) = match t.collation() {
        Collation::User(slot) if op != Op::Eq && op != Op::Ne => return B::Collated(op, Box::new(l), Box::new(r), slot, t.any),
        c => (l.collated(c), r.collated(c)),
    };
    if t.any {
        B::Loose(op, Box::new(l), Box::new(r))
    } else {
        B::Bin(op, Box::new(l), Box::new(r))
    }
}

/// A bound query.
pub struct Plan {
    id: usize,
    /// Columns of enclosing blocks the query reads: (blocks above the one it is evaluated
    /// in, column). Empty for a query that runs once.
    outer: Vec<(usize, usize)>,
    /// It reads the rows of a recursive query's last step, which are others every time.
    steps: bool,
    pub names: Vec<String>,
    /// What is known of its columns where it gives a value (a subquery, IN): of several
    /// queries, the affinity of the last one's.
    traits: Vec<Trait>,
    /// The same where it is read in FROM: of several queries, the affinity of the first one
    /// that has one, given up where another may give a value of another kind (as in SQLite).
    columns: Vec<Trait>,
    body: PBody,
    /// For a set operation or VALUES; a SELECT orders itself.
    order: Vec<POrder>,
    limit: Option<B>,
    offset: Option<B>,
}

impl Plan {
    /// The rows of a query that is VALUES and nothing more.
    pub fn values(&self) -> Option<&[Vec<B>]> {
        match &self.body {
            PBody::Values(rows) if self.order.is_empty() && self.limit.is_none() && self.offset.is_none() => Some(rows),
            _ => None,
        }
    }

    /// How each of its columns is declared where it is a table's column, of several queries
    /// the first (as SQLite has it).
    pub fn declared(&self) -> Vec<Option<String>> {
        let mut body = &self.body;
        while let PBody::Set(_, _, first, _, _) = body {
            body = first;
        }
        let PBody::Select(s) = body else { return vec![None; self.names.len()] };
        let of_source = |c: usize| {
            let src = s.sources.iter().find(|src| (src.off..src.off + src.width).contains(&c))?;
            let c = c - src.off;
            let of_table = |t: &TableDef, c: usize| match t.columns.get(c) {
                Some(c) => Some(schema::type_text(c)).filter(|t| !t.is_empty()),
                // (the hidden number of a row)
                None => Some("INTEGER".to_string()),
            };
            match &src.kind {
                PKind::Table(t) => of_table(t, c),
                PKind::Sub(p) => p.declared().get(c).cloned().flatten(),
                PKind::Retrieve => match s.retrieve.as_ref()?.index.as_ref() {
                    Some((_, t)) if c >= R_ATTR => of_table(t, c - R_ATTR),
                    _ => None,
                },
                PKind::Step(_) | PKind::Func(..) => None,
            }
        };
        let of = |b: &B| match (b, &s.group) {
            (B::Col(0, c), None) => of_source(*c),
            (B::Col(0, c), Some(g)) => match g.keys.get(*c)? {
                B::Col(0, c) => of_source(*c),
                _ => None,
            },
            _ => None,
        };
        s.items.iter().take(self.names.len()).map(of).collect()
    }

    /// The types of its columns, where they are known.
    pub fn types(&self) -> impl Iterator<Item = Option<Type>> + '_ {
        self.traits.iter().map(|t| t.ty)
    }

    /// Whether the query gives the same rows wherever in the statement it is asked.
    fn once(&self) -> bool {
        self.outer.is_empty() && !self.steps
    }
}

enum PBody {
    Select(Box<PSelect>),
    /// The collation each column is compared by (empty: BINARY all).
    Set(SetOp, bool, Box<PBody>, Box<PBody>, Vec<Collation>),
    Values(Vec<Vec<B>>),
    Recursive(Box<PRecursive>),
}

/// `WITH RECURSIVE`: the first rows, then again and again the queries that read the rows of
/// the step before (under `id`), until they return none.
struct PRecursive {
    id: usize,
    first: Vec<PBody>,
    step: Vec<PBody>,
    /// UNION: a row that was there before is not a new one.
    distinct: bool,
    fold: Vec<Collation>,
}

/// `column op value` with the value free of the column's own FROM item: usable as a key.
#[derive(Clone)]
struct KeyCmp {
    /// The FROM item, and its column (or the expression of one of its indexes: `EXPR`).
    at: (usize, u32),
    /// Compared without regard to case.
    fold: bool,
    op: Op,
    val: B,
    mask: u64,
    /// `column IS value`: NULL is looked up like any value.
    nulls: bool,
}

/// `column IN (values)`.
struct KeyIn {
    at: (usize, u32),
    fold: bool,
    vals: Vec<B>,
    /// The FROM items the values read.
    mask: u64,
}

/// One conjunct of a WHERE or ON condition.
struct Conj {
    e: B,
    /// FROM items of this block the conjunct reads.
    mask: u64,
    /// The last RIGHT or FULL JOIN the conjunct comes after: before it, rows it drops would
    /// still count as partners (or be missing as such).
    wait: u64,
    /// The FROM item behind which it stands: the one whose ON it was written in, the last
    /// one for WHERE.
    home: usize,
    keys: Vec<KeyCmp>,
    inlist: Vec<KeyIn>,
    /// For `a = b`: the FROM items each side reads.
    sides: Option<(u64, u64)>,
    /// Columns of the first FROM item the conjunct reads (for a retrieval's pushdown).
    first: Vec<usize>,
}

impl Conj {
    /// The two sides of an equality.
    fn equality(&self) -> Option<(&B, &B, u64, u64)> {
        match (&self.e, self.sides) {
            (B::Bin(Op::Eq, l, r) | B::Loose(Op::Eq, l, r), Some((ml, mr))) => Some((l, r, ml, mr)),
            _ => None,
        }
    }
}

enum PKind {
    Table(Arc<TableDef>),
    Sub(Arc<Plan>),
    Retrieve,
    /// The rows of the recursive query's last step.
    Step(usize),
    /// A function that returns rows; its arguments may read the items before it.
    Func(TableFunc, Vec<B>),
}

/// The functions that stand in FROM.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TableFunc {
    JsonEach,
    JsonTree,
    Series,
    /// `sqlite_master`: what is in the database; `sqlite_temp_master` (true): what is
    /// temporary.
    Master(bool),
    /// `sqlite_sequence`
    Sequence,
    /// `pragma_table_info(...)` and its like.
    Pragma(schema::Pragma),
}

impl TableFunc {
    fn by_name(name: &str, nargs: usize) -> Result<(TableFunc, Vec<&'static str>)> {
        let (f, columns, most) = match name {
            "json_each" => (TableFunc::JsonEach, json::COLUMNS.to_vec(), 2),
            "json_tree" => (TableFunc::JsonTree, json::COLUMNS.to_vec(), 2),
            "generate_series" => (TableFunc::Series, vec!["value"], 3),
            _ => {
                let Some(p) = name.strip_prefix("pragma_").and_then(schema::Pragma::by_name) else {
                    return Err(err(format!("{name}(...) does not return rows; json_each(), json_tree(), generate_series() and pragma_table_info() do")));
                };
                if nargs > 1 {
                    return Err(err(format!("{name}() takes one argument, got {nargs}")));
                }
                return Ok((TableFunc::Pragma(p), p.columns().to_vec()));
            }
        };
        if nargs == 0 || nargs > most {
            return Err(err(format!("{name}() takes 1 to {most} arguments, got {nargs}")));
        }
        Ok((f, columns))
    }

    /// The names that can be read like a table and are none.
    fn table(name: &str) -> Option<(TableFunc, Vec<&'static str>)> {
        match name.to_ascii_lowercase().as_str() {
            "sqlite_master" | "sqlite_schema" => Some((TableFunc::Master(false), schema::MASTER.to_vec())),
            "sqlite_temp_master" | "sqlite_temp_schema" => Some((TableFunc::Master(true), schema::MASTER.to_vec())),
            "sqlite_sequence" => Some((TableFunc::Sequence, vec!["name", "seq"])),
            other => other.strip_prefix("pragma_").and_then(schema::Pragma::by_name).map(|p| (TableFunc::Pragma(p), p.columns().to_vec())),
        }
    }

    /// Whether the values of a column are of any type.
    fn any(self, column: usize) -> bool {
        match self {
            TableFunc::Series => false,
            TableFunc::JsonEach | TableFunc::JsonTree => [0, 1, 3].contains(&column),
            _ => true,
        }
    }

    fn run(self, cx: &Ctx, args: &[Value], f: &mut dyn FnMut(Row) -> Result<bool>) -> Result<()> {
        let rows = match self {
            TableFunc::Master(temp) => Some(schema::master(cx, temp)?),
            TableFunc::Sequence => Some(schema::sequence(cx)?),
            TableFunc::Pragma(p) => Some(p.rows(cx, args.first())?),
            _ => None,
        };
        if let Some(rows) = rows {
            for row in rows {
                if !f(row)? {
                    break;
                }
            }
            return Ok(());
        }
        if args[0].is_null() {
            return Ok(());
        }
        if self != TableFunc::Series {
            for row in json::table(&args[0], args.get(1), self == TableFunc::JsonTree)? {
                if !f(row)? {
                    break;
                }
            }
            return Ok(());
        }
        let mut ints = [0, 4_294_967_295, 1];
        for (slot, v) in ints.iter_mut().zip(args) {
            *slot = match &*v.as_number() {
                Value::Int(i) => *i,
                Value::Null => return Ok(()),
                other => return Err(err(format!("generate_series() takes INTEGERs, got {}", other.type_name()))),
            };
        }
        let [mut at, stop, step] = ints;
        let step = if step == 0 { 1 } else { step };
        while if step > 0 { at <= stop } else { at >= stop } {
            if !f(vec![Value::Int(at)])? {
                break;
            }
            match at.checked_add(step) {
                Some(next) => at = next,
                None => break,
            }
        }
        Ok(())
    }
}

pub(super) struct PSource {
    name: String,
    kind: PKind,
    off: usize,
    width: usize,
    join: Join,
    /// The ON conjuncts of an outer join (an inner join's are WHERE conjuncts).
    on: Vec<Conj>,
    /// Leading columns anything reads.
    need: usize,
    used: Vec<bool>,
}

impl PSource {
    /// The expressions the table's indexes are made of, if there are any.
    fn parts(&self) -> Option<&schema::Compiled> {
        match &self.kind {
            PKind::Table(def) if !def.more.parts.is_empty() => def.compiled().ok().map(|c| &**c),
            _ => None,
        }
    }
}

enum OrderKey {
    Out(usize),
    Expr(B),
}

struct POrder {
    key: OrderKey,
    desc: bool,
    nulls_first: bool,
    fold: Collation,
}

/// A value rows are sorted by where there is no select list to name it: in an aggregate's
/// ORDER BY and in a window's.
struct SortBy {
    b: B,
    desc: bool,
    nulls_first: bool,
    fold: Collation,
}

struct PAgg {
    kind: AggKind,
    /// A program's (`AggKind::User`).
    user: Option<UserAgg>,
    args: Vec<B>,
    distinct: bool,
    fold: Collation,
    filter: Option<B>,
    order: Vec<SortBy>,
}

struct PGroup {
    keys: Vec<B>,
    /// The collation each key is grouped by (empty: BINARY all).
    fold: Vec<Collation>,
    /// Columns read beside the aggregates that are no keys: their values are those of one row
    /// of the group, the first one, or the one that gave the block's only min() or max().
    bare: Vec<B>,
    aggs: Vec<PAgg>,
    having: Option<B>,
}

/// A window function: what it computes, over which rows in which order.
struct PWin {
    func: WinFunc,
    /// A program's aggregate (`AggKind::User`).
    user: Option<UserAgg>,
    args: Vec<B>,
    filter: Option<B>,
    partition: Vec<(B, Collation)>,
    order: Vec<SortBy>,
    frame: window::Frame<B>,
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

pub struct PSelect {
    sources: Vec<PSource>,
    width: usize,
    conj: Vec<Conj>,
    group: Option<PGroup>,
    wins: Vec<PWin>,
    items: Vec<B>,
    distinct: bool,
    /// The collation DISTINCT compares each item by (empty: BINARY all).
    fold: Vec<Collation>,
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

/// What an `IN (subquery)` looks its values up in.
struct SubSet {
    /// The rows without a NULL, of one column or of several.
    one: HashSet<HKey>,
    many: HashSet<Vec<HKey>>,
    /// The rows with one.
    nulls: Vec<Vec<HKey>>,
}

/// The row a trigger runs for, around its statements: the values the row had, then those it
/// gets, each with the row number behind them when the table has no primary key.
#[derive(Clone, Copy)]
pub struct Outer<'a> {
    pub def: &'a TableDef,
    pub row: &'a [Value],
    pub old: bool,
    pub new: bool,
}

pub struct Ctx<'a> {
    /// None for the expressions of a table's declaration: they read their row and nothing
    /// else.
    host: Option<(&'a Database, &'a State, View<'a>)>,
    pub params: &'a [Value],
    /// Their values as `As` makes others of them, each made once: `As::ALL` a parameter.
    made: OnceCell<Box<[OnceCell<Value>]>>,
    /// The plan being bound is kept for other values: a parameter stays one in it.
    keeps: Cell<bool>,
    outer: Option<Outer<'a>>,
    results: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
    sets: RefCell<HashMap<usize, Rc<SubSet>>>,
    /// The rows of the last step of the recursive queries that run.
    steps_of: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
    next_plan: Cell<usize>,
    pub steps: RefCell<Option<Vec<String>>>,
    pub retrieval: RefCell<Option<Retrieval>>,
    /// Why the retrieval being prepared is answered by less than its default (`settle` sets
    /// it, `retrieve_rows` takes it into `retrieval`).
    fallback: RefCell<Option<String>>,
}

// ---- binding ----

/// A name a block can read.
pub(super) struct ScopeCol {
    table: String,
    name: String,
    /// What it stands for: an expression over the block's row. None: not available here (not
    /// a grouping key).
    what: Option<B>,
    t: Trait,
    /// Reachable only as `table.name` (a table column behind a retrieval column of the same
    /// name, or the second of two that USING made one).
    qualified: bool,
}

#[derive(Default)]
pub(super) struct Scope {
    cols: Vec<ScopeCol>,
    /// The select list's aliases: what a name means that no column has.
    aliases: Vec<(String, Expr)>,
}

struct AggCtx {
    depth: usize,
    group: Vec<Expr>,
    traits: Vec<Trait>,
    /// How many columns follow the keys (`PGroup::bare`).
    bare: usize,
    /// The block's rows before grouping, swapped in while an aggregate's argument is bound.
    input: Scope,
    /// The aggregates with their texts: the same one twice is computed once.
    aggs: Vec<(Expr, PAgg, Trait)>,
    inside: bool,
}

struct WinCtx {
    depth: usize,
    wins: Vec<(Expr, PWin, Trait)>,
    named: Vec<(String, WindowSpec)>,
}

/// A query of WITH, bound where it is read.
struct Cte {
    name: String,
    columns: Option<Vec<String>>,
    query: Arc<Query>,
    /// The blocks around its definition, and the queries of WITH it sees.
    depth: usize,
    visible: usize,
    plan: Option<Arc<Plan>>,
    /// While the recursive part is bound: where the rows of the last step are.
    step: Option<(usize, Vec<String>, Vec<Trait>)>,
    recursive: bool,
}

pub struct Binder<'c, 'a> {
    cx: &'c Ctx<'a>,
    scopes: Vec<Scope>,
    /// Every column resolved so far: (scope position, column).
    refs: Vec<(usize, usize)>,
    ctes: Vec<Cte>,
    /// Scopes that are not to be seen: those between a WITH query's definition and the place
    /// it is read at (from, to).
    hidden: (usize, usize),
    agg: Option<AggCtx>,
    win: Option<WinCtx>,
    /// What is known of the expression bound last, and the name of the column it is.
    last: Trait,
    last_name: Option<String>,
    /// The leftmost COLLATE in what was bound so far of the expression being bound.
    given: Option<Collation>,
    /// The select list to come is read by a JSON function: its JSON stays JSON.
    raw_json: bool,
    /// Recursive queries whose last step was read so far.
    steps: Vec<usize>,
    /// Decode whole rows (the statement rewrites them).
    pub whole_rows: bool,
    /// The views being bound: one that reads itself has no end.
    views: Vec<String>,
}

/// The FROM items of a block while they are collected.
#[derive(Default)]
pub(super) struct Block {
    sources: Vec<PSource>,
    scope: Scope,
    /// Per item as written: its name and the scope's columns `*` stands for.
    stars: Vec<(String, Vec<usize>)>,
    /// The columns of an item (by its place in `stars`) as they were before USING or NATURAL
    /// took one out of `*` or put the joined one in its place: `item.*` is all of the item's
    /// own columns with their own values, as in SQLite since 3.55 (before, `left.*` had the
    /// joined value of a RIGHT or FULL JOIN).
    own: Vec<(usize, Vec<usize>)>,
    width: usize,
    conj: Vec<Conj>,
    retrieve: Option<PRetrieve>,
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

/// Names are the same whatever the case of A to Z.
pub fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether the expression, outside any subquery, calls an aggregate that is not a window's.
fn has_aggregate(e: &Expr, is_aggregate: &dyn Fn(&str, usize) -> bool) -> bool {
    let mut found = false;
    e.each(&mut |x| found |= has_aggregate(x, is_aggregate));
    found || matches!(e, Expr::Func { name, args, .. } if is_aggregate(name, args.len()))
}

/// Whether anything in the expression, outside subqueries, is what `f` looks for.
fn any_part(e: &Expr, f: &dyn Fn(&Expr) -> bool) -> bool {
    let mut found = f(e);
    e.each(&mut |x| found = found || any_part(x, f));
    found
}

/// The names of columns in an expression outside its aggregates, in the queries inside it too.
fn names_outside<'e>(e: &'e Expr, is_aggregate: &dyn Fn(&str, usize) -> bool, out: &mut Vec<(Option<&'e str>, &'e str)>) {
    fn of_body<'e>(b: &'e Body, out: &mut Vec<(Option<&'e str>, &'e str)>) {
        match b {
            Body::Values(rows) => rows.iter().flatten().for_each(|e| names(e, out)),
            Body::Set(_, _, l, r) => {
                of_body(l, out);
                of_body(r, out);
            }
            Body::Select(s) => {
                for f in &s.from {
                    f.on.iter().for_each(|e| names(e, out));
                    match &f.source {
                        Source::Table(_) => {}
                        Source::Query(q) => of_query(q, out),
                        Source::Func(_, args) => args.iter().for_each(|e| names(e, out)),
                        Source::Retrieve(args, _) => args.iter().for_each(|(_, e)| names(e, out)),
                    }
                }
                s.filter.iter().chain(&s.having).chain(&s.group).for_each(|e| names(e, out));
                for i in &s.items {
                    if let Item::Expr(e, ..) = i {
                        names(e, out);
                    }
                }
            }
        }
    }
    fn of_query<'e>(q: &'e Query, out: &mut Vec<(Option<&'e str>, &'e str)>) {
        q.with.iter().for_each(|c| of_query(&c.query, out));
        of_body(&q.body, out);
        q.order.iter().for_each(|o| names(&o.expr, out));
    }
    // (inside a query its aggregates may be of the block around it: every name counts)
    fn names<'e>(e: &'e Expr, out: &mut Vec<(Option<&'e str>, &'e str)>) {
        match e {
            Expr::Col(t, n) => out.push((t.as_deref(), n)),
            Expr::InQuery(_, q, _) => of_query(q, out),
            Expr::Exists(q) | Expr::Scalar(q) | Expr::ScalarOf(q, _) => of_query(q, out),
            _ => {}
        }
        e.each(&mut |x| names(x, out));
    }
    match e {
        Expr::Func { name, args, .. } if is_aggregate(name, args.len()) => return,
        Expr::Col(t, n) => out.push((t.as_deref(), n)),
        Expr::InQuery(_, q, _) => of_query(q, out),
        Expr::Exists(q) | Expr::Scalar(q) | Expr::ScalarOf(q, _) => of_query(q, out),
        _ => {}
    }
    e.each(&mut |x| names_outside(x, is_aggregate, out));
}

/// Whether the body reads the table or WITH query `name` (in FROM, in subqueries too).
fn body_reads(b: &Body, name: &str) -> bool {
    let in_expr = |e: &Expr| expr_reads(e, name);
    match b {
        Body::Values(rows) => rows.iter().flatten().any(in_expr),
        Body::Set(_, _, l, r) => body_reads(l, name) || body_reads(r, name),
        Body::Select(s) => {
            s.from.iter().any(|f| {
                f.on.as_ref().is_some_and(in_expr)
                    || match &f.source {
                        Source::Table(t) => same_name(t, name),
                        Source::Query(q) => query_reads(q, name),
                        Source::Func(_, args) => args.iter().any(in_expr),
                        Source::Retrieve(args, _) => args.iter().any(|(_, e)| in_expr(e)),
                    }
            }) || s.filter.as_ref().is_some_and(in_expr)
                || s.having.as_ref().is_some_and(in_expr)
                || s.group.iter().any(in_expr)
                || s.items.iter().any(|i| matches!(i, Item::Expr(e, ..) if in_expr(e)))
        }
    }
}

fn query_reads(q: &Query, name: &str) -> bool {
    q.with.iter().any(|c| query_reads(&c.query, name)) || body_reads(&q.body, name) || q.order.iter().any(|o| expr_reads(&o.expr, name))
}

fn expr_reads(e: &Expr, name: &str) -> bool {
    any_part(e, &|e| match e {
        Expr::InQuery(_, q, _) => query_reads(q, name),
        Expr::Exists(q) | Expr::Scalar(q) | Expr::ScalarOf(q, _) => query_reads(q, name),
        _ => false,
    })
}

fn source_of(sources: &[PSource], idx: usize) -> Option<usize> {
    sources.iter().position(|s| idx >= s.off && idx < s.off + s.width)
}

/// FROM items of the current block a bound expression reads, and its columns of the first.
fn reads(b: &B, sources: &[PSource], mask: &mut u64, first: &mut Vec<usize>) {
    let mut col = |idx: usize| {
        if let Some(j) = source_of(sources, idx) {
            *mask |= 1 << j;
            if j == 0 {
                first.push(idx);
            }
        }
    };
    match b {
        B::Col(0, idx) => col(*idx),
        B::InSub(_, p, ..) | B::Exists(p) | B::Scalar(p, _) => p.outer.iter().filter(|(level, _)| *level == 0).for_each(|&(_, idx)| col(idx)),
        _ => {}
    }
    b.each(&mut |x| reads(x, sources, mask, first));
}

fn mask_of(b: &B, sources: &[PSource]) -> u64 {
    let (mut mask, mut first) = (0, Vec::new());
    reads(b, sources, &mut mask, &mut first);
    mask
}

/// Call `f` with what a key can hold the values of `b` as: the column it is, and the
/// expressions of indexes that are written the same; and whether it is compared without
/// regard to case.
fn each_key(b: &B, sources: &[PSource], f: &mut dyn FnMut((usize, u32), bool)) {
    let (inner, fold) = match b {
        B::Fold(x) => (&**x, true),
        b => (b, false),
    };
    if let B::Col(0, c) = inner {
        if let Some(j) = source_of(sources, *c) {
            f((j, (*c - sources[j].off) as u32), fold);
        }
    }
    for (j, s) in sources.iter().enumerate() {
        if let Some(parts) = s.parts() {
            for (i, (part, _)) in parts.parts.iter().enumerate() {
                if part.same_at(inner, s.off) {
                    f((j, EXPR + i as u32), fold);
                }
            }
        }
    }
}

/// A condition with what its shape offers: keys to look up, tables to join by.
fn conj_of(b: B, sources: &[PSource]) -> Conj {
    let (mut mask, mut first) = (0, Vec::new());
    reads(&b, sources, &mut mask, &mut first);
    if b.varies() && !sources.is_empty() {
        // it is asked anew for every row
        mask = u64::MAX >> (64 - sources.len());
    }
    let (mut keys, mut sides, mut inlist) = (Vec::new(), None, Vec::new());
    let mut pair = |op: Op, l: &B, r: &B, nulls: bool| {
        let (ml, mr) = (mask_of(l, sources), mask_of(r, sources));
        for (col, val, vm, op) in [(l, r, mr, op), (r, l, ml, flip(op))] {
            each_key(col, sources, &mut |at, fold| {
                if vm & (1 << at.0) == 0 && !val.varies() {
                    keys.push(KeyCmp { at, fold, op, val: val.clone(), mask: vm, nulls });
                }
            });
        }
        (ml, mr)
    };
    match &b {
        B::Bin(op @ (Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge), l, r) | B::Loose(op @ (Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge), l, r) => {
            let masks = pair(*op, l, r, false);
            if *op == Op::Eq {
                sides = Some(masks);
            }
        }
        B::Is(l, r, false, _) => {
            pair(Op::Eq, l, r, true);
        }
        B::IsNull(x, false) => {
            pair(Op::Eq, x, &B::Lit(Value::Null), true);
        }
        B::InList(x, list, false, _) => {
            let vm = list.iter().fold(0, |m, i| m | mask_of(i, sources));
            each_key(x, sources, &mut |at, fold| {
                if vm & (1 << at.0) == 0 && !list.iter().any(B::varies) {
                    inlist.push(KeyIn { at, fold, vals: list.clone(), mask: vm });
                }
            });
        }
        _ => {}
    }
    Conj { e: b, mask, wait: 0, home: 0, keys, inlist, sides, first }
}

impl<'c, 'a> Binder<'c, 'a> {
    pub fn new(cx: &'c Ctx<'a>) -> Self {
        Binder {
            cx,
            scopes: cx.outer.iter().map(Outer::scope).collect(),
            refs: Vec::new(),
            ctes: Vec::new(),
            hidden: (0, 0),
            agg: None,
            win: None,
            last: Trait::default(),
            last_name: None,
            given: None,
            raw_json: false,
            steps: Vec::new(),
            whole_rows: false,
            views: Vec::new(),
        }
    }

    /// Bind expressions over the rows of a table, read as `names`.
    pub fn over(cx: &'c Ctx<'a>, def: &TableDef, names: &[&str]) -> Self {
        let mut b = Binder::new(cx);
        let mut scope = Scope::default();
        for n in names {
            table_scope(&mut scope, n, def, 0);
        }
        b.scopes.push(scope);
        b
    }

    /// The same over the row in the way of a new one, with the new one's values behind it as
    /// `excluded`.
    pub fn over_both(cx: &'c Ctx<'a>, def: &TableDef, name: &str) -> Self {
        let mut b = Binder::new(cx);
        let mut scope = Scope::default();
        table_scope(&mut scope, name, def, 0);
        let own = scope.cols.len();
        table_scope(&mut scope, "excluded", def, row_width(def));
        // (the new values are columns as the table's own are, with their affinity: SQLite up
        // to 3.53 converted nothing beside them)
        scope.cols[own..].iter_mut().for_each(|c| c.qualified = true);
        b.scopes.push(scope);
        b
    }

    /// The items of a RETURNING over the rows of the table `over` was given, and their names.
    pub fn returning(&mut self, items: &[Item]) -> Result<(Vec<B>, Vec<String>)> {
        let (mut out, mut names) = (Vec::new(), Vec::new());
        let at = self.scopes.len() - 1;
        for item in items {
            match item {
                Item::Star(table) => {
                    let cols = &self.scopes[at].cols;
                    let wanted = |c: &&ScopeCol| table.as_ref().is_none_or(|t| same_name(&c.table, t)) && c.name != "rowid";
                    let first = cols.iter().find(wanted).map(|c| c.table.clone()).ok_or_else(|| err(format!("{}.*: no such table here", table.as_deref().unwrap_or_default())))?;
                    for c in cols.iter().filter(wanted).filter(|c| c.table == first) {
                        out.push(c.what.clone().expect("a column of a table"));
                        names.push(c.name.clone());
                    }
                }
                Item::Expr(e, alias, text) => {
                    out.push(self.expr(e)?);
                    let column = if alias.is_none() && matches!(e, Expr::Col(..)) { self.last_name.take() } else { None };
                    names.push(column.unwrap_or_else(|| text.clone()));
                }
            }
        }
        Ok((out, names))
    }

    fn column(&mut self, table: Option<&str>, name: &str) -> Result<B> {
        let depth = self.scopes.len();
        for pos in (0..depth).rev() {
            if (self.hidden.0..self.hidden.1).contains(&pos) {
                continue;
            }
            let cols = &self.scopes[pos].cols;
            let mut found: Option<usize> = None;
            let mut ambiguous = false;
            for (i, c) in cols.iter().enumerate() {
                let named = match table {
                    Some(t) => same_name(&c.table, t),
                    None => !c.qualified,
                };
                if !named || !same_name(&c.name, name) {
                    continue;
                }
                let Some(f) = found else {
                    found = Some(i);
                    continue;
                };
                let before = &cols[f];
                let same = match (&before.what, &c.what) {
                    (Some(a), Some(b)) => a.same(b),
                    (None, None) => true,
                    _ => false,
                };
                if same {
                    continue;
                }
                if before.table == c.table && before.name != c.name {
                    // (a file of an earlier version may have the columns "a" and "A")
                    if c.name == name {
                        found = Some(i);
                    }
                    continue;
                }
                ambiguous = true;
            }
            if ambiguous {
                return Err(err(format!("column {name} is ambiguous; qualify it with its table")));
            }
            if let Some(i) = found {
                return self.take(pos, i);
            }
            if table.is_none() && pos + 1 == depth {
                if let Some(at) = self.scopes[pos].aliases.iter().position(|(a, _)| same_name(a, name)) {
                    // (taken out meanwhile: an alias does not mean itself)
                    let alias = self.scopes[pos].aliases.remove(at);
                    let b = self.expr(&alias.1);
                    self.scopes[pos].aliases.insert(at, alias);
                    self.last_name = None;
                    return b;
                }
            }
        }
        if same_name(name, "_rowid_") || same_name(name, "oid") {
            return self.column(table, "rowid").map_err(|_| unknown_column(table, name));
        }
        Err(unknown_column(table, name))
    }

    /// The expression a column of a scope stands for.
    fn take(&mut self, pos: usize, i: usize) -> Result<B> {
        let c = &self.scopes[pos].cols[i];
        let what = c.what.as_ref().ok_or_else(|| err(format!("column {} must appear in GROUP BY or inside an aggregate", c.name)))?;
        fn note(b: &B, pos: usize, refs: &mut Vec<(usize, usize)>) {
            if let B::Col(0, idx) = b {
                refs.push((pos, *idx));
            }
            b.each(&mut |b| note(b, pos, refs));
        }
        note(what, pos, &mut self.refs);
        let b = what.lifted(self.scopes.len() - 1 - pos);
        self.last = c.t;
        if let Some((false, Collation::NoCase)) = c.t.coll {
            // (a program's NOCASE takes the place of a column's too, as in SQLite)
            if let Some(slot) = self.cx.host.as_ref().and_then(|h| h.0.collation_slot("nocase")) {
                self.last.coll = Some((false, Collation::User(slot)));
            }
        }
        self.last_name = Some(c.name.clone());
        Ok(b)
    }

    fn boxed(&mut self, e: &Expr) -> Result<Box<B>> {
        Ok(Box::new(self.expr(e)?))
    }

    /// Bind an expression, and what is known of it.
    pub fn known(&mut self, e: &Expr) -> Result<(B, Trait)> {
        let b = self.expr(e)?;
        Ok((b, self.last))
    }

    /// Bind an expression. A COLLATE anywhere in it is its own: the leftmost, if there are
    /// several.
    pub fn expr(&mut self, e: &Expr) -> Result<B> {
        let before = self.given.take();
        let b = self.bind(e)?;
        match (self.last.coll, self.given) {
            (Some((true, c)), _) => self.given = Some(c),
            (_, Some(c)) => self.last.coll = Some((true, c)),
            _ => {}
        }
        self.given = before.or(self.given);
        Ok(b)
    }

    fn bind(&mut self, e: &Expr) -> Result<B> {
        if let Some(a) = &self.agg {
            if !a.inside && self.scopes.len() == a.depth + 1 {
                if let Some(i) = a.group.iter().position(|g| g == e) {
                    self.last = a.traits[i];
                    self.last_name = None;
                    return Ok(B::Col(0, i));
                }
            }
        }
        let mut t = Trait::default();
        let b = match e {
            Expr::Lit(v) => B::Lit(v.clone()),
            Expr::Param(n) => match self.cx.params.get(*n) {
                Some(_) if self.cx.keeps.get() => B::Param(*n, As::default()),
                Some(v) => B::Lit(v.clone()),
                None => return Err(err(format!("parameter ${} is not bound ({} given)", n + 1, self.cx.params.len()))),
            },
            // (it says itself what is known of it)
            Expr::Col(table, name) => return self.column(table.as_deref(), name),
            Expr::Neg(x) => match self.expr(x)? {
                B::Lit(v @ (Value::Int(_) | Value::Float(_))) => negate(&v).map_or_else(|_| B::Neg(Box::new(B::Lit(v))), B::Lit),
                x => B::Neg(Box::new(x)),
            },
            Expr::Not(x) => B::Not(self.boxed(x)?),
            Expr::Bin(op @ (Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge), a, b) => {
                let (a, at) = self.known(a)?;
                let (b, bt) = self.known(b)?;
                comparison(*op, a, at, b, bt)
            }
            Expr::Bin(op, a, b) => B::Bin(*op, self.boxed(a)?, self.boxed(b)?),
            Expr::IsNull(x, negated) => B::IsNull(self.boxed(x)?, *negated),
            Expr::Is(a, b, negated) => {
                let (a, at) = self.known(a)?;
                let (b, bt) = self.known(b)?;
                let both = at.with(bt);
                let (a, b) = convert_pair(a, at, b, bt);
                let c = both.collation();
                B::Is(Box::new(a.collated(c)), Box::new(b.collated(c)), *negated, both.any)
            }
            Expr::Collate(x, name) => {
                let (x, xt) = self.known(x)?;
                t = Trait { coll: Some((true, self.collation(name)?)), ..xt };
                x
            }
            Expr::Row(_) => return Err(err("a row (a, b) is compared with a row, or looked for with IN")),
            Expr::InList(x, list, negated) => {
                let (x, xt) = self.known(x)?;
                let mut any = xt.any;
                // (the values are converted by the affinity of what is looked for alone, as in SQLite)
                let how = match xt.aff {
                    Aff::Numeric => Some(Conv::Number),
                    Aff::Text => Some(Conv::Text),
                    _ => None,
                };
                let mut vals = Vec::with_capacity(list.len());
                // (the values are compared by the collation of what is looked for alone, a
                // COLLATE on one of them says nothing; SQLite up to 3.53 took a list of one
                // value for an `=`)
                let c = xt.collation();
                for i in list {
                    let (b, bt) = self.known(i)?;
                    any |= bt.any;
                    let b = match how {
                        Some(how) => b.converted(how, bt),
                        None => b,
                    };
                    vals.push(b);
                }
                let vals = vals.into_iter().map(|b| b.collated(c)).collect();
                let x = if how == Some(Conv::Number) { x.converted(Conv::Number, xt) } else { x };
                B::InList(Box::new(x.collated(c)), vals, *negated, any)
            }
            Expr::InQuery(x, q, negated) => {
                let parts = match &**x {
                    Expr::Row(parts) => &parts[..],
                    one => std::slice::from_ref(one),
                };
                let mut known = Vec::with_capacity(parts.len());
                for p in parts {
                    known.push(self.known(p)?);
                }
                let p = self.subquery(q)?;
                if p.names.len() != known.len() {
                    return Err(err(format!("a subquery after IN must return {}, this one returns {}", if known.len() == 1 { "one column".to_string() } else { format!("{} columns", known.len()) }, p.names.len())));
                }
                // each value and the query's column are converted as a comparison of the two
                // converts them
                let (mut xs, mut how_set) = (Vec::with_capacity(known.len()), Vec::with_capacity(known.len()));
                for ((b, bt), pt) in known.into_iter().zip(&p.traits) {
                    let how = match Aff::of_comparison(bt.aff, pt.aff) {
                        Aff::Numeric => Some(Conv::Number),
                        Aff::Text => Some(Conv::Text),
                        _ => None,
                    };
                    let b = match how {
                        Some(how) => b.converted(how, bt),
                        None => b,
                    };
                    let c = bt.with(*pt).collation();
                    how_set.push((c, how.filter(|h| !pt.holds(*h))));
                    xs.push(b.collated(c));
                }
                B::InSub(xs, p, *negated, how_set)
            }
            Expr::Between(x, lo, hi, negated) => {
                let (x, xt) = self.known(x)?;
                let (lo, lt) = self.known(lo)?;
                let (hi, ht) = self.known(hi)?;
                let both = B::Bin(Op::And, Box::new(comparison(Op::Ge, x.clone(), xt, lo, lt)), Box::new(comparison(Op::Le, x, xt, hi, ht)));
                if *negated {
                    B::Not(Box::new(both))
                } else {
                    both
                }
            }
            Expr::Like { expr, pattern, escape, negated, kind } => {
                B::Like(Box::new(LikeOf { text: self.expr(expr)?, pattern: self.expr(pattern)?, escape: escape.as_deref().map(|e| self.expr(e)).transpose()?, negated: *negated, kind: *kind }))
            }
            Expr::Case(op, whens, otherwise) => {
                let op = op.as_deref().map(|o| self.known(o)).transpose()?;
                let (mut out, mut loose) = (Vec::with_capacity(whens.len()), op.as_ref().is_some_and(|(_, t)| t.any));
                // `CASE x WHEN w` compares as `x = w` does: per branch, how x is converted, and
                // by the collation all branches have (where they differ, x's own)
                let mut convs = Vec::with_capacity(whens.len());
                let mut coll = None;
                for (w, then) in whens {
                    let (given, wt) = self.known(w)?;
                    let w = match &op {
                        Some((o, ot)) => {
                            let c = ot.with(wt).collation();
                            coll = if coll.is_none_or(|k| k == c) { Some(c) } else { Some(ot.collation()) };
                            let how = match Aff::of_comparison(ot.aff, wt.aff) {
                                Aff::Numeric => Some(Conv::Number),
                                Aff::Text => Some(Conv::Text),
                                _ => None,
                            };
                            convs.push(how.filter(|h| !ot.holds(*h) && !o.never(*h)));
                            match how {
                                Some(how) => given.converted(how, wt),
                                None => given,
                            }
                        }
                        None => given,
                    };
                    loose |= wt.any;
                    let (then, tt) = self.known(then)?;
                    t.any |= tt.any;
                    out.push((w, then));
                }
                let otherwise = otherwise.as_deref().map(|o| self.known(o)).transpose()?;
                t.any |= otherwise.as_ref().is_some_and(|(_, t)| t.any);
                let c = coll.unwrap_or_default();
                if op.is_some() {
                    out = out.into_iter().map(|(w, then)| (w.collated(c), then)).collect();
                }
                B::Case(op.map(|(o, _)| (Box::new(o.collated(c)), loose, convs.into())), out, otherwise.map(|(o, _)| Box::new(o)))
            }
            Expr::Cast(x, ty) => {
                let x = self.boxed(x)?;
                // (what is cast keeps its collation, as in SQLite)
                t = Trait { coll: self.last.coll, ..Trait::of_type(*ty, None) };
                B::Cast(x, *ty)
            }
            Expr::Func { .. } => {
                let (b, ft) = self.func(e)?;
                t = ft;
                b
            }
            Expr::Window(f, spec) => {
                let (b, wt) = self.window(e, f, spec)?;
                t = wt;
                b
            }
            Expr::Exists(q) => B::Exists(self.subquery(q)?),
            Expr::Scalar(q) => {
                let p = self.subquery(q)?;
                if p.names.len() != 1 {
                    return Err(err(format!("a subquery used as a value must return one column, this one returns {}", p.names.len())));
                }
                // (a subquery's value has no collation, as in SQLite)
                t = Trait { coll: None, ..p.traits[0] };
                B::Scalar(p, 0)
            }
            Expr::ScalarOf(q, i) => {
                let p = self.subquery(q)?;
                if p.names.len() <= *i {
                    return Err(err(format!("a subquery compared with a row returns {} column(s), more are needed", p.names.len())));
                }
                t = Trait { coll: None, ..p.traits[*i] };
                B::Scalar(p, *i)
            }
            Expr::Raise(kind, message) => {
                if self.cx.outer.is_none() {
                    return Err(err("RAISE() belongs in a trigger"));
                }
                B::Raise(*kind, message.as_deref().map(|m| self.boxed(m)).transpose()?)
            }
        };
        self.last = t;
        self.last_name = None;
        Ok(b)
    }

    /// An argument of a JSON function: what another JSON function returns stays JSON.
    fn json_arg(&mut self, e: &Expr) -> Result<B> {
        self.raw_json = matches!(e, Expr::Scalar(_));
        let b = self.expr(e);
        self.raw_json = false;
        Ok(raw(b?))
    }

    fn sort_by(&mut self, order: &[OrderItem]) -> Result<Vec<SortBy>> {
        order
            .iter()
            .map(|o| {
                let (b, t) = self.known(&o.expr)?;
                Ok(SortBy { b, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(!o.desc), fold: t.collation() })
            })
            .collect()
    }

    /// The collation `COLLATE name` names.
    fn collation(&self, name: &str) -> Result<Collation> {
        user::collation(self.cx.host.as_ref().map(|h| h.0), name)
    }

    /// Whether a call of this name with so many arguments is an aggregate: a program's, or a
    /// built-in one no function of a program stands in for.
    fn is_aggregate(&self, name: &str, nargs: usize) -> bool {
        match self.cx.given(name, nargs) {
            Some(g) => matches!(g, Given::Aggregate(_)),
            None => is_aggregate_name(name, nargs),
        }
    }

    fn func(&mut self, e: &Expr) -> Result<(B, Trait)> {
        let Expr::Func { name, args, distinct, star, order, filter } = e else { unreachable!("a function") };
        // (what a program gave goes before a built-in function of its name, as in SQLite)
        let given = self.cx.given(name, args.len());
        if matches!(given, Some(Given::Aggregate(_))) || (given.is_none() && is_aggregate_name(name, args.len())) {
            return self.aggregate(e);
        }
        if given.is_none() && self.cx.has_fn(name) && func_by_name(name, args.len()).is_err() {
            return Err(err(format!("wrong number of arguments to function {name}()")));
        }
        if *distinct || *star || !order.is_empty() || filter.is_some() {
            return Err(err(format!("{name}() is not an aggregate; DISTINCT, *, ORDER BY and FILTER belong to aggregates")));
        }
        if let Some(Given::Scalar(f)) = given {
            let args = args.iter().map(|x| self.expr(x)).collect::<Result<_>>()?;
            return Ok((B::User(UserFn(name.as_str().into(), Arc::downgrade(&f)), args), Trait { any: true, ..Trait::default() }));
        }
        if WinFunc::by_name(name).is_some() && !is_func(name) {
            return Err(err(format!("{name}() is a window function; say over which rows: {name}(...) OVER (...)")));
        }
        let mut f = func_by_name(name, args.len())?;
        if f == Func::Nullif {
            // CASE x WHEN y THEN NULL ELSE x END
            let (x, xt) = self.known(&args[0])?;
            let (y, yt) = self.known(&args[1])?;
            let both = xt.with(yt);
            let (a, b) = (x.clone().collated(both.collation()), y.collated(both.collation()));
            // (without conversions: nullif() compares its arguments as they are, as in SQLite)
            return Ok((B::Case(Some((Box::new(a), both.any, Box::new([None]))), vec![(b, B::Lit(Value::Null))], Some(Box::new(x))), Trait { any: xt.any, ..Trait::default() }));
        }
        let mut bound = Vec::with_capacity(args.len());
        // (what passes one of its arguments on passes on what is known of them)
        let passes = matches!(f, Func::Coalesce | Func::Iif | Func::Least | Func::Greatest | Func::Same);
        let mut t = Trait { any: f.any_type(), ..Trait::default() };
        // (min() and max() of several values compare by the collation of the first that has one)
        let mut coll = None;
        for x in args {
            bound.push(if f.takes_json() { self.json_arg(x)? } else { self.expr(x)? });
            t.any |= passes && self.last.any;
            coll = coll.or(self.last.coll);
        }
        if t.any {
            f = f.loose();
        }
        if name == parse::PLUS {
            t.coll = coll;
        }
        match coll {
            Some((_, Collation::NoCase)) => {
                f = match f {
                    Func::Least | Func::LeastLoose => Func::LeastNoCase,
                    Func::Greatest | Func::GreatestLoose => Func::GreatestNoCase,
                    f => f,
                }
            }
            Some((_, c @ (Collation::RTrim | Collation::User(_)))) => {
                f = match f {
                    Func::Least | Func::LeastLoose => Func::LeastBy(c),
                    Func::Greatest | Func::GreatestLoose => Func::GreatestBy(c),
                    f => f,
                }
            }
            _ => {}
        }
        let b = B::Func(f, bound);
        Ok(if f.of_document() {
            (B::Func(Func::JsonOutside, vec![b]), t)
        } else if f.gives_json() {
            (B::Func(Func::JsonText, vec![b]), t)
        } else {
            (b, t)
        })
    }

    fn aggregate(&mut self, e: &Expr) -> Result<(B, Trait)> {
        let Expr::Func { name, args, distinct, star, order, filter } = e else { unreachable!("a function") };
        let user = match self.cx.given(name, args.len()) {
            Some(Given::Aggregate(f)) => Some(UserAgg::new(name, &f)),
            _ => None,
        };
        let kind = if user.is_some() { AggKind::User } else { agg_by_name(name, *star, args.len())? };
        let here = self.scopes.len();
        let mut a = match self.agg.take() {
            Some(a) if !a.inside && a.depth + 1 == here => a,
            other => {
                let nested = other.as_ref().is_some_and(|a| a.inside);
                self.agg = other;
                return Err(err(if nested { format!("{name}(): aggregates cannot be nested") } else { format!("{name}() is an aggregate and cannot be used here (only in the select list, HAVING and ORDER BY)") }));
            }
        };
        let out = |i: usize, a: &AggCtx, t: Trait| {
            let col = B::Col(0, a.group.len() + a.bare + i);
            (if kind.gives_json() { B::Func(Func::JsonText, vec![col]) } else { col }, t)
        };
        if let Some(i) = a.aggs.iter().position(|(x, _, _)| x == e) {
            let found = out(i, &a, a.aggs[i].2);
            self.agg = Some(a);
            return Ok(found);
        }
        std::mem::swap(&mut self.scopes[a.depth], &mut a.input);
        a.inside = true;
        self.agg = Some(a);
        let win = self.win.take();
        let bound = self.agg_parts(kind, user, args, *distinct, order, filter.as_deref());
        self.win = win;
        let mut a = self.agg.take().expect("set above");
        std::mem::swap(&mut self.scopes[a.depth], &mut a.input);
        a.inside = false;
        let bound = bound.map(|(agg, t)| {
            a.aggs.push((e.clone(), agg, t));
            out(a.aggs.len() - 1, &a, t)
        });
        self.agg = Some(a);
        bound
    }

    fn agg_parts(&mut self, kind: AggKind, user: Option<UserAgg>, args: &[Expr], distinct: bool, order: &[OrderItem], filter: Option<&Expr>) -> Result<(PAgg, Trait)> {
        if distinct && args.len() != 1 {
            return Err(err("DISTINCT aggregates must have exactly one argument"));
        }
        let mut bound = Vec::with_capacity(args.len());
        let mut t = Trait::default();
        for (i, x) in args.iter().enumerate() {
            bound.push(if kind.gives_json() { self.json_arg(x)? } else { self.expr(x)? });
            if i == 0 {
                t = self.last;
            }
        }
        let order = self.sort_by(order)?;
        let filter = filter.map(|f| self.expr(f)).transpose()?;
        let keeps = matches!(kind, AggKind::Min | AggKind::Max);
        // (an aggregate has no affinity, as in SQLite; a program's may give any type)
        let any = Trait { any: user.is_some(), ..Trait::default() };
        Ok((PAgg { kind, user, args: bound, distinct, fold: t.collation(), filter, order }, if keeps { Trait { aff: Aff::None, pure: false, ..t.column() } } else { any }))
    }

    /// A function over a window. Its arguments and the window's keys are bound like the select
    /// list around it: after grouping, if the block groups.
    fn window(&mut self, e: &Expr, f: &Expr, spec: &WindowSpec) -> Result<(B, Trait)> {
        let Expr::Func { name, args, distinct, star, order, filter } = f else { unreachable!("a function") };
        let mut w = match self.win.take() {
            Some(w) if w.depth + 1 == self.scopes.len() => w,
            other => {
                self.win = other;
                return Err(err(format!("{name}() OVER (...) cannot be used here (only in the select list and ORDER BY, and not inside another window function or an aggregate)")));
            }
        };
        let out = |i: usize, w: &WinCtx| {
            let (_, p, t) = &w.wins[i];
            let col = B::Win(i);
            (if matches!(p.func, WinFunc::Agg(k, _) if k.gives_json()) { B::Func(Func::JsonText, vec![col]) } else { col }, *t)
        };
        if let Some(i) = w.wins.iter().position(|(x, _, _)| x == e) {
            let found = out(i, &w);
            self.win = Some(w);
            return Ok(found);
        }
        let bound = (|| {
            if *distinct || !order.is_empty() {
                return Err(err(format!("{name}() OVER (...): DISTINCT and ORDER BY inside the parentheses are for aggregates without OVER")));
            }
            // (a program's aggregate runs over a window when it has `value` and `inverse`)
            let user = match self.cx.given(name, args.len()) {
                Some(Given::Aggregate(f)) if f.window() => Some(UserAgg::new(name, &f)),
                Some(_) => return Err(err(format!("{name}() may not be used as a window function"))),
                None => None,
            };
            let kind = if user.is_some() {
                Some(AggKind::User)
            } else if is_aggregate_name(name, args.len()) {
                Some(agg_by_name(name, *star, args.len())?)
            } else {
                None
            };
            let func = match (kind, WinFunc::by_name(name)) {
                (Some(_), _) => WinFunc::RowNumber,
                (None, Some((func, lo, hi))) => {
                    if args.len() < lo || args.len() > hi || *star {
                        return Err(err(format!("{name}() takes {} argument(s), got {}", if lo == hi { lo.to_string() } else { format!("{lo} to {hi}") }, args.len())));
                    }
                    if filter.is_some() {
                        return Err(err(format!("{name}(): FILTER belongs to aggregates")));
                    }
                    func
                }
                (None, None) => return Err(err(format!("{name}() is not a window function"))),
            };
            let spec = merged(spec, &w.named, 0)?;
            let mut t = Trait::default();
            let mut bound = Vec::with_capacity(args.len());
            for (i, x) in args.iter().enumerate() {
                bound.push(if kind.is_some_and(AggKind::gives_json) { self.json_arg(x)? } else { self.expr(x)? });
                if i == 0 {
                    t = self.last;
                }
            }
            let func = kind.map_or(func, |k| WinFunc::Agg(k, t.collation()));
            let filter = filter.as_deref().map(|f| self.expr(f)).transpose()?;
            let mut partition = Vec::with_capacity(spec.partition.len());
            for p in &spec.partition {
                let (b, pt) = self.known(p)?;
                partition.push((b, pt.collation()));
            }
            let order = self.sort_by(&spec.order)?;
            let frame = match &spec.frame {
                None => window::Frame::default_for(!order.is_empty()),
                Some(f) => window::Frame::of(f, order.len(), &mut |e| self.expr(e))?,
            };
            let passes = matches!(func, WinFunc::Lag | WinFunc::Lead | WinFunc::First | WinFunc::Last | WinFunc::Nth | WinFunc::Agg(AggKind::Min | AggKind::Max, _));
            let any = Trait { any: user.is_some(), ..Trait::default() };
            Ok((PWin { func, user, args: bound, filter, partition, order, frame }, if passes { Trait { aff: Aff::None, pure: false, ..t.column() } } else { any }))
        })();
        let bound = bound.map(|(p, t)| {
            w.wins.push((e.clone(), p, t));
            out(w.wins.len() - 1, &w)
        });
        self.win = Some(w);
        bound
    }

    /// Bind a query nested in the current position; what it reads from the blocks around it
    /// is recorded in the plan.
    fn subquery(&mut self, q: &Query) -> Result<Arc<Plan>> {
        if self.cx.host.is_none() {
            return Err(err("a subquery cannot stand here: this expression reads its own row only"));
        }
        let saved = (self.agg.take(), self.win.take(), self.given.take());
        let (mark, root, steps) = (self.refs.len(), self.scopes.len(), self.steps.len());
        let plan = self.query(q);
        (self.agg, self.win, self.given) = saved;
        let mut plan = plan?;
        self.close(&mut plan, mark, root, steps);
        Ok(Arc::new(plan))
    }

    fn close(&self, plan: &mut Plan, mark: usize, root: usize, steps: usize) {
        plan.outer = self.refs[mark..].iter().filter(|(pos, _)| *pos < root).map(|&(pos, idx)| (root - 1 - pos, idx)).collect();
        plan.steps = self.steps.len() > steps;
    }

    fn next_id(&self) -> usize {
        self.cx.next_plan.set(self.cx.next_plan.get() + 1);
        self.cx.next_plan.get()
    }

    /// Make the queries of a WITH known to what follows.
    pub fn with(&mut self, with: &[parse::Cte]) {
        for c in with {
            let visible = self.ctes.len();
            self.ctes.push(Cte { name: c.name.clone(), columns: c.columns.clone(), query: c.query.clone(), depth: self.scopes.len(), visible, plan: None, step: None, recursive: c.recursive });
        }
    }

    pub fn query(&mut self, q: &Query) -> Result<Plan> {
        let ctes = self.ctes.len();
        self.with(&q.with);
        let plan = self.query_body(q);
        self.ctes.truncate(ctes);
        plan
    }

    fn query_body(&mut self, q: &Query) -> Result<Plan> {
        let raw = std::mem::take(&mut self.raw_json);
        let limit = q.limit.as_ref().map(|e| self.expr(e)).transpose()?;
        let offset = q.offset.as_ref().map(|e| self.expr(e)).transpose()?;
        let id = self.next_id();
        if let Body::Select(s) = &q.body {
            self.raw_json = raw;
            let (sel, names, traits) = self.select(s, &q.order, q.approx)?;
            // (IN compares by a COLLATE of the query's column as by one written beside it, as in
            // SQLite; read in FROM the column has it as a column's own)
            let columns = traits.iter().map(|t| t.read()).collect();
            return Ok(Plan { id, outer: Vec::new(), steps: false, names, traits, columns, body: PBody::Select(Box::new(sel)), order: Vec::new(), limit, offset });
        }
        if q.approx.is_some() {
            return Err(err("FETCH APPROX needs retrieve(...) in FROM"));
        }
        let (body, names, mut traits, arms) = self.body(&q.body)?;
        let order = result_order(&q.order, &names, &traits, &|n| self.collation(n))?;
        let columns = table_traits(&arms, &traits);
        if let Body::Values(_) = &q.body {
            // (IN compares by a COLLATE in the rows as by one written beside it, as for a SELECT)
            traits.iter_mut().for_each(|t| t.coll = t.coll.map(|(_, c)| (true, c)));
        }
        Ok(Plan { id, outer: Vec::new(), steps: false, names, traits, columns, body, order, limit, offset })
    }

    fn body(&mut self, b: &Body) -> Result<BoundBody> {
        match b {
            Body::Select(s) => {
                let (sel, names, traits) = self.select(s, &[], None)?;
                let traits: Vec<Trait> = traits.into_iter().map(Trait::column).collect();
                let arm = sel.items.iter().zip(&traits).map(|(b, t)| (*t, kinds(b, t))).collect();
                Ok((PBody::Select(Box::new(sel)), names, traits, vec![arm]))
            }
            Body::Values(rows) => {
                let mut traits = vec![Trait::default(); rows.first().map_or(0, Vec::len)];
                let mut bound = Vec::with_capacity(rows.len());
                let mut colls = Vec::with_capacity(rows.len());
                for r in rows {
                    let mut row = Vec::with_capacity(r.len());
                    let mut coll = Vec::with_capacity(r.len());
                    for (e, t) in r.iter().zip(&mut traits) {
                        row.push(self.expr(e)?);
                        t.any |= self.last.any;
                        // (the first row that gives a column a COLLATE gives it to the rows)
                        coll.push(self.last.column().coll);
                        t.coll = t.coll.or(self.last.column().coll);
                    }
                    bound.push(row);
                    colls.push(coll);
                }
                // (each row is a query of its own for the affinities and the collation, as in SQLite)
                let arms = bound.iter().zip(colls).map(|(row, coll)| row.iter().zip(coll).map(|(b, coll)| (Trait { coll, ..Trait::default() }, kinds(b, &Trait::default()))).collect()).collect();
                let names = (1..=traits.len()).map(|i| format!("column{i}")).collect();
                Ok((PBody::Values(bound), names, traits, arms))
            }
            Body::Set(op, all, l, r) => {
                let (lb, ln, lt, mut arms) = self.body(l)?;
                let (rb, rn, mut rt, right) = self.body(r)?;
                if let (Body::Values(_), Some(first)) = (&**r, right.first()) {
                    // (of a VALUES on the right its first row alone says the collation, as in SQLite)
                    rt.iter_mut().zip(first).for_each(|(t, c)| t.coll = c.0.coll);
                }
                if ln.len() != rn.len() {
                    return Err(err(format!("the two sides of a set operation return {} and {} columns", ln.len(), rn.len())));
                }
                if *all && *op != SetOp::Union {
                    return Err(err("EXCEPT ALL and INTERSECT ALL are not supported"));
                }
                let traits: Vec<Trait> = lt.iter().zip(&rt).map(|(l, r)| Trait { aff: r.aff, pure: l.pure && r.pure && l.aff == r.aff, ..l.with(*r).column() }).collect();
                let fold = folds(traits.iter().map(|t| t.collation()));
                arms.extend(right);
                Ok((PBody::Set(*op, *all, Box::new(lb), Box::new(rb), fold), ln, traits, arms))
            }
        }
    }

    /// Whether the query of WITH reads itself. One that reads its own name does when it is
    /// said to be RECURSIVE, or has the shape of it and there is nothing else of that name:
    /// `WITH t AS (SELECT ... FROM t)` reads the table t.
    fn is_recursive(&self, at: usize) -> bool {
        let c = &self.ctes[at];
        let other = || self.cx.view().catalog().get(&c.name).is_some() || self.ctes[..c.visible].iter().any(|o| same_name(&o.name, &c.name));
        body_reads(&c.query.body, &c.name) && (c.recursive || (matches!(&c.query.body, Body::Set(SetOp::Union, ..)) && !other()))
    }

    /// The plan of a query of WITH.
    fn cte_plan(&mut self, at: usize) -> Result<Arc<Plan>> {
        if let Some(p) = &self.ctes[at].plan {
            return Ok(p.clone());
        }
        let c = &self.ctes[at];
        let (query, columns, depth, visible, name) = (c.query.clone(), c.columns.clone(), c.depth, c.visible, c.name.clone());
        let recursive = self.is_recursive(at);
        let plan = self.written(&name, columns.as_ref(), (depth, visible + recursive as usize), |b| if recursive { b.recursive(&query, at) } else { b.query(&query) })?;
        if plan.once() {
            self.ctes[at].plan = Some(plan.clone());
        }
        Ok(plan)
    }

    /// Bind a query that was written `depth` blocks deep, with the first `visible` queries of
    /// WITH in sight, for the place that reads it.
    fn written(&mut self, name: &str, columns: Option<&Vec<String>>, (depth, visible): (usize, usize), bind: impl FnOnce(&mut Self) -> Result<Plan>) -> Result<Arc<Plan>> {
        let (mark, root, steps) = (self.refs.len(), self.scopes.len(), self.steps.len());
        let saved = (self.agg.take(), self.win.take());
        let plan = self.elsewhere((depth, visible), bind);
        (self.agg, self.win) = saved;
        let mut plan = plan?;
        self.close(&mut plan, mark, root, steps);
        if let Some(columns) = columns {
            plan.names = renamed(name, plan.names, columns)?;
        }
        Ok(Arc::new(plan))
    }

    /// Do something with only those names in sight that are where it was written.
    fn elsewhere<T>(&mut self, (depth, visible): (usize, usize), f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let visible = visible.min(self.ctes.len());
        let ctes = self.ctes.split_off(visible);
        let hidden = self.hidden;
        if depth < self.scopes.len() {
            self.hidden = (if hidden.1 > 0 { hidden.0.min(depth) } else { depth }, self.scopes.len());
        }
        let out = f(self);
        self.hidden = hidden;
        self.ctes.truncate(visible);
        self.ctes.extend(ctes);
        out
    }

    /// `first UNION [ALL] step`: the queries that do not read the WITH query `at` give the
    /// first rows.
    fn recursive(&mut self, q: &Query, at: usize) -> Result<Plan> {
        let name = self.ctes[at].name.clone();
        let mut arms: Vec<(bool, &Body)> = Vec::new();
        let mut body = &q.body;
        while let Body::Set(SetOp::Union, all, l, r) = body {
            arms.push((*all, r));
            body = l;
        }
        arms.push((true, body));
        arms.reverse();
        let start = arms.iter().position(|(_, b)| body_reads(b, &name)).unwrap_or(arms.len());
        if start == 0 {
            return Err(err(format!("WITH RECURSIVE {name}: a query that does not read {name} comes first, then UNION or UNION ALL and the one that does")));
        }
        self.with(&q.with);
        let ctes = q.with.len();
        let limit = q.limit.as_ref().map(|e| self.expr(e)).transpose()?;
        let offset = q.offset.as_ref().map(|e| self.expr(e)).transpose()?;
        let (id, work) = (self.next_id(), self.next_id());
        let (mut first, mut step) = (Vec::new(), Vec::new());
        let (mut names, mut traits): (Vec<String>, Vec<Trait>) = (Vec::new(), Vec::new());
        let mut parts = Vec::new();
        for (i, (_, b)) in arms.iter().enumerate() {
            if i == start {
                let seen = match &self.ctes[at].columns {
                    Some(c) => renamed(&name, names.clone(), c)?,
                    None => names.clone(),
                };
                self.ctes[at].step = Some((work, seen, traits.clone()));
            }
            let bound = self.body(b);
            let (b, n, t, a) = match bound {
                Ok(b) => b,
                Err(e) => {
                    self.ctes[at].step = None;
                    return Err(e);
                }
            };
            parts.extend(a);
            if i == 0 {
                (names, traits) = (n, t);
            } else if n.len() != names.len() {
                self.ctes[at].step = None;
                return Err(err(format!("WITH RECURSIVE {name}: its queries return {} and {} columns", names.len(), n.len())));
            } else {
                traits.iter_mut().zip(t).for_each(|(a, b)| a.any |= b.any);
            }
            if i < start { &mut first } else { &mut step }.push(b);
        }
        self.ctes[at].step = None;
        self.steps.retain(|s| *s != work);
        self.ctes.truncate(self.ctes.len() - ctes);
        let distinct = arms[1..].iter().any(|(all, _)| !all);
        let order = result_order(&q.order, &names, &traits, &|n| self.collation(n))?;
        let fold = folds(traits.iter().map(|t| t.collation()));
        let traits: Vec<Trait> = traits.into_iter().map(Trait::column).collect();
        let columns = table_traits(&parts, &traits);
        Ok(Plan { id, outer: Vec::new(), steps: false, names, traits, columns, body: PBody::Recursive(Box::new(PRecursive { id: work, first, step, distinct, fold })), order, limit, offset })
    }

    fn conjuncts(&mut self, e: &Expr, sources: &[PSource]) -> Result<Vec<Conj>> {
        let mut parts = Vec::new();
        split(e, &mut parts);
        parts.iter().map(|p| Ok(conj_of(self.expr(p)?, sources))).collect()
    }

    /// Bind one SELECT block. `order` and `approx` come from the query around it.
    fn select(&mut self, s: &Select, order: &[OrderItem], approx: Option<f64>) -> Result<(PSelect, Vec<String>, Vec<Trait>)> {
        let depth = self.scopes.len();
        let mark = self.refs.len();
        let saved = (self.agg.take(), self.win.take());
        let out = self.select_inner(s, order, approx, depth, mark);
        self.scopes.truncate(depth);
        (self.agg, self.win) = saved;
        out
    }

    /// What a name in FROM stands for when it is a query of WITH or a view.
    fn named_query(&mut self, t: &str) -> Result<Option<Named>> {
        if let Some(at) = self.ctes.iter().rposition(|c| same_name(&c.name, t)) {
            let c = &self.ctes[at];
            if let Some((id, names, traits)) = c.step.clone() {
                self.steps.push(id);
                return Ok(Some(Named::Step(id, names, traits)));
            }
            if c.plan.is_none() && !self.is_recursive(at) {
                return Ok(Some(Named::Query { query: c.query.clone(), columns: c.columns.clone(), depth: c.depth, visible: c.visible, cte: Some(at) }));
            }
            return self.cte_plan(at).map(|p| Some(Named::Plan(p)));
        }
        let catalog = self.cx.view().catalog();
        if catalog.get(t).is_none() {
            if let Some(v) = catalog.view(t) {
                if self.views.len() > 100 || self.views.iter().any(|n| same_name(n, t)) {
                    return Err(err(format!("view {t} is circularly defined")));
                }
                let (query, columns) = v.view()?;
                return Ok(Some(Named::View { name: v.name.clone(), query, columns }));
            }
        }
        Ok(None)
    }

    /// Take the items of a FROM clause into the block.
    fn from(&mut self, s: &Select, approx: Option<f64>, b: &mut Block) -> Result<()> {
        // a block with a RIGHT or FULL JOIN keeps its items as they are
        let mixed = s.from.iter().any(|f| matches!(f.join, Join::Right | Join::Full));
        for (j, f) in s.from.iter().enumerate() {
            let (cols_before, src_before) = (b.scope.cols.len(), b.sources.len());
            let query = match &f.source {
                Source::Query(q) => Some(Named::Query { query: q.clone(), columns: None, depth: self.scopes.len(), visible: self.ctes.len(), cte: None }),
                Source::Table(t) => self.named_query(t)?,
                _ => None,
            };
            let name = f.alias.clone().unwrap_or_else(|| match &f.source {
                Source::Table(t) => t.clone(),
                Source::Query(_) => String::new(),
                Source::Func(f, _) => f.clone(),
                Source::Retrieve(..) => "retrieve".into(),
            });
            // (a function of rows without an alias may stand twice, as in SQLite: its columns are
            // then ambiguous)
            let unnamed = matches!(f.source, Source::Func(..)) && f.alias.is_none();
            if !name.is_empty() && !unnamed && b.stars.iter().any(|(n, _)| same_name(n, &name)) {
                return Err(err(format!("{name} appears twice in FROM; give one of them an alias")));
            }
            let mut inline = false;
            // (what is read inside a view is the view's)
            let views = self.views.len();
            let query = match query {
                Some(Named::View { name, query, columns }) => {
                    self.views.push(name);
                    Some(Named::Query { query, columns, depth: 0, visible: 0, cte: None })
                }
                q => q,
            };
            match query {
                Some(Named::View { .. }) => unreachable!("replaced above"),
                Some(Named::Query { query, columns, depth, visible, cte }) => {
                    let outer = f.join == Join::Left;
                    let items = if let Body::Select(q) = &query.body { q.from.len() } else { 0 };
                    if !mixed && b.sources.len() + items + s.from.len() < 60 && self.stands_in(&query, outer) {
                        inline = true;
                        self.inline(&query, &name, columns.as_ref(), (depth, visible), f.join, b)?;
                    } else {
                        let p = match cte {
                            Some(at) => self.cte_plan(at)?,
                            None => self.written(&name, columns.as_ref(), (depth, visible), |b| b.query(&query))?,
                        };
                        b.item(name.clone(), PKind::Sub(p.clone()), f.join, &p.names, &p.columns);
                    }
                }
                Some(Named::Plan(p)) => b.item(name.clone(), PKind::Sub(p.clone()), f.join, &p.names, &p.columns),
                Some(Named::Step(id, names, traits)) => b.item(name.clone(), PKind::Step(id), f.join, &names, &traits),
                None => match &f.source {
                    Source::Table(t) => {
                        if let Some(def) = self.cx.view().catalog().get(t) {
                            b.table(name.clone(), def.clone(), f.join);
                        } else if let Some((func, columns)) = TableFunc::table(t) {
                            let names: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
                            let traits = vec![Trait { any: true, ..Trait::default() }; names.len()];
                            b.item(name.clone(), PKind::Func(func, Vec::new()), f.join, &names, &traits);
                        } else {
                            return Err(err(format!("no such table: {t}")));
                        }
                    }
                    Source::Func(func, args) => {
                        let (func, columns) = TableFunc::by_name(func, args.len())?;
                        // the arguments read the items before
                        self.scopes.push(std::mem::take(&mut b.scope));
                        let args: Result<Vec<B>> = args.iter().map(|a| self.expr(a)).collect();
                        b.scope = self.scopes.pop().expect("pushed above");
                        let names: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
                        let traits: Vec<Trait> = (0..names.len()).map(|i| Trait { any: func.any(i), ..Trait::default() }).collect();
                        b.item(name.clone(), PKind::Func(func, args?), f.join, &names, &traits);
                    }
                    Source::Retrieve(args, _) => {
                        if j != 0 || !b.sources.is_empty() {
                            return Err(err("retrieve(...) must be the first item in FROM; join the tables to it"));
                        }
                        self.retrieve(args, s.principal.as_ref(), approx, name.clone(), b)?;
                    }
                    Source::Query(_) => unreachable!("a query was found above"),
                },
            }
            self.views.truncate(views);
            if b.sources.len() > 60 {
                return Err(err("a query block joins at most 60 tables"));
            }
            if matches!(f.join, Join::Right | Join::Full) {
                if b.retrieve.is_some() {
                    return Err(err("retrieve(): only JOIN and LEFT JOIN can follow it; put the retrieval in a subquery"));
                }
            }
            // the join's condition: ON, or USING and NATURAL as equalities
            let mut conds = self.using(f, cols_before, b)?;
            if let Some(on) = &f.on {
                self.scopes.push(std::mem::take(&mut b.scope));
                let cs = self.conjuncts(on, &b.sources);
                b.scope = self.scopes.pop().expect("pushed above");
                conds.extend(cs?);
            }
            for c in &mut conds {
                c.home = b.sources.len().max(1) - 1;
            }
            if f.join == Join::Inner {
                b.conj.extend(conds);
            } else {
                debug_assert!(!inline || b.sources.len() == src_before + 1);
                b.sources.last_mut().expect("the item").on.extend(conds);
            }
        }
        Ok(())
    }

    /// Whether a query only picks and filters, so that its tables can stand in the block that
    /// reads it. On the right of a LEFT JOIN only one table can, and its columns as they are
    /// (an expression would have a value where the row is missing).
    fn stands_in(&self, q: &Query, outer: bool) -> bool {
        let Body::Select(s) = &q.body else { return false };
        let plain = q.with.is_empty() && q.order.is_empty() && q.limit.is_none() && q.offset.is_none() && q.approx.is_none();
        if !plain || s.distinct || !s.group.is_empty() || s.having.is_some() || s.principal.is_some() || s.from.is_empty() {
            return false;
        }
        if s.from.iter().any(|f| matches!(f.source, Source::Retrieve(..)) || matches!(f.join, Join::Right | Join::Full)) {
            return false;
        }
        if outer {
            let one = s.from.len() == 1 && matches!(&s.from[0].source, Source::Table(t) if self.cx.view().catalog().get(t).is_some() && !self.ctes.iter().any(|c| same_name(&c.name, t)));
            return one && s.items.iter().all(|i| matches!(i, Item::Star(_) | Item::Expr(Expr::Col(..), ..)));
        }
        s.items.iter().all(|i| match i {
            Item::Star(_) => true,
            Item::Expr(e, ..) => !any_part(e, &|e| match e {
                Expr::Window(..) | Expr::InQuery(..) | Expr::Exists(_) | Expr::Scalar(_) | Expr::ScalarOf(..) => true,
                Expr::Func { name, args, .. } => is_aggregate_name(name, args.len()) || matches!(name.as_str(), "random" | "randomblob") || self.cx.given(name, args.len()).is_some(),
                _ => false,
            }),
        })
    }

    /// Take the tables and conditions of a query into the block that reads it as `name`.
    fn inline(&mut self, q: &Query, name: &str, columns: Option<&Vec<String>>, written: (usize, usize), join: Join, b: &mut Block) -> Result<()> {
        let Body::Select(s) = &q.body else { unreachable!("stands_in") };
        let (scope, stars, own) = (std::mem::take(&mut b.scope), std::mem::take(&mut b.stars), std::mem::take(&mut b.own));
        let before = b.sources.len();
        // it sees what it saw where it was written
        let out = self.elsewhere(written, |me| {
            me.from(s, None, b)?;
            b.scope.aliases = aliases(&s.items);
            me.scopes.push(std::mem::take(&mut b.scope));
            let cols = me.inner(s, name, join, before, b);
            me.scopes.pop();
            cols
        });
        (b.scope, b.stars, b.own) = (scope, stars, own);
        let mut cols = out?;
        if let Some(columns) = columns {
            let names = renamed(name, cols.iter().map(|c| c.name.clone()).collect(), columns)?;
            cols.iter_mut().zip(names).for_each(|(c, n)| c.name = n);
        }
        if join == Join::Left {
            b.sources[before].join = Join::Left;
        }
        let names = unique(cols.iter().map(|c| c.name.as_str()));
        cols.iter_mut().zip(names).for_each(|(c, n)| c.name = n);
        let at = b.scope.cols.len();
        b.stars.push((name.to_string(), (at..at + cols.len()).collect()));
        b.scope.cols.extend(cols);
        Ok(())
    }

    /// The conditions and the columns of a query whose tables were taken into the block, from
    /// source `before` on.
    fn inner(&mut self, s: &Select, name: &str, join: Join, before: usize, b: &mut Block) -> Result<Vec<ScopeCol>> {
        if let Some(w) = &s.filter {
            let mut cs = self.conjuncts(w, &b.sources)?;
            for c in &mut cs {
                c.home = b.sources.len().max(1) - 1;
            }
            if join == Join::Left {
                b.sources[before].on.extend(cs);
            } else {
                b.conj.extend(cs);
            }
        }
        let at = self.scopes.len() - 1;
        let mut cols = Vec::new();
        let mut add = |column: String, what: B, t: Trait| cols.push(ScopeCol { table: name.to_string(), name: column, what: Some(what), t: t.read(), qualified: false });
        for item in &s.items {
            match item {
                Item::Star(t) => {
                    for i in b.star(t.as_deref())? {
                        let what = self.take(at, i)?;
                        add(self.scopes[at].cols[i].name.clone(), what, self.last);
                    }
                }
                Item::Expr(e, alias, text) => {
                    let what = self.expr(e)?;
                    let column = alias.clone().or_else(|| self.last_name.take()).unwrap_or_else(|| text.clone());
                    add(column, what, self.last);
                }
            }
        }
        Ok(cols)
    }

    /// The equalities of USING and NATURAL between the item just added (its columns start at
    /// `at`) and those before it; each such pair is one column from then on.
    fn using(&mut self, f: &parse::From, at: usize, b: &mut Block) -> Result<Vec<Conj>> {
        let named = |cols: &[ScopeCol], name: &str| cols.iter().position(|c| !c.qualified && same_name(&c.name, name));
        let names: Vec<String> = if f.natural {
            let (_, star) = b.stars.last().expect("the item");
            star.iter().map(|&i| b.scope.cols[i].name.clone()).filter(|n| named(&b.scope.cols[..at], n).is_some()).collect()
        } else {
            f.using.clone()
        };
        let mut out = Vec::new();
        for n in names {
            let missing = || err(format!("USING ({n}): both sides of the join need a column {n}"));
            let l = named(&b.scope.cols[..at], &n).ok_or_else(missing)?;
            let r = at + named(&b.scope.cols[at..], &n).ok_or_else(missing)?;
            let side = |c: &ScopeCol| (c.what.clone().expect("a column of a table"), c.t);
            let ((lb, lt), (rb, rt)) = (side(&b.scope.cols[l]), side(&b.scope.cols[r]));
            out.push(conj_of(comparison(Op::Eq, lb.clone(), lt, rb.clone(), rt), &b.sources));
            let pos = self.scopes.len();
            for side in [&lb, &rb] {
                let (mut idx, mut mask) = (Vec::new(), 0);
                columns_of(side, &mut idx);
                reads(side, &b.sources, &mut mask, &mut Vec::new());
                self.refs.extend(idx.into_iter().map(|i| (pos, i)));
            }
            b.scope.cols[r].qualified = true;
            b.keep_own(b.stars.len() - 1);
            b.stars.last_mut().expect("the item").1.retain(|&i| i != r);
            let (merged, t) = match f.join {
                Join::Right => (rb, rt),
                Join::Full => (B::Func(Func::Coalesce, vec![lb, rb]), lt.with(rt)),
                _ => continue,
            };
            b.scope.cols[l].qualified = true;
            let new = b.scope.cols.len();
            b.scope.cols.push(ScopeCol { table: String::new(), name: b.scope.cols[l].name.clone(), what: Some(merged), t, qualified: false });
            for k in 0..b.stars.len() {
                if b.stars[k].1.contains(&l) {
                    b.keep_own(k);
                    b.stars[k].1.iter_mut().filter(|i| **i == l).for_each(|i| *i = new);
                }
            }
        }
        Ok(out)
    }

    fn retrieve(&mut self, args: &[(String, Expr)], principal: Option<&String>, approx: Option<f64>, name: String, b: &mut Block) -> Result<()> {
        // (whether an index can be searched is not a matter of the catalog alone)
        self.cx.unkept();
        let catalog = self.cx.view().catalog();
        let mut bound = Vec::new();
        let mut fusion = None;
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
        let mut index: Option<(Arc<RetrievalDef>, Arc<TableDef>)> = None;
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
        let col = |table: &str, name: &str, i: usize, t: Trait, qualified: bool| ScopeCol { table: table.to_string(), name: name.to_string(), what: Some(B::Col(0, i)), t, qualified };
        for (i, c) in R_NAMES.iter().enumerate() {
            // (what is known of them is what they are: integers, texts, a REAL, ...)
            let t = match i {
                R_RANK | R_VERSION | R_ORDINAL | R_GENERATION => Trait::of_type(Type::Int, None),
                R_SCORE => Trait::of_type(Type::Real, None),
                R_PENDING => Trait::of_type(Type::Bool, None),
                R_CHUNK | R_DOC | R_TEXT | R_TENANT => Trait::of_type(Type::Text, None),
                _ => Trait::default(),
            };
            b.scope.cols.push(col(&name, c, i, Trait { ty: None, ..t }, false));
        }
        let mut width = R_NAMES.len();
        let (space, star) = match &index {
            Some((def, table)) => {
                if self.cx.st().space(def.id).is_err() {
                    return Err(err(format!("retrieval index {} was created by this transaction; it can be searched once the transaction has committed", def.name)));
                }
                // the table's columns: by their name unless a retrieval column has it, and
                // always as table.column
                let mut star = Vec::with_capacity(table.columns.len() + 1);
                for (i, c) in table.live() {
                    let t = column_trait(c);
                    if !R_NAMES.contains(&c.name.as_str()) {
                        b.scope.cols.push(col(&name, &c.name, R_ATTR + i, t, false));
                    }
                    star.push(b.scope.cols.len());
                    b.scope.cols.push(col(&table.name, &c.name, R_ATTR + i, t, true));
                }
                star.push(R_SCORE);
                width += table.columns.len();
                (def.id, star)
            }
            None => {
                for (a, _) in &self.cx.st().base().schema.attrs {
                    // an attribute named like a built-in column is reachable as attr_<name>
                    let shown = if R_NAMES.contains(&a.as_str()) { format!("attr_{a}") } else { a.clone() };
                    b.scope.cols.push(col(&name, &shown, width, Trait::default(), false));
                    width += 1;
                }
                (0, R_STAR.to_vec())
            }
        };
        b.retrieve = Some(PRetrieve { args: bound, fusion, principal: principal.cloned(), approx, space, index, generation: number });
        b.stars.push((name.clone(), star));
        b.sources.push(PSource { name, kind: PKind::Retrieve, off: 0, width, join: Join::Inner, on: Vec::new(), need: 0, used: Vec::new() });
        b.width = width;
        Ok(())
    }

    fn select_inner(&mut self, s: &Select, order: &[OrderItem], approx: Option<f64>, depth: usize, mark: usize) -> Result<(PSelect, Vec<String>, Vec<Trait>)> {
        let raw_json = std::mem::take(&mut self.raw_json);
        let mut b = Block::default();
        self.from(s, approx, &mut b)?;
        if b.retrieve.is_none() && (s.principal.is_some() || approx.is_some()) {
            return Err(err("AS PRINCIPAL and FETCH APPROX need retrieve(...) in FROM"));
        }
        // a name that is no column may be an alias of the select list
        b.scope.aliases = aliases(&s.items);
        self.scopes.push(std::mem::take(&mut b.scope));
        if let Some(w) = &s.filter {
            let mut cs = self.conjuncts(w, &b.sources)?;
            for c in &mut cs {
                c.home = b.sources.len().max(1) - 1;
            }
            b.conj.extend(cs);
        }
        settle::settle(&mut b);

        // grouping: GROUP BY may name a select item by alias or position
        let item_exprs: Vec<&Expr> = s.items.iter().filter_map(|i| if let Item::Expr(e, ..) = i { Some(e) } else { None }).collect();
        let is_aggregate = |name: &str, nargs: usize| self.is_aggregate(name, nargs);
        let aggregated = !s.group.is_empty() || s.having.is_some() || item_exprs.iter().any(|e| has_aggregate(e, &is_aggregate)) || order.iter().any(|o| has_aggregate(&o.expr, &is_aggregate));
        if aggregated && b.retrieve.is_some() {
            return Err(err("a block with retrieve(...) returns ranked rows; to aggregate them, put it in a subquery: SELECT ... FROM (SELECT ... FROM retrieve(...) ...) AS r GROUP BY ..."));
        }
        if s.distinct && b.retrieve.is_some() {
            return Err(err("DISTINCT cannot be combined with retrieve(...) in one block; put the retrieval in a subquery"));
        }
        let (mut group_keys, mut group_fold, mut bare) = (Vec::new(), Vec::new(), Vec::new());
        if aggregated {
            let (mut group, mut traits) = (Vec::new(), Vec::new());
            for g in &s.group {
                let resolved = match g {
                    // (a number beyond those of 32 bits is a value, as in SQLite)
                    Expr::Lit(Value::Int(n)) if i32::try_from(*n).is_ok() => match s.items.get((*n - 1).max(0) as usize) {
                        Some(Item::Expr(e, ..)) if *n >= 1 => e.clone(),
                        _ => return Err(err(format!("GROUP BY {n}: no such select item"))),
                    },
                    Expr::Col(None, name) if !self.scopes[depth].cols.iter().any(|c| same_name(&c.name, name)) => match self.scopes[depth].aliases.iter().find(|(a, _)| same_name(a, name)) {
                        Some((_, e)) => e.clone(),
                        None => g.clone(),
                    },
                    other => other.clone(),
                };
                if has_aggregate(&resolved, &|name, nargs| self.is_aggregate(name, nargs)) {
                    return Err(err("GROUP BY cannot contain an aggregate"));
                }
                group.push(resolved);
            }
            for g in &group {
                let (k, t) = self.known(g)?;
                group_keys.push(k);
                group_fold.push(t.collation());
                traits.push(t);
            }
            // After grouping a column is the grouping key it is, or it has the value of one row
            // of the group: those that are read outside an aggregate.
            let mut outside = Vec::new();
            let is_aggregate = |name: &str, nargs: usize| self.is_aggregate(name, nargs);
            item_exprs.iter().copied().chain(&s.having).chain(order.iter().map(|o| &o.expr)).for_each(|e| names_outside(e, &is_aggregate, &mut outside));
            for (_, w) in &s.windows {
                w.partition.iter().chain(w.order.iter().map(|o| &o.expr)).for_each(|e| names_outside(e, &is_aggregate, &mut outside));
            }
            let mut shown = vec![false; self.scopes[depth].cols.len()];
            for i in &s.items {
                if let Item::Star(t) = i {
                    b.star(t.as_deref())?.into_iter().for_each(|i| shown[i] = true);
                }
            }
            let mut grouped = Scope { cols: Vec::with_capacity(self.scopes[depth].cols.len()), aliases: self.scopes[depth].aliases.clone() };
            let mut read = Vec::new();
            for (c, shown) in self.scopes[depth].cols.iter().zip(shown) {
                let what = match &c.what {
                    Some(w) => match group_keys.iter().position(|k| k.same(w)) {
                        Some(i) => Some(B::Col(0, i)),
                        None if shown || outside.iter().any(|(t, n)| same_name(n, &c.name) && t.is_none_or(|t| same_name(t, &c.table))) => {
                            let at = bare.iter().position(|b: &B| b.same(w)).unwrap_or_else(|| {
                                bare.push(w.clone());
                                columns_of(w, &mut read);
                                bare.len() - 1
                            });
                            Some(B::Col(0, group_keys.len() + at))
                        }
                        None => None,
                    },
                    None => None,
                };
                grouped.cols.push(ScopeCol { table: c.table.clone(), name: c.name.clone(), what, t: c.t, qualified: c.qualified });
            }
            self.refs.extend(read.into_iter().map(|c| (depth, c)));
            let input = std::mem::replace(&mut self.scopes[depth], grouped);
            self.agg = Some(AggCtx { depth, group, traits, bare: bare.len(), input, aggs: Vec::new(), inside: false });
        }
        let having = s.having.as_ref().map(|h| self.expr(h)).transpose()?;

        // the select list
        self.win = Some(WinCtx { depth, wins: Vec::new(), named: s.windows.clone() });
        let mut items = Vec::new();
        let mut names = Vec::new();
        let mut traits = Vec::new();
        let mut item_asts: Vec<Option<&Expr>> = Vec::new();
        // the items ORDER BY knows by their name: one given a name with AS, and a column of `*`
        let mut named: Vec<bool> = Vec::new();
        for item in &s.items {
            match item {
                Item::Star(t) => {
                    for i in b.star(t.as_deref())? {
                        items.push(self.take(depth, i)?);
                        traits.push(self.last);
                        names.push(self.scopes[depth].cols[i].name.clone());
                        item_asts.push(None);
                        named.push(true);
                    }
                }
                Item::Expr(e, alias, text) => {
                    let bound = self.expr(e)?;
                    items.push(if raw_json { raw(bound) } else { bound });
                    traits.push(self.last);
                    let column = if alias.is_none() && matches!(e, Expr::Col(..)) { self.last_name.take() } else { None };
                    names.push(column.unwrap_or_else(|| text.clone()));
                    item_asts.push(Some(e));
                    named.push(alias.is_some());
                }
            }
        }

        // (a name alone in ORDER BY is the first item so named, as in SQLite: `SELECT * FROM a, b
        // ORDER BY id` orders by the first `id` and is not ambiguous)
        let by_name = |name: &str| (0..names.len()).find(|&i| named[i] && same_name(&names[i], name));
        let mut porder = Vec::new();
        for o in order {
            // (the collation is the order's, not a part of the item)
            let (expr, coll) = match &o.expr {
                Expr::Collate(x, name) => (&**x, Some(self.collation(name)?)),
                e => (e, None),
            };
            let out = match expr {
                Expr::Lit(Value::Int(n)) if i32::try_from(*n).is_ok() => {
                    if *n < 1 || *n as usize > items.len() {
                        return Err(err(format!("ORDER BY {n}: no such select item")));
                    }
                    Some(*n as usize - 1)
                }
                Expr::Col(None, name) if by_name(name).is_some() => by_name(name),
                e => item_asts.iter().position(|a| *a == Some(e)),
            };
            let (key, t) = match out {
                Some(i) => (OrderKey::Out(i), traits[i]),
                None => {
                    let (b, t) = self.known(expr)?;
                    // (a column of `*` is a select item too)
                    match items.iter().position(|i| i.same(&b)) {
                        Some(i) => (OrderKey::Out(i), t),
                        None if s.distinct => return Err(err("with SELECT DISTINCT, ORDER BY must name a select item")),
                        None => (OrderKey::Expr(b), t),
                    }
                }
            };
            porder.push(POrder { key, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(!o.desc), fold: coll.unwrap_or(t.collation()) });
        }

        let wins: Vec<PWin> = self.win.take().expect("set above").wins.into_iter().map(|(_, w, _)| w).collect();
        let group = self.agg.take().map(|a| PGroup { keys: group_keys, fold: folds(group_fold.into_iter()), bare, aggs: a.aggs.into_iter().map(|(_, p, _)| p).collect(), having });
        if !wins.is_empty() {
            if b.retrieve.is_some() {
                return Err(err("a window function cannot be combined with retrieve(...) in one block; put the retrieval in a subquery"));
            }
            // the results of the window functions follow the row
            let base = group.as_ref().map_or(b.width, |g| g.keys.len() + g.bare.len() + g.aggs.len());
            let place = |b: &B| match b {
                B::Win(i) => Some(B::Col(0, base + i)),
                _ => None,
            };
            items.iter_mut().for_each(|i| i.replace(&place));
            for o in &mut porder {
                if let OrderKey::Expr(b) = &mut o.key {
                    b.replace(&place);
                }
            }
        }
        // which columns of each source anything reads (this block or a query nested in it)
        let mut sources = b.sources;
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
        let fold = if s.distinct { folds(traits.iter().map(|t| t.collation())) } else { Vec::new() };
        Ok((PSelect { sources, width: b.width, conj: b.conj, group, wins, items, distinct: s.distinct, fold, order: porder, retrieve: b.retrieve }, names, traits))
    }
}

/// What a name in FROM stands for that is no table.
enum Named {
    /// A query, the names given to its columns, the blocks around it and the WITH queries it
    /// sees, and its place among those of WITH.
    Query { query: Arc<Query>, columns: Option<Vec<String>>, depth: usize, visible: usize, cte: Option<usize> },
    View { name: String, query: Arc<Query>, columns: Option<Vec<String>> },
    Plan(Arc<Plan>),
    Step(usize, Vec<String>, Vec<Trait>),
}

impl Block {
    fn item(&mut self, name: String, kind: PKind, join: Join, names: &[String], traits: &[Trait]) {
        let at = self.scope.cols.len();
        for (i, (c, t)) in unique(names.iter().map(String::as_str)).into_iter().zip(traits).enumerate() {
            self.scope.cols.push(ScopeCol { table: name.clone(), name: c, what: Some(B::Col(0, self.width + i)), t: *t, qualified: false });
        }
        self.stars.push((name.clone(), (at..at + names.len()).collect()));
        self.source(name, kind, join, names.len());
    }

    fn table(&mut self, name: String, def: Arc<TableDef>, join: Join) {
        let at = self.scope.cols.len();
        table_scope(&mut self.scope, &name, &def, self.width);
        self.stars.push((name.clone(), (at..at + def.live().count()).collect()));
        let width = row_width(&def);
        self.source(name, PKind::Table(def), join, width);
    }

    fn source(&mut self, name: String, kind: PKind, join: Join, width: usize) {
        self.sources.push(PSource { name, kind, off: self.width, width, join, on: Vec::new(), need: 0, used: Vec::new() });
        self.width += width;
    }

    /// Remember the columns of the item at `k` of `stars` before USING changes what `*` shows of it.
    fn keep_own(&mut self, k: usize) {
        if !self.own.iter().any(|(i, _)| *i == k) {
            self.own.push((k, self.stars[k].1.clone()));
        }
    }

    /// The scope's columns `*` or `table.*` stands for.
    fn star(&self, table: Option<&str>) -> Result<Vec<usize>> {
        let (mut any, mut out) = (false, Vec::new());
        for (k, (n, cols)) in self.stars.iter().enumerate() {
            if table.is_none_or(|t| same_name(n, t)) {
                any = true;
                let own = self.own.iter().find(|(i, _)| *i == k && table.is_some());
                out.extend(own.map_or(cols, |(_, c)| c).iter().copied());
            }
        }
        if !any {
            return Err(err(match table {
                Some(t) => format!("{t}.*: no such table in FROM"),
                None => "SELECT * needs a FROM".into(),
            }));
        }
        Ok(out)
    }
}

/// The aliases of a select list, with what they stand for.
fn aliases(items: &[Item]) -> Vec<(String, Expr)> {
    items.iter().filter_map(|i| if let Item::Expr(e, Some(a), _) = i { Some((a.clone(), e.clone())) } else { None }).collect()
}

/// The values of a table's row as it is read: its columns, and the row number of a table
/// without a primary key.
pub fn row_width(def: &TableDef) -> usize {
    def.columns.len() + def.pk.is_empty() as usize
}

/// The columns of a table, whose rows are read from column `off` on, as `name`.
fn table_scope(scope: &mut Scope, name: &str, def: &TableDef, off: usize) {
    for (i, c) in def.live() {
        scope.cols.push(ScopeCol { table: name.to_string(), name: c.name.clone(), what: Some(B::Col(0, off + i)), t: column_trait(c), qualified: false });
    }
    // the row number: a column of its own behind the others, or the INTEGER PRIMARY KEY
    if def.int_key() && def.col("rowid").is_none() {
        let i = def.pk.first().map_or(def.columns.len(), |&c| c as usize);
        // (an integer, which a comparison makes of a text that is one)
        let t = Trait { coll: Some((false, Collation::Binary)), ..Trait::of_type(Type::Int, None) };
        scope.cols.push(ScopeCol { table: name.to_string(), name: "rowid".into(), what: Some(B::Col(0, off + i)), t, qualified: false });
    }
}

impl Outer<'_> {
    /// `OLD` and `NEW` as the statements of the trigger read them.
    fn scope(&self) -> Scope {
        let mut scope = Scope::default();
        if self.old {
            table_scope(&mut scope, "old", self.def, 0);
        }
        if self.new {
            table_scope(&mut scope, "new", self.def, row_width(self.def));
        }
        // (they have no affinity, as in SQLite: nothing is converted beside them; but for the
        // row number, which is an INTEGER)
        let width = row_width(self.def);
        let row_number = |i: usize| (self.def.pk.is_empty() && i == self.def.columns.len()) || (self.def.int_key() && self.def.pk == [i as u32]);
        for c in &mut scope.cols {
            c.qualified = true;
            if !matches!(c.what, Some(B::Col(0, i)) if row_number(i % width)) {
                (c.t.aff, c.t.pure) = (Aff::None, false);
            }
        }
        scope
    }
}

fn column_trait(c: &ColumnDef) -> Trait {
    Trait { coll: Some((false, if c.more.nocase { Collation::NoCase } else { Collation::Binary })), ..Trait::of_type(c.ty, c.more.declared.as_deref()) }
}

/// One query of several (or a row of VALUES): what is known of each of its columns, and the
/// kinds of value it may give (`kinds`).
type Arm = Vec<(Trait, u8)>;

/// A query without its ORDER BY and LIMIT, bound: the names and what is known of its columns,
/// and its queries one by one.
type BoundBody = (PBody, Vec<String>, Vec<Trait>, Vec<Arm>);

/// The kinds of value an expression may have, as SQLite guesses them for the affinity of a
/// column of several queries: 1 a number, 2 a text, 4 a BLOB (0 for NULL).
fn kinds(b: &B, t: &Trait) -> u8 {
    match b {
        B::Lit(Value::Null) => 0,
        B::Lit(Value::Int(_) | Value::Float(_) | Value::Bool(_)) => 1,
        B::Lit(Value::Text(_)) => 2,
        B::Lit(Value::Blob(_)) => 4,
        B::Bin(Op::Concat, ..) => 6,
        B::Col(..) | B::Scalar(..) | B::Cast(..) => match t.aff {
            Aff::Numeric => 5,
            Aff::Text => 6,
            _ => 7,
        },
        B::Case(_, whens, otherwise) => whens.iter().map(|(_, then)| then).chain(otherwise.as_deref()).fold(0, |k, b| k | kinds(b, &Trait::default())),
        B::Fold(x) | B::Conv(x, _) => kinds(x, t),
        B::Lit(_) | B::Param(..) | B::Win(_) | B::Func(..) | B::User(..) => 7,
        _ => 1,
    }
}

/// What is known of the columns of several queries read in FROM: the affinity of the first
/// query whose column has one, and none where another query may give a value of another kind
/// (SQLite's `sqlite3SubqueryColumnTypes`).
fn table_traits(arms: &[Arm], traits: &[Trait]) -> Vec<Trait> {
    // (the collation is the first query's column's, whatever the queries after it say)
    let first = |i: usize, t: &Trait| Trait { coll: arms.first().and_then(|a| a.get(i)).map_or(t.coll, |c| c.0.coll), ..*t }.read();
    if arms.len() <= 1 {
        return traits.iter().enumerate().map(|(i, t)| first(i, t)).collect();
    }
    traits
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let given = arms.iter().position(|a| a.get(i).is_some_and(|c| c.0.aff > Aff::None));
            let mut aff = given.map_or(Aff::None, |g| arms[g][i].0.aff);
            let others = arms.iter().enumerate().filter(|(k, _)| Some(*k) != given).fold(0, |m, (_, a)| m | a.get(i).map_or(7, |c| c.1));
            if (aff == Aff::Text && others & 1 != 0) || (aff == Aff::Numeric && others & 2 != 0) {
                aff = Aff::Blob;
            }
            let pure = arms.iter().all(|a| a.get(i).is_some_and(|c| c.0.pure && c.0.aff == aff));
            Trait { aff, pure, ..first(i, t) }
        })
        .collect()
}

/// The collations, or nothing when all of them are BINARY.
fn folds(colls: impl Iterator<Item = Collation>) -> Vec<Collation> {
    let out: Vec<Collation> = colls.collect();
    if out.iter().any(|c| *c != Collation::Binary) {
        out
    } else {
        Vec::new()
    }
}

/// The columns of the block's own row an expression reads.
fn columns_of(b: &B, out: &mut Vec<usize>) {
    if let B::Col(0, i) = b {
        out.push(*i);
    }
    b.each(&mut |b| columns_of(b, out));
}

/// What a JSON function returned, as JSON.
fn raw(b: B) -> B {
    match b {
        B::Func(Func::JsonText | Func::JsonOutside, mut args) => args.pop().expect("one argument"),
        b => b,
    }
}

fn unknown_column(table: Option<&str>, name: &str) -> crate::error::Error {
    err(match table {
        Some(t) => format!("no such column: {t}.{name}"),
        None => format!("no such column: {name}"),
    })
}

/// The column names `name (a, b)` gives to a query.
/// The names of a query's columns as something read in FROM has them: a name that is there
/// already gets `:1`, `:2`, ... behind it, so that the first column of that name keeps it and
/// each column has a name of its own (SQLite's `sqlite3ColumnsFromExprList`).
pub(super) fn unique<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for name in names {
        let (mut name, mut count) = (name.to_string(), 0);
        while !name.is_empty() && seen.contains(&name.to_lowercase()) {
            let b = name.as_bytes();
            let mut j = b.len() - 1;
            while j > 0 && b[j].is_ascii_digit() {
                j -= 1;
            }
            let stem = if b[j] == b':' { j } else { b.len() };
            count += 1;
            name = format!("{}:{count}", &name[..stem]);
        }
        seen.insert(name.to_lowercase());
        out.push(name);
    }
    out
}

fn renamed(name: &str, names: Vec<String>, columns: &[String]) -> Result<Vec<String>> {
    if names.len() != columns.len() {
        return Err(err(format!("{name} names {} column(s), its query returns {}", columns.len(), names.len())));
    }
    Ok(columns.to_vec())
}

/// ORDER BY over a result that is not one block's: by the name or the number of a column.
fn result_order(order: &[OrderItem], names: &[String], traits: &[Trait], collation: &dyn Fn(&str) -> Result<Collation>) -> Result<Vec<POrder>> {
    order
        .iter()
        .map(|o| {
            let (expr, coll) = match &o.expr {
                Expr::Collate(x, name) => (&**x, Some(collation(name)?)),
                e => (e, None),
            };
            let idx = match expr {
                Expr::Lit(Value::Int(n)) if *n >= 1 && (*n as usize) <= names.len() => *n as usize - 1,
                Expr::Col(None, name) => names.iter().position(|n| same_name(n, name)).ok_or_else(|| err(format!("ORDER BY {name}: no such result column")))?,
                _ => return Err(err("after UNION, EXCEPT, INTERSECT or VALUES, ORDER BY takes a result column's name or number")),
            };
            Ok(POrder { key: OrderKey::Out(idx), desc: o.desc, nulls_first: o.nulls_first.unwrap_or(!o.desc), fold: coll.unwrap_or(traits[idx].collation()) })
        })
        .collect()
}

/// A window with what it takes over from the one it names.
fn merged(spec: &WindowSpec, named: &[(String, WindowSpec)], depth: usize) -> Result<WindowSpec> {
    let Some(base) = &spec.base else { return Ok(spec.clone()) };
    let (_, found) = named.iter().find(|(n, _)| same_name(n, base)).ok_or_else(|| err(format!("no such window: {base}")))?;
    if depth > named.len() {
        return Err(err(format!("window {base} is defined by itself")));
    }
    let found = merged(found, named, depth + 1)?;
    if !spec.partition.is_empty() || (!spec.order.is_empty() && !found.order.is_empty()) {
        return Err(err(format!("a window that starts from {base} cannot replace its PARTITION BY or ORDER BY")));
    }
    Ok(WindowSpec { base: None, partition: found.partition, order: if spec.order.is_empty() { found.order } else { spec.order.clone() }, frame: spec.frame.clone().or(found.frame) })
}

// ---- execution ----

enum Tail<'p> {
    None,
    In(&'p [B]),
    Range(Option<(&'p B, bool)>, Option<(&'p B, bool)>),
}

/// What reading rows of a table takes: prepared once, however often it is read.
struct Reader<'r> {
    def: &'r TableDef,
    /// By the table's own key where there is none.
    index: Option<&'r IndexDef>,
    /// The columns that are read, up to the last one.
    used: &'r [bool],
    /// Where the entries of the index hold them, if they all do (`TableDef::covered`).
    cover: Option<Vec<Option<usize>>>,
    /// The row: what nothing reads is NULL in it and stays that. A consumer that keeps a row
    /// takes it out.
    buf: Row,
}

impl<'r> Reader<'r> {
    fn new(def: &'r TableDef, src: &'r PSource, index: Option<&'r IndexDef>) -> Self {
        let used = &src.used[..def.columns.len().min(src.used.len())];
        let used = &used[..used.iter().rposition(|u| *u).map_or(0, |i| i + 1)];
        Reader { def, index, used, cover: index.and_then(|ix| def.covered(ix, used)), buf: Vec::new() }
    }
}

/// A buffer for a row of `width` values, as it is or made anew.
fn whole(buf: &mut Row, width: usize) {
    if buf.len() != width {
        buf.clear();
        buf.resize(width, Value::Null);
    }
}

/// A way to reach a table's rows through its primary key or an index.
struct Path<'p> {
    index: Option<&'p IndexDef>,
    cols: Vec<u32>,
    /// What the first columns are equal to, and whether NULL is a value there.
    eq: Vec<(&'p B, bool)>,
    tail: Tail<'p>,
}

impl Path<'_> {
    /// Whether what it finds depends on the rows of the items before it.
    fn reads_row(&self) -> bool {
        self.eq.iter().any(|(b, _)| reads_row(b))
            || match &self.tail {
                Tail::None => false,
                Tail::In(list) => list.iter().any(reads_row),
                Tail::Range(lo, hi) => lo.iter().chain(hi).any(|(b, _)| reads_row(b)),
            }
    }
}

/// Whether an expression reads a column of the block's row.
fn reads_row(b: &B) -> bool {
    let mut found = matches!(b, B::Col(0, _));
    b.each(&mut |x| found |= reads_row(x));
    found
}

pub enum KeyVal {
    Null,
    Mismatch,
    Val(Value),
}

/// A comparison value as the column's key stores it; a value the column cannot hold exactly
/// cannot be looked up (the comparison is then evaluated row by row).
pub fn key_value(v: Value, ty: Type) -> KeyVal {
    if v.is_null() {
        return KeyVal::Null;
    }
    match ty.store(v.clone()) {
        Ok(stored) if stored.compare(&v) == Some(std::cmp::Ordering::Equal) => KeyVal::Val(stored),
        _ => KeyVal::Mismatch,
    }
}

/// Where a value lies among those a key's column can hold, so that a lookup by it gives the
/// rows a comparison with it gives.
enum KeyAt {
    Null,
    /// It is one the column can hold.
    At(Value),
    /// It is none: it lies after NULL and before every value the column holds ...
    First,
    /// ... right before this value of the column ...
    Before(Value),
    /// ... or after every value of the column.
    Last,
    /// No key can say (a vector, JSON): every row is read.
    Unknown,
}

fn key_at(v: Value, ty: Type) -> KeyAt {
    if v.is_null() {
        return KeyAt::Null;
    }
    if let KeyVal::Val(stored) = key_value(v.clone(), ty) {
        return KeyAt::At(stored);
    }
    // numbers come before texts and texts before BLOBs
    match (ty, v) {
        (_, Value::Vector(_) | Value::Json(_)) | (Type::Vector(_) | Type::Json, _) => KeyAt::Unknown,
        // (the keys of these columns order values of every type)
        (Type::Numeric | Type::Any, v) => KeyAt::At(v),
        (Type::Int, Value::Float(f)) if f.is_nan() => KeyAt::Unknown,
        (Type::Int, Value::Float(f)) if f.fract() == 0.0 && (-9.223_372_036_854_775_8e18..9.223_372_036_854_775_8e18).contains(&f) => KeyAt::At(Value::Int(f as i64)),
        (Type::Int, Value::Float(f)) if f < -9.223_372_036_854_775_8e18 => KeyAt::First,
        (Type::Int, Value::Float(f)) if f.ceil() >= 9.223_372_036_854_775_8e18 => KeyAt::Last,
        (Type::Int, Value::Float(f)) => KeyAt::Before(Value::Int(f.ceil() as i64)),
        (Type::Real, Value::Int(i)) => {
            // the least REAL above the integer
            let f = i as f64;
            KeyAt::Before(Value::Float(if f as i128 > i as i128 { f } else { f64::from_bits(if f >= 0.0 { f.to_bits() + 1 } else { f.to_bits() - 1 }) }))
        }
        (Type::Bool, Value::Int(i)) if i < 0 => KeyAt::First,
        (Type::Bool, Value::Int(_)) => KeyAt::Last,
        (Type::Bool, Value::Float(f)) if f < 0.0 => KeyAt::First,
        (Type::Bool, Value::Float(f)) if f < 1.0 => KeyAt::Before(Value::Bool(true)),
        (Type::Bool, Value::Float(_)) => KeyAt::Last,
        (Type::Int | Type::Real | Type::Bool, Value::Text(_) | Value::Blob(_)) => KeyAt::Last,
        (Type::Text, Value::Blob(_)) => KeyAt::Last,
        (Type::Text | Type::Blob, Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Text(_)) => KeyAt::First,
        _ => KeyAt::Unknown,
    }
}

fn cmp_sort(a: &Value, b: &Value, desc: bool, nulls_first: bool, fold: Collation) -> std::cmp::Ordering {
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
            let o = user::sort_cmp(fold, a, b);
            if desc {
                o.reverse()
            } else {
                o
            }
        }
    }
}

/// The order of two lists of values.
fn cmp_by(a: &[Value], b: &[Value], order: &[SortBy]) -> std::cmp::Ordering {
    for ((x, y), o) in a.iter().zip(b).zip(order) {
        let c = cmp_sort(x, y, o.desc, o.nulls_first, o.fold);
        if c != std::cmp::Ordering::Equal {
            return c;
        }
    }
    std::cmp::Ordering::Equal
}

/// Whether two values are the same one; NULL when one of them is.
fn equal(a: &Value, b: &Value, loose: bool) -> Result<Value> {
    if loose {
        Ok(compare_loose(Op::Eq, a, b))
    } else {
        compare(Op::Eq, a, b)
    }
}

/// The values of a row as a key, each under its collation in `fold` (empty: BINARY all).
fn row_key(row: &[Value], fold: &[Collation]) -> Vec<HKey> {
    if fold.is_empty() {
        return row.iter().map(HKey::of).collect();
    }
    row.iter().zip(fold).map(|(v, f)| if *f == Collation::Binary { HKey::of(v) } else { user::hkey(*f, v.clone()) }).collect()
}

/// The number of rows LIMIT or OFFSET names; None for one that is negative. What can be made
/// an integer without a loss is taken (a text that is one, a REAL that is a whole number), as
/// in SQLite; anything else is a mismatch.
fn count_of(v: Value) -> Result<Option<usize>> {
    let whole = |f: f64| {
        let i = crate::value::real_to_int(f);
        (f == i as f64 && i > i64::MIN && i < i64::MAX).then_some(i)
    };
    let n = match v.numeric_type() {
        Value::Int(n) => Some(n),
        Value::Float(f) => whole(f),
        _ => None,
    };
    let n = n.ok_or_else(|| err("datatype mismatch"))?;
    Ok(usize::try_from(n).ok())
}

/// A row on its way through a recursive query with an ORDER BY: the next is the first in it.
struct Waiting<'o> {
    row: Row,
    seq: u64,
    order: &'o [POrder],
}

impl Ord for Waiting<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // (the heap gives its greatest first)
        self.order
            .iter()
            .map(|o| {
                let OrderKey::Out(i) = o.key else { return std::cmp::Ordering::Equal };
                cmp_sort(&other.row[i], &self.row[i], o.desc, o.nulls_first, o.fold)
            })
            .find(|c| *c != std::cmp::Ordering::Equal)
            .unwrap_or_else(|| other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for Waiting<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Waiting<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Waiting<'_> {}

/// A recursive query is stopped once it has made this many rows: it would take all of the
/// machine's memory next.
const RECURSION_ROWS: u64 = 50_000_000;

impl<'a> Ctx<'a> {
    pub fn new(db: &'a Database, st: &'a State, view: View<'a>, params: &'a [Value]) -> Self {
        Ctx { host: Some((db, st, view)), params, ..Ctx::bare() }
    }

    /// For the statements of a trigger.
    pub fn around(self, outer: Option<Outer<'a>>) -> Self {
        Ctx { outer, ..self }
    }

    /// The row around the statement: a trigger's, or none.
    pub fn root(&self) -> Env<'_> {
        Env { row: self.outer.as_ref().map_or(&[], |o| o.row), up: None }
    }

    pub fn db(&self) -> &'a Database {
        self.host.as_ref().expect("what reads the database is refused where there is none").0
    }

    pub fn st(&self) -> &'a State {
        self.host.as_ref().expect("what reads the database is refused where there is none").1
    }

    pub fn view(&self) -> View<'a> {
        self.host.as_ref().expect("what reads the database is refused where there is none").2
    }

    fn user_fn(&self, name: &str, nargs: usize) -> Option<ScalarFn> {
        self.host.as_ref().and_then(|(db, ..)| db.scalar_fn(name, nargs))
    }

    /// What a program gave for a call of `name` with so many arguments.
    fn given(&self, name: &str, nargs: usize) -> Option<Given> {
        self.host.as_ref().and_then(|(db, ..)| db.given_fn(name, nargs))
    }

    /// Whether a program gave anything of this name.
    fn has_fn(&self, name: &str) -> bool {
        self.host.as_ref().is_some_and(|(db, ..)| db.has_fn(name))
    }

    /// For an expression that reads its own row only: a CHECK, a generated column.
    pub fn bare() -> Ctx<'static> {
        Ctx {
            host: None,
            params: &[],
            made: OnceCell::new(),
            keeps: Cell::new(false),
            outer: None,
            results: RefCell::default(),
            sets: RefCell::default(),
            steps_of: RefCell::default(),
            next_plan: Cell::new(0),
            steps: RefCell::new(None),
            retrieval: RefCell::new(None),
            fallback: RefCell::new(None),
        }
    }

    /// The plan being bound depends on more than `MadeBy` says: it is for this time only.
    pub fn unkept(&self) {
        self.keeps.set(false);
    }

    fn note(&self, f: impl FnOnce() -> String) {
        if let Some(steps) = self.steps.borrow_mut().as_mut() {
            steps.push(f());
        }
    }

    pub fn is_true(&self, b: &B, env: &Env) -> Result<bool> {
        Ok(truth(&self.eval(b, env)?)? == Some(true))
    }

    /// The value bound to a parameter, as it is compared.
    fn param(&self, n: usize, a: As) -> &Value {
        let v = &self.params[n];
        if !a.changes(v) {
            return v;
        }
        let made = self.made.get_or_init(|| vec![OnceCell::new(); self.params.len() * As::ALL].into());
        made[n * As::ALL + a.at()].get_or_init(|| a.apply(v))
    }

    /// The value of `b` by reference: in place for a column or a literal, computed into `slot`
    /// otherwise.
    fn value<'v>(&'v self, b: &'v B, env: &'v Env<'v>, slot: &'v mut Option<Value>) -> Result<&'v Value> {
        Ok(match b {
            B::Lit(v) => v,
            B::Param(n, a) => self.param(*n, *a),
            B::Col(up, idx) => env.get(*up, *idx),
            _ => slot.insert(self.eval(b, env)?),
        })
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
            B::Param(n, a) => self.param(*n, *a).clone(),
            B::Col(up, idx) => env.get(*up, *idx).clone(),
            B::Win(_) => return Err(err("a window function outside its block")),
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
            B::Loose(op, l, r) => {
                let (mut a, mut b) = (None, None);
                compare_loose(*op, self.value(l, env, &mut a)?, self.value(r, env, &mut b)?)
            }
            B::Bin(op, l, r) => {
                let (mut a, mut b) = (None, None);
                arith(*op, self.value(l, env, &mut a)?, self.value(r, env, &mut b)?)?
            }
            B::IsNull(x, negated) => {
                let mut a = None;
                Value::Bool(self.value(x, env, &mut a)?.is_null() != *negated)
            }
            B::Is(l, r, negated, loose) => {
                let (mut a, mut b) = (None, None);
                let (a, b) = (self.value(l, env, &mut a)?, self.value(r, env, &mut b)?);
                let same = match (a.is_null(), b.is_null()) {
                    (false, false) => equal(a, b, *loose)? == Value::Bool(true),
                    (a, b) => a && b,
                };
                Value::Bool(same != *negated)
            }
            B::Fold(x) => self.eval(x, env)?.fold(),
            B::Key(x, c) => user::key(*c, self.eval(x, env)?),
            B::Collated(op, l, r, slot, loose) => {
                let (mut a, mut b) = (None, None);
                user::compare_by(*op, self.value(l, env, &mut a)?, self.value(r, env, &mut b)?, *slot, *loose)?
            }
            B::Conv(x, how) => how.apply(self.eval(x, env)?),
            B::InList(x, list, negated, loose) => {
                let mut a = None;
                let v = self.value(x, env, &mut a)?;
                if v.is_null() {
                    return Ok(if list.is_empty() { Value::Bool(*negated) } else { Value::Null });
                }
                let mut unknown = false;
                for item in list {
                    let mut b = None;
                    match equal(v, self.value(item, env, &mut b)?, *loose)? {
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
            B::InSub(xs, p, negated, how) => {
                let set = self.set_of(p, env, how)?;
                from_truth(self.is_in(xs, &set, env)?.map(|t| t != *negated))
            }
            B::Like(l) => {
                let (mut a, mut b, mut c) = (None, None, None);
                let (text, pattern) = (self.value(&l.text, env, &mut a)?, self.value(&l.pattern, env, &mut b)?);
                let escape = l.escape.as_ref().map(|e| self.value(e, env, &mut c)).transpose()?;
                if text.is_null() || pattern.is_null() || escape.is_some_and(Value::is_null) {
                    return Ok(Value::Null);
                }
                let (Some(t), Some(p)) = (super::eval::as_text(text), super::eval::as_text(pattern)) else {
                    return Err(err(format!("LIKE and GLOB compare texts, got {} and {}", text.type_name(), pattern.type_name())));
                };
                let hit = match l.kind {
                    LikeKind::Glob => glob(&t, &p),
                    LikeKind::Like => like(&t, &p, escape_char(escape)?, Case::Ascii),
                    LikeKind::ILike => like(&t, &p, escape_char(escape)?, Case::Every),
                };
                Value::Bool(hit != l.negated)
            }
            B::Case(op, whens, otherwise) => {
                let operand = op.as_ref().map(|(o, loose, convs)| Ok::<_, crate::error::Error>((self.eval(o, env)?, *loose, convs))).transpose()?;
                for (i, (w, t)) in whens.iter().enumerate() {
                    let hit = match &operand {
                        Some((o, loose, convs)) => {
                            let hit = match convs.get(i).copied().flatten() {
                                Some(how) => equal(&how.apply(o.clone()), &self.eval(w, env)?, *loose)?,
                                None => equal(o, &self.eval(w, env)?, *loose)?,
                            };
                            hit == Value::Bool(true)
                        }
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
            // only what is needed is computed: the first value there is, the branch that holds
            B::Func(Func::Coalesce, args) => {
                for a in args {
                    let v = self.eval(a, env)?;
                    if !v.is_null() {
                        return Ok(v);
                    }
                }
                Value::Null
            }
            B::Func(Func::Iif, args) => {
                for pair in args.chunks(2) {
                    if pair.len() == 1 {
                        return self.eval(&pair[0], env);
                    }
                    if self.is_true(&pair[0], env)? {
                        return self.eval(&pair[1], env);
                    }
                }
                Value::Null
            }
            B::Func(Func::JsonOutside, args) => match self.document(&args[0], env)? {
                (Value::Json(j), false) => Value::Text(json::text(&j)),
                (v, _) => v,
            },
            B::Func(f, args) => {
                let vals: Vec<Value> = args.iter().map(|a| self.eval(a, env)).collect::<Result<_>>()?;
                call(*f, &vals)?
            }
            B::User(f, args) => {
                let vals: Vec<Value> = args.iter().map(|a| self.eval(a, env)).collect::<Result<_>>()?;
                // (taken back or replaced while the statement runs: the one there is now)
                let run = f.1.upgrade().or_else(|| self.user_fn(&f.0, vals.len())).ok_or_else(|| err(format!("no such function: {}", f.0)))?;
                let call = || run(&vals);
                match &self.host {
                    Some((db, ..)) => super::inside(db, call),
                    None => call(),
                }
                .map_err(|e| err(format!("{}(): {}", f.0, e.said())))?
            }
            B::Exists(p) => Value::Bool(!self.run(p, env)?.is_empty()),
            B::Scalar(p, i) => {
                // (of several rows the first is meant, as in SQLite)
                self.run(p, env)?.first().map_or(Value::Null, |r| r[*i].clone())
            }
            B::Raise(kind, message) => {
                let text = match message {
                    Some(m) => plain_text(&self.eval(m, env)?).map_or_else(String::new, |t| t.into_owned()),
                    None => String::new(),
                };
                return Err(super::raise(*kind, text));
            }
        })
    }

    /// What a JSON function returns, and whether the document it is made from is a JSON value
    /// (not a text): then the result is one too.
    fn document(&self, b: &B, env: &Env) -> Result<(Value, bool)> {
        let B::Func(f, args) = b else {
            let v = self.eval(b, env)?;
            let json = matches!(v, Value::Json(_));
            return Ok((v, json));
        };
        if !f.of_document() {
            return Ok((self.eval(b, env)?, false));
        }
        let (first, json) = self.document(&args[0], env)?;
        let mut vals = Vec::with_capacity(args.len());
        vals.push(first);
        for a in &args[1..] {
            vals.push(self.eval(a, env)?);
        }
        Ok((call(*f, &vals)?, json))
    }

    /// The rows a subquery returns, to look values up in, collated and converted as `how` says.
    fn set_of(&self, p: &Arc<Plan>, env: &Env, how: &[(Collation, Option<Conv>)]) -> Result<Rc<SubSet>> {
        if p.once() {
            if let Some(s) = self.sets.borrow().get(&p.id) {
                return Ok(s.clone());
            }
        }
        let rows = self.run(p, env)?;
        let mut set = SubSet { one: HashSet::new(), many: HashSet::new(), nulls: Vec::new() };
        let fold: Vec<Collation> = how.iter().map(|h| h.0).collect();
        let single = fold.len() == 1;
        if single {
            set.one.reserve(rows.len());
        }
        let converts = how.iter().any(|h| h.1.is_some());
        for r in rows.iter() {
            let converted: Row;
            let r = if converts {
                converted = r.iter().zip(how).map(|(v, h)| h.1.map_or_else(|| v.clone(), |c| c.apply(v.clone()))).collect();
                &converted
            } else {
                r
            };
            if single && fold[0] == Collation::Binary && !r[0].is_null() {
                set.one.insert(HKey::of(&r[0]));
                continue;
            }
            let mut key = row_key(r, &fold);
            if r.iter().any(Value::is_null) {
                // (one such row of one column says all there is to say)
                if !single || set.nulls.is_empty() {
                    set.nulls.push(key);
                }
            } else if single {
                set.one.insert(key.pop().expect("one column"));
            } else {
                set.many.insert(key);
            }
        }
        let out = Rc::new(set);
        if p.once() {
            self.sets.borrow_mut().insert(p.id, out.clone());
        }
        Ok(out)
    }

    /// Whether the values are one of the set's rows; None when a NULL leaves it open.
    fn is_in(&self, xs: &[B], set: &SubSet, env: &Env) -> Result<Option<bool>> {
        if let [x] = xs {
            if set.one.is_empty() && set.nulls.is_empty() {
                return Ok(Some(false));
            }
            let Some(k) = self.hkey(x, env)? else { return Ok(None) };
            return Ok(if set.one.contains(&k) {
                Some(true)
            } else if set.nulls.is_empty() {
                Some(false)
            } else {
                None
            });
        }
        let key: Vec<HKey> = xs.iter().map(|x| Ok(self.hkey(x, env)?.unwrap_or(HKey::Null))).collect::<Result<_>>()?;
        // a row is ruled out by one value that differs
        let open = |row: &Vec<HKey>| row.iter().zip(&key).all(|(a, b)| a == b || *a == HKey::Null || *b == HKey::Null);
        let known = !key.contains(&HKey::Null);
        if known && set.many.contains(&key) {
            return Ok(Some(true));
        }
        Ok(if set.nulls.iter().any(open) || (!known && set.many.iter().any(open)) { None } else { Some(false) })
    }

    /// The rows a LIMIT keeps (None: all) and those an OFFSET drops.
    fn limits(&self, p: &Plan, env: &Env) -> Result<(Option<usize>, usize)> {
        let limit = match &p.limit {
            Some(b) => count_of(self.eval(b, env)?)?,
            None => None,
        };
        let offset = match &p.offset {
            Some(b) => count_of(self.eval(b, env)?)?.unwrap_or(0),
            None => 0,
        };
        Ok((limit, offset))
    }

    /// The rows of a bound query; `env` is the row it is evaluated in. A query that reads
    /// nothing from outside runs once per statement.
    pub fn run(&self, p: &Arc<Plan>, env: &Env) -> Result<Rc<Vec<Row>>> {
        if p.once() {
            if let Some(r) = self.results.borrow().get(&p.id) {
                return Ok(r.clone());
            }
        }
        let rows = if let PBody::Recursive(_) = p.body {
            let mut rows = Vec::new();
            self.stream(p, env, &mut |row| {
                rows.push(row.clone());
                Ok(true)
            })?;
            rows
        } else {
            let (limit, offset) = self.limits(p, env)?;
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
                                acc.then_with(|| cmp_sort(&a[i], &b[i], o.desc, o.nulls_first, o.fold))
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
            rows
        };
        let out = Rc::new(rows);
        if p.once() {
            self.results.borrow_mut().insert(p.id, out.clone());
        }
        Ok(out)
    }

    /// Call `f` with the rows of a query until it returns false. A recursive query goes no
    /// further than that, so one without an end can be read from.
    fn stream(&self, p: &Arc<Plan>, env: &Env, f: &mut dyn FnMut(&Row) -> Result<bool>) -> Result<()> {
        let PBody::Recursive(r) = &p.body else {
            for row in self.run(p, env)?.iter() {
                if !f(row)? {
                    break;
                }
            }
            return Ok(());
        };
        let (limit, mut offset) = self.limits(p, env)?;
        let mut left = limit.unwrap_or(usize::MAX);
        if left == 0 {
            return Ok(());
        }
        let mut seen: HashSet<Vec<HKey>> = HashSet::new();
        let mut made = 0u64;
        let mut new = |rows: Vec<Row>| -> Result<Vec<Row>> {
            made += rows.len() as u64;
            if made > RECURSION_ROWS {
                return Err(err(format!("a recursive query has made more than {RECURSION_ROWS} rows; does it end? (a condition in its recursive part, UNION instead of UNION ALL, or a LIMIT ends it)")));
            }
            Ok(if r.distinct { rows.into_iter().filter(|row| seen.insert(row_key(row, &r.fold))).collect() } else { rows })
        };
        // whether to go on after this row
        let mut out = |row: &Row| -> Result<bool> {
            if offset > 0 {
                offset -= 1;
                return Ok(true);
            }
            left -= 1;
            Ok(f(row)? && left > 0)
        };
        let step = |rows: Vec<Row>| -> Result<Vec<Row>> {
            let before = self.steps_of.borrow_mut().insert(r.id, Rc::new(rows));
            let mut next = Vec::new();
            for b in &r.step {
                next.extend(self.run_body(b, env)?);
            }
            let mut steps = self.steps_of.borrow_mut();
            match before {
                Some(b) => steps.insert(r.id, b),
                None => steps.remove(&r.id),
            };
            Ok(next)
        };
        let mut first = Vec::new();
        for b in &r.first {
            first.extend(self.run_body(b, env)?);
        }
        let mut rows = new(first)?;
        if p.order.is_empty() {
            while !rows.is_empty() {
                for row in &rows {
                    super::row_read()?;
                    if !out(row)? {
                        return Ok(());
                    }
                }
                rows = new(step(rows)?)?;
            }
            return Ok(());
        }
        // with an ORDER BY the rows go on one by one, always the first of those there are
        let mut seq = 0;
        let mut heap = BinaryHeap::new();
        loop {
            for row in rows {
                seq += 1;
                heap.push(Waiting { row, seq, order: &p.order });
            }
            let Some(next) = heap.pop() else { return Ok(()) };
            super::row_read()?;
            if !out(&next.row)? {
                return Ok(());
            }
            rows = new(step(vec![next.row])?)?;
        }
    }

    /// The rows of a query without its ORDER BY.
    fn run_body(&self, body: &PBody, env: &Env) -> Result<Vec<Row>> {
        self.run_part(body, env, None)
    }

    /// The rows of a query, or of the left side of a set operation, whose collations `whole`
    /// then are: SQLite compares the rows of all the set operations in a row with those of
    /// the last one, so `SELECT 'a' UNION SELECT 'A' UNION SELECT 'b' COLLATE NOCASE` has
    /// one row for 'a' and 'A'.
    fn run_part(&self, body: &PBody, env: &Env, whole: Option<&[Collation]>) -> Result<Vec<Row>> {
        match body {
            PBody::Select(s) => Ok(self.run_select(s, env, None, 0)?.0),
            PBody::Values(rows) => rows.iter().map(|r| r.iter().map(|b| self.eval(b, env)).collect()).collect(),
            PBody::Recursive(_) => Err(err("a recursive query inside a set operation")),
            PBody::Set(op, all, l, r, fold) => {
                let fold = whole.unwrap_or(fold);
                let left = self.run_part(l, env, Some(fold))?;
                let right = self.run_body(r, env)?;
                if *op == SetOp::Union && *all {
                    return Ok(left.into_iter().chain(right).collect());
                }
                // Of rows that are equal (1 and 1.0, or texts that differ in case only under
                // NOCASE) the one SQLite gives stays: the first one of a side, and of the two
                // sides of a UNION the right one's. (SQLite up to 3.49 gave the last one of a
                // side where the query had no ORDER BY.) The rows keep the order they came in.
                use std::collections::hash_map::Entry;
                let mut at: HashMap<Vec<HKey>, (usize, bool)> = HashMap::new();
                let mut out = Vec::new();
                let mut keep = |row: Row, right: bool| match at.entry(row_key(&row, fold)) {
                    Entry::Vacant(e) => {
                        e.insert((out.len(), right));
                        out.push(row);
                    }
                    Entry::Occupied(mut e) => {
                        if right && !e.get().1 {
                            *e.get_mut() = (e.get().0, true);
                            out[e.get().0] = row;
                        }
                    }
                };
                match op {
                    SetOp::Union => {
                        left.into_iter().for_each(|row| keep(row, false));
                        right.into_iter().for_each(|row| keep(row, true));
                    }
                    SetOp::Except | SetOp::Intersect => {
                        let other: HashSet<Vec<HKey>> = right.iter().map(|r| row_key(r, fold)).collect();
                        for row in left {
                            if other.contains(&row_key(&row, fold)) == (*op == SetOp::Intersect) {
                                keep(row, false);
                            }
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    /// The rows with the results of the block's window functions behind their values.
    fn windows(&self, wins: &[PWin], mut rows: Vec<Row>, env: &Env) -> Result<Vec<Row>> {
        let n = rows.len();
        let mut results: Vec<Vec<Value>> = Vec::with_capacity(wins.len());
        // the rows' order by partition and ORDER BY, kept for the next function over the same window
        let mut last: Option<(usize, Vec<usize>, Vec<u32>, Vec<Row>)> = None;
        let alike = |a: &PWin, b: &PWin| {
            a.partition.len() == b.partition.len()
                && a.order.len() == b.order.len()
                && a.partition.iter().zip(&b.partition).all(|((x, f), (y, g))| f == g && x.same(y))
                && a.order.iter().zip(&b.order).all(|(x, y)| (x.desc, x.nulls_first, x.fold) == (y.desc, y.nulls_first, y.fold) && x.b.same(&y.b))
        };
        for (wi, w) in wins.iter().enumerate() {
            let at = |i: usize| Env { row: &rows[i], up: Some(env) };
            if !last.as_ref().is_some_and(|(of, ..)| alike(&wins[*of], w)) {
                let mut numbers: HashMap<Vec<HKey>, u32> = HashMap::new();
                let mut part = Vec::with_capacity(n);
                let mut keys: Vec<Row> = Vec::with_capacity(n);
                for i in 0..n {
                    let e = at(i);
                    let mut k = Vec::with_capacity(w.partition.len());
                    for (b, fold) in &w.partition {
                        k.push(user::hkey(*fold, self.eval(b, &e)?));
                    }
                    let next = numbers.len() as u32;
                    part.push(*numbers.entry(k).or_insert(next));
                    keys.push(w.order.iter().map(|o| self.eval(&o.b, &e)).collect::<Result<_>>()?);
                }
                let mut order: Vec<usize> = (0..n).collect();
                order.sort_by(|&a, &b| part[a].cmp(&part[b]).then_with(|| cmp_by(&keys[a], &keys[b], &w.order)));
                self.note(|| format!("window: {n} row(s) in {} partition(s) sorted by {} key(s)", numbers.len(), w.order.len()));
                last = Some((wi, order, part, keys));
            }
            let (_, order, part, keys) = last.as_ref().expect("set above");
            let mut args: Vec<Row> = Vec::with_capacity(n);
            let mut pass: Vec<bool> = Vec::new();
            for i in 0..n {
                let e = at(i);
                args.push(w.args.iter().map(|a| self.eval(a, &e)).collect::<Result<_>>()?);
                if let Some(f) = &w.filter {
                    pass.push(self.is_true(f, &e)?);
                }
            }
            let frame = window::distances(w.frame.map(&mut |b| self.eval(b, env))?)?;
            let mut out = vec![Value::Null; n];
            let mut from = 0;
            while from < n {
                let to = from + order[from..].iter().take_while(|&&i| part[i] == part[order[from]]).count();
                let these = &order[from..to];
                let (mut group, mut starts) = (Vec::with_capacity(these.len()), vec![]);
                for (k, &i) in these.iter().enumerate() {
                    if k == 0 || cmp_by(&keys[these[k - 1]], &keys[i], &w.order) != std::cmp::Ordering::Equal {
                        starts.push(k);
                    }
                    group.push(starts.len() - 1);
                }
                starts.push(these.len());
                let p = window::Partition {
                    args: these.iter().map(|&i| args[i].as_slice()).collect(),
                    pass: if pass.is_empty() { Vec::new() } else { these.iter().map(|&i| pass[i]).collect() },
                    keys: if w.order.is_empty() { Vec::new() } else { these.iter().map(|&i| &keys[i][0]).collect() },
                    desc: w.order.first().is_some_and(|o| o.desc),
                    group,
                    starts,
                };
                let values = match &w.user {
                    Some(agg) => window::compute_user(agg, &p, &frame)?,
                    None => window::compute(w.func, &p, &frame)?,
                };
                for (v, &i) in values.into_iter().zip(these) {
                    out[i] = v;
                }
                from = to;
            }
            results.push(out);
        }
        for r in results {
            rows.iter_mut().zip(r).for_each(|(row, v)| row.push(v));
        }
        Ok(rows)
    }

    /// One block: join, group, project, order. `fetch` is the number of rows the query
    /// around it will keep (the k of a retrieval).
    ///
    /// A block that orders its rows reads its first table in that order where a key gives
    /// it, and then stops at `fetch` (see `along`). Whichever way it reads the rows of one
    /// table, those with the same ORDER BY values come out by primary key (the greater first
    /// when the last ORDER BY key is DESC): the answer does not depend on the path taken, so
    /// the paths can be chosen by what they cost, and a page of a paged query never repeats
    /// or misses a row. The rows of a table go straight from the scan through the items
    /// joined to it (`join`) into the grouping or the projection, without being collected.
    ///
    /// `fetch` counts the `offset` rows the query around the block drops from the front. Where
    /// the rows are read in their final order the block drops them itself, without projecting
    /// them and, when no condition has to be checked on them, without reading them: it returns
    /// how many it has passed over.
    fn run_select(&self, s: &PSelect, env: &Env, fetch: Option<usize>, offset: usize) -> Result<(Vec<Row>, usize)> {
        let mut passed = 0;
        let plain = s.group.is_none() && s.wins.is_empty() && !s.distinct && s.order.is_empty();
        // rows that are ordered, and not made distinct first: only the first `fetch` matter
        let top = if s.distinct || s.order.is_empty() { None } else { fetch };
        // `SELECT count(*) FROM t`: the number is kept
        if let (Some(g), [src], true) = (&s.group, &s.sources[..], s.conj.is_empty() && s.wins.is_empty() && s.order.is_empty() && !s.distinct) {
            let counts = |a: &PAgg| matches!(a.kind, AggKind::CountStar) && a.filter.is_none() && a.order.is_empty();
            if let (PKind::Table(def), true) = (&src.kind, g.keys.is_empty() && g.bare.is_empty() && g.aggs.iter().all(counts)) {
                let n = self.view().rows(def.id);
                self.note(|| format!("{}: the table knows how many rows it has ({n})", src.name));
                let row = vec![Value::Int(n as i64); g.aggs.len()];
                let inside = Env { row: &row, up: Some(env) };
                if let Some(h) = &g.having {
                    if !self.is_true(h, &inside)? {
                        return Ok((Vec::new(), 0));
                    }
                }
                let mut out = Gather::new(s);
                let kept = out.make(self, &row, env, &[])?;
                out.push(kept);
                return Ok((out.finish(), 0));
            }
        }
        let chosen;
        let items: &[usize] = if s.sources.len() == 1 {
            &[0]
        } else {
            chosen = self.item_order(s, env, fetch)?;
            &chosen
        };
        let lead = items.first().map(|&j| (j, &s.sources[j])).filter(|(_, src)| src.join == Join::Inner && s.retrieve.is_none());
        let mut taker = Taker {
            grouper: s.group.as_ref().map(Grouper::new),
            held: if s.group.is_none() && !s.wins.is_empty() { Some(Vec::new()) } else { None },
            out: Gather::new(s),
            skip: 0,
            stop: None,
            whole: plain,
            sorted: 0,
            hits: 0,
        };
        if let Some((first, src, def)) = lead.and_then(|(j, src)| if let PKind::Table(def) = &src.kind { Some((j, src, def)) } else { None }) {
            let blank = vec![Value::Null; s.width];
            // the key's values were bound inside this block: they are read from a row of it
            // (none of its columns), not from the block around it
            let inside = Env { row: &blank, up: Some(env) };
            let bit = 1u64 << first;
            let mut any = true;
            for c in s.conj.iter().filter(|c| c.mask == 0 && c.wait == 0) {
                any &= self.is_true(&c.e, &inside)?;
            }
            let pushed: Vec<&Conj> = s.conj.iter().filter(|c| c.mask == bit && c.wait & !bit == 0).collect();
            let mut stages = if items.len() == 1 {
                Vec::new()
            } else {
                let mut applied: Vec<bool> = s.conj.iter().map(|c| c.mask & !bit == 0 && c.wait & !bit == 0).collect();
                let all: Vec<usize> = (0..s.conj.len()).collect();
                self.stages(s, &items[1..], bit, &all, &mut applied, if pushed.is_empty() { Some(self.view().rows(def.id)) } else { None })
            };
            let alone = stages.is_empty();
            if any {
                // (the rows of a right side without a partner come last, whatever their order)
                let ordered = s.group.is_none() && s.wins.is_empty() && !s.distinct && !s.order.is_empty() && !stages.iter().any(|st| st.keeps_right());
                let tie_desc = ordered && s.order.last().is_some_and(|o| o.desc);
                // the ORDER BY keys that are columns of the table
                let okeys: Vec<Option<OKey>> = if ordered {
                    s.order
                        .iter()
                        .map(|o| {
                            let b = match &o.key {
                                OrderKey::Out(i) => &s.items[*i],
                                OrderKey::Expr(b) => b,
                            };
                            // (no key is in the order of RTRIM or a program's collation)
                            let known = (src.parts().is_some() || matches!(b, B::Col(0, _))) && matches!(o.fold, Collation::Binary | Collation::NoCase);
                            known.then_some(OKey { b, desc: o.desc, nulls_first: o.nulls_first, fold: o.fold == Collation::NoCase })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                // a column every row of the answer has the same value in, and one none of them has NULL in
                let fixed = |col: u32| pushed.iter().flat_map(|c| c.keys.iter()).any(|k| k.at == (first, col) && k.op == Op::Eq && k.mask == 0 && !k.fold);
                let never_null = |col: u32| {
                    (col < EXPR && def.columns.get(col as usize).is_none_or(|c| c.not_null))
                        || def.pk.contains(&col)
                        || pushed.iter().any(|c| c.keys.iter().any(|k| k.at == (first, col) && !k.nulls) || c.inlist.iter().any(|i| i.at == (first, col)))
                };
                let order_of = |index: Option<&IndexDef>, cols: &[u32], eq: usize, open: bool| -> Along {
                    if ordered {
                        along(def, src.off, alone, index, cols, eq, open, &okeys, tie_desc, &fixed, &never_null)
                    } else {
                        Along::default()
                    }
                };
                let likes = |p: &Path<'_>| order_of(p.index, &p.cols, p.eq.len(), matches!(p.tail, Tail::None)).full;
                let path = find_path(self, def, src, first, &pushed, 0, if ordered { Some(&likes) } else { None });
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
                        // table is read instead. (Not so where the entries hold all that is read.)
                        let used = &src.used[..def.columns.len().min(src.used.len())];
                        if ordered && whole.sorted == 0 {
                            let mut best: Option<(&IndexDef, Along, bool)> = None;
                            for ix in def.indexes.iter().filter(|ix| holds_all(self, def, ix, src, first, &pushed)) {
                                let a = order_of(Some(ix), &ix.columns, 0, true);
                                let covers = a.full && def.covered(ix, used).is_some();
                                if a.sorted > 0 && (covers || fetch.is_some()) && best.as_ref().is_none_or(|(_, b, c)| (covers, a.full, a.sorted) > (*c, b.full, b.sorted)) {
                                    best = Some((ix, a, covers));
                                }
                            }
                            let limit = self.view().rows(def.id) / WALK_SHARE + WALK_FLOOR;
                            if let Some((ix, a, covers)) = best.filter(|(_, _, covers)| *covers || fetch.is_some_and(|n| n as u64 <= limit)) {
                                let mut ranges = if a.nulls_apart { nulls_last(&[]) } else { vec![(Vec::new(), vec![K_END])] };
                                if a.rev {
                                    ranges.reverse();
                                }
                                walk = Some(Scan { index: Some(ix), ranges: Some(ranges), along: a, budget: (!covers).then_some(limit), via: Via::IndexOrder });
                            }
                        }
                        // Where the order of the rows says nothing, the smallest index that holds
                        // all that is read stands for the table.
                        let anyhow = s.group.as_ref().is_some_and(|g| {
                            g.keys.is_empty() && g.bare.is_empty() && g.aggs.iter().all(|a| a.order.is_empty() && matches!(a.kind, AggKind::CountStar | AggKind::Count | AggKind::Sum | AggKind::Total | AggKind::Avg | AggKind::Min | AggKind::Max))
                        });
                        if anyhow {
                            let size = |ix: &IndexDef| self.view().bytes(def.id, Some(ix.id));
                            let small = def.indexes.iter().filter(|ix| ix.columns.iter().all(|c| *c < EXPR) && holds_all(self, def, ix, src, first, &pushed) && def.covered(ix, used).is_some()).min_by_key(|ix| size(ix));
                            if let Some(ix) = small.filter(|ix| size(ix) < self.view().bytes(def.id, None)) {
                                walk = Some(Scan { index: Some(ix), ranges: Some(vec![(Vec::new(), vec![K_END])]), along: Along::default(), budget: None, via: Via::IndexAlone });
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
                    let out = &mut taker.out;
                    // what is left to sort ends its ties by primary key. Rows of the table
                    // itself arrive by it, and when they arrived says which is first; the
                    // rows of an index bring their keys along. (Rows of a join are told apart
                    // by when they came.)
                    out.by_key = alone && ordered && !a.full && scan.index.is_some();
                    out.tie_desc = alone && ordered && if scan.index.is_some() { tie_desc } else { a.rev != tie_desc };
                    out.keep = if ordered && !a.full { top } else { None };
                    out.in_order = ordered && a.full;
                    // rows that arrive in their final order: the first `offset` are not wanted
                    let over = if (plain || a.full) && taker.grouper.is_none() { offset } else { 0 };
                    let mut skip_entries = if pushed.is_empty() && alone { over } else { 0 };
                    taker.skip = over - skip_entries;
                    taker.stop = if plain || (ordered && a.sorted > 0) { fetch.map(|n| n - over.min(n)) } else { None };
                    (taker.whole, taker.sorted, taker.hits) = (plain || a.full, a.sorted, 0);
                    let eager = taker.stop.is_some();
                    self.note(|| {
                        let how = match (&scan.via, &path, scan.index) {
                            (Via::Path, Some(p), _) => format!("read by {}", path_name(def, p)),
                            (Via::IndexOrder, _, Some(ix)) => format!("read in the order of index {}", ix.name),
                            (Via::IndexAlone, _, Some(ix)) => format!("full scan of index {} ({} rows)", ix.name, self.view().rows(def.id)),
                            (Via::TableOrder, ..) => format!("read in the order of the {}", if def.pk.is_empty() { "row number" } else { "primary key" }),
                            _ => format!("full scan ({} rows)", self.view().rows(def.id)),
                        };
                        // (the direction is said where it gives the order; all of a table is also
                        // read from its end, for the rows that are equal in a descending sort)
                        let covers = scan.index.is_some_and(|ix| def.covered(ix, &src.used[..def.columns.len().min(src.used.len())]).is_some());
                        format!("{}: {how}{}{}", src.name, if a.rev && a.sorted > 0 { ", from the last entry down" } else { "" }, if covers { ", without the table" } else { "" })
                    });
                    let (mut read, mut gave_up, mut enough) = (0u64, false, false);
                    let wanted = fetch.unwrap_or(0) as u64;
                    // the block's row, where other items stand beside the table's values
                    let mut wide = if alone { Vec::new() } else { blank.clone() };
                    let places = src.off..src.off + src.width;
                    self.table_rows_dir(def, src, scan.index, scan.ranges.as_deref(), a.rev, &mut skip_entries, &mut |key, row| {
                        if let Some(limit) = scan.budget {
                            // Over the limit, or on the way there: the rows found so far say
                            // how many entries the others will take (none found in `read`
                            // entries is taken for one in twice as many).
                            if read >= limit || (read >= WALK_FLOOR && read % 64 == 0 && wanted * read * 2 / (taker.hits * 2).max(1) > limit) {
                                gave_up = true;
                                return Ok(false);
                            }
                        }
                        read += 1;
                        if alone {
                            let e = Env { row, up: Some(env) };
                            for c in &pushed {
                                if !self.is_true(&c.e, &e)? {
                                    return Ok(true);
                                }
                            }
                            enough = !taker.take(self, row, env, key)?;
                            return Ok(!enough);
                        }
                        wide[places.clone()].swap_with_slice(row);
                        let go = (|| {
                            let e = Env { row: &wide, up: Some(env) };
                            for c in &pushed {
                                if !self.is_true(&c.e, &e)? {
                                    return Ok(true);
                                }
                            }
                            self.push(&mut stages, &mut wide, env, eager, &mut |row| taker.take(self, row, env, &[]))
                        })();
                        wide[places.clone()].swap_with_slice(row);
                        enough = !*go.as_ref().unwrap_or(&true);
                        go
                    })?;
                    let hits = taker.hits;
                    if gave_up {
                        self.note(|| format!("{}: given up after {read} entries (only {hits} row(s) of {wanted} found): too few rows pass the conditions for this to be the cheaper way", src.name));
                        taker.out.restart();
                        stages.iter_mut().for_each(|st| st.restart());
                        continue;
                    }
                    if !enough && !alone {
                        self.finish(&mut stages, &mut wide, env, eager, &mut |row| taker.take(self, row, env, &[]))?;
                    }
                    self.tell(&mut stages);
                    passed = over - skip_entries - taker.skip;
                    if ordered && a.sorted > 0 {
                        self.note(|| {
                            if a.full {
                                let over = if passed > 0 { format!("{passed} passed over, ") } else { String::new() };
                                format!("{}: the rows come in the order asked for: {over}{} read, nothing to sort", src.name, read - (if pushed.is_empty() && alone { 0 } else { passed as u64 }))
                            } else {
                                format!("{}: the rows come ordered by the first {} of {} ORDER BY key(s): {} read", src.name, a.sorted, s.order.len(), read)
                            }
                        });
                    }
                    break;
                }
            } else {
                // no row of the first item passes; those of a right side may be there all the same
                let mut row = blank.clone();
                self.finish(&mut stages, &mut row, env, false, &mut |row| taker.take(self, row, env, &[]))?;
            }
        } else {
            taker.out.keep = if taker.grouper.is_none() && taker.held.is_none() { top } else { None };
            taker.stop = if plain { fetch } else { None };
            let eager = taker.stop.is_some();
            if s.sources.is_empty() {
                let mut row = Row::new();
                let mut pass = true;
                for c in &s.conj {
                    pass = pass && self.is_true(&c.e, &Env { row: &row, up: Some(env) })?;
                }
                if pass {
                    taker.take(self, &mut row, env, &[])?;
                }
            } else {
                self.join(s, items, env, fetch, eager, &mut |row| taker.take(self, row, env, &[]))?;
            }
        }
        let Taker { grouper, held, mut out, .. } = taker;
        // the groups, and the rows of a block with window functions, are projected now
        let rows = match grouper {
            Some(g) => Some(g.finish(self, env)?),
            None => held,
        };
        if let Some(rows) = rows {
            let rows = if s.wins.is_empty() { rows } else { self.windows(&s.wins, rows, env)? };
            out.keep = top;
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

    /// The key ranges a path covers for the values in `env`: None if a value does not fit the
    /// key (read everything and compare row by row), an empty list if nothing can match.
    fn resolve(&self, def: &TableDef, path: &Path<'_>, env: &Env) -> Result<Option<Vec<(Vec<u8>, Vec<u8>)>>> {
        let ty = |i: usize| def.key_type(path.cols[i]);
        let how = |i: usize| def.key_as(path.cols[i]);
        let mut prefix = Vec::new();
        for (i, (b, nulls)) in path.eq.iter().enumerate() {
            match key_at(self.eval(b, env)?, ty(i)) {
                KeyAt::Null if *nulls => prefix.push(K_NULL),
                KeyAt::At(v) => encode_key_as(&v, how(i), &mut prefix)?,
                KeyAt::Unknown => return Ok(None),
                // (no value of the column is equal to it)
                _ => return Ok(Some(Vec::new())),
            }
        }
        let with = |prefix: &[u8], tag: u8| [prefix, &[tag]].concat();
        let next = path.eq.len();
        Ok(Some(match &path.tail {
            Tail::None => vec![(prefix.clone(), with(&prefix, K_END))],
            Tail::In(vals) => {
                let mut keys = BTreeSet::new();
                for b in vals.iter() {
                    match key_at(self.eval(b, env)?, ty(next)) {
                        KeyAt::At(v) => {
                            let mut k = prefix.clone();
                            encode_key_as(&v, how(next), &mut k)?;
                            keys.insert(k);
                        }
                        KeyAt::Unknown => return Ok(None),
                        _ => {}
                    }
                }
                keys.into_iter().map(|k| (k.clone(), with(&k, K_END))).collect()
            }
            Tail::Range(lo, hi) => {
                let mut from = prefix.clone();
                if let Some((b, inclusive)) = lo {
                    match key_at(self.eval(b, env)?, ty(next)) {
                        KeyAt::At(v) => {
                            encode_key_as(&v, how(next), &mut from)?;
                            if !inclusive {
                                from.push(K_END);
                            }
                        }
                        KeyAt::Before(v) => encode_key_as(&v, how(next), &mut from)?,
                        KeyAt::First => from.push(K_NOT_NULL),
                        KeyAt::Unknown => return Ok(None),
                        KeyAt::Null | KeyAt::Last => return Ok(Some(Vec::new())),
                    }
                }
                let mut to = prefix.clone();
                match hi {
                    Some((b, inclusive)) => match key_at(self.eval(b, env)?, ty(next)) {
                        KeyAt::At(v) => {
                            encode_key_as(&v, how(next), &mut to)?;
                            if *inclusive {
                                to.push(K_END);
                            }
                        }
                        KeyAt::Before(v) => encode_key_as(&v, how(next), &mut to)?,
                        KeyAt::Last => to.push(K_END),
                        KeyAt::Unknown => return Ok(None),
                        KeyAt::Null | KeyAt::First => return Ok(Some(Vec::new())),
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
        let mut reader = Reader::new(def, src, index);
        let Some(ranges) = ranges else {
            // (all of the table, whatever index was thought of)
            reader.index = None;
            return self.read(&mut reader, Bound::Unbounded, Bound::Unbounded, rev, skip, f).map(|_| ());
        };
        for (lo, hi) in ranges {
            if !self.read(&mut reader, Bound::Included(lo), Bound::Excluded(hi), rev, skip, f)? {
                break;
            }
        }
        Ok(())
    }

    /// Call `f` with each row between two keys, until it returns false (then this does).
    fn read(&self, rd: &mut Reader<'_>, lo: Bound<&[u8]>, hi: Bound<&[u8]>, rev: bool, skip: &mut usize, f: &mut dyn FnMut(&[u8], &mut Row) -> Result<bool>) -> Result<bool> {
        let Reader { def, index, used, cover, buf } = rd;
        let n = def.columns.len();
        let width = row_width(def);
        let mut go = true;
        let Some(ix) = *index else {
            self.view().scan_dir(def.id, lo, hi, rev, &mut |k, r| {
                if *skip > 0 {
                    *skip -= 1;
                    return Ok(true);
                }
                super::row_read()?;
                whole(buf, width);
                def.decode_over(&r, used, buf)?;
                if width > n {
                    buf[n] = key_int(k).map_or(Value::Null, Value::Int);
                }
                go = f(k, buf)?;
                Ok(go)
            })?;
            return Ok(go);
        };
        self.view().index_scan_dir(def.id, ix.id, lo, hi, rev, &mut |k| {
            if *skip > 0 {
                *skip -= 1;
                return Ok(true);
            }
            super::row_read()?;
            whole(buf, width);
            let pk = &k[key_prefix_len(k, ix.columns.len())..];
            let corrupt = |why: &str| crate::error::Error::Corrupt(format!("index {}", ix.name), why.into());
            match cover {
                Some(places) => {
                    let mut at = 0;
                    for place in places {
                        match place {
                            Some(c) => buf[*c] = key_value_at(k, &mut at).ok_or_else(|| corrupt("an entry does not decode"))?,
                            None => at += key_prefix_len(&k[at..], 1),
                        }
                    }
                }
                None => {
                    // the row where it lies: only the columns that are read are decoded
                    self.view().with(def.id, pk, |r| def.decode_over(&r, used, buf))?.ok_or_else(|| corrupt("an entry without its row"))?;
                    if width > n {
                        buf[n] = key_int(pk).map_or(Value::Null, Value::Int);
                    }
                }
            }
            go = f(pk, buf)?;
            Ok(go)
        })?;
        Ok(go)
    }

    /// The row with this primary key, into the reader's buffer; whether there is one.
    fn read_one(&self, rd: &mut Reader<'_>, key: &[u8]) -> Result<bool> {
        let Reader { def, used, buf, .. } = rd;
        super::row_read()?;
        whole(buf, row_width(def));
        if self.view().with(def.id, key, |r| def.decode_over(&r, used, buf))?.is_none() {
            return Ok(false);
        }
        if def.pk.is_empty() {
            buf[def.columns.len()] = key_int(key).map_or(Value::Null, Value::Int);
        }
        Ok(true)
    }

    // ---- retrieval ----

    /// A condition on the retrieval's attributes (for an index over a table: its FILTER
    /// columns and its tenant column) as a column filter, if it has that shape.
    fn as_filter(&self, b: &B, s: &PSelect, env: &Env) -> Result<Option<Filter>> {
        let Some(r) = &s.retrieve else { return Ok(None) };
        let schema = &self.st().space(r.space)?.schema;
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
            B::InList(x, list, negated, _) => {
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
            B::InList(x, list, false, _) => {
                let Some(kind) = id_col(x) else { return Ok(None) };
                if list.iter().any(|i| mask_of(i, &s.sources) != 0) {
                    return Ok(None);
                }
                for item in list {
                    text(self.eval(item, &e)?, &mut ids)?;
                }
                kind
            }
            B::InSub(x, p, false, ..) if x.len() == 1 => {
                let Some(kind) = id_col(&x[0]) else { return Ok(None) };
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
        let can_embed = declared.is_some_and(|m| self.db().embedder(m).is_some());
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
                match self.db().embed_query(m, sp.schema.dim, text)? {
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
                        KeyVal::Val(v) => encode_key_as(&v, table.key_as(c), &mut key)?,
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
        let conjs: Vec<Conj> = local.iter().map(|&ci| conj_of(s.conj[ci].e.clone(), std::slice::from_ref(&src))).collect();
        let conjs: Vec<&Conj> = conjs.iter().collect();
        // a key range from the conditions, or one range per tuple when an index starts with
        // the tied columns and the tuples are few
        let path = find_path(self, table, &src, 0, &conjs, 0, None);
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
            let by = if !hidden && starts(&table.pk) { Some(None) } else { table.indexes.iter().find(|ix| starts(&ix.columns) && holds_all(self, table, ix, &src, 0, &conjs)).map(Some) };
            if let (Some(ix), true) = (by, !cols.is_empty() && (tuples.len() as u64).saturating_mul(16) <= self.view().base.rows(table.id)) {
                let mut keys = BTreeSet::new();
                let mut exact = true;
                'tuples: for t in tuples {
                    let mut key = Vec::new();
                    for (v, &c) in t.iter().zip(cols) {
                        match key_value(v.clone(), table.columns[c].ty) {
                            KeyVal::Val(v) => encode_key_as(&v, table.key_as(c as u32), &mut key)?,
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
        let committed = Ctx::new(self.db(), self.st(), View { base: self.view().base, overlay: None }, self.params);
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
        let sp = self.st().space(r.space)?;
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
                Join::Inner => inner |= 1 << j,
                // (RIGHT and FULL were refused when the block was bound)
                _ => left |= 1 << j,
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
            let key: Option<(Tie, &B)> = c.equality().and_then(|(l, r2, ml, mr)| match (tie(l), tie(r2)) {
                (Some(t), _) if mr & 1 == 0 => Some((t, r2)),
                (_, Some(t)) if ml & 1 == 0 => Some((t, l)),
                _ => None,
            });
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
            let mut rows: Vec<Row> = Vec::new();
            self.join_rows(s, &order, vec![vec![Value::Null; s.width]], 0, &conjs, &mut scratch, env, false, &mut |row| {
                rows.push(row.clone());
                Ok(true)
            })?;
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
        let sp = self.st().space(r.space)?;
        self.fallback.borrow_mut().take();
        let (q, allow) = self.retrieve_request(s, r, env, k, applied)?;
        let fallback = self.fallback.borrow_mut().take();
        let mut out = self.db().search_in(sp, &q, allow.as_ref())?;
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
        let committed = View { base: self.view().base, overlay: None };
        let mut texts = self.st().texts(r.space)?;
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
                    row[R_DETAILS] = Value::json(serde_json::to_value(d).unwrap_or_default());
                }
            }
            if stored {
                if let Some(slot) = sp.slot_of(&h.chunk_id)? {
                    if used[R_TEXT] {
                        row[R_TEXT] = Value::Text(texts.of(slot)?);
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
                let found = match retrieval::key_of_name(table, &h.doc_id) {
                    Some(key) => committed.with(table.id, &key, |row| table.decode_used(&row, cols, &mut buf))?,
                    None => None,
                };
                if found.is_some() {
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
    /// An index, all of it: it is smaller than the table and holds what is read.
    IndexAlone,
    /// The table, for its order and only until there are rows enough.
    TableOrder,
    /// The table, all of it.
    Full,
}

/// An ORDER BY key that may be a key's column: a column of the table, or an expression of one
/// of its indexes.
struct OKey<'s> {
    b: &'s B,
    desc: bool,
    nulls_first: bool,
    /// Without regard to case.
    fold: bool,
}

/// How far rows read along a key come in the order `okeys` (None for a key that is not a
/// column).
///
/// The key is `cols`, followed for an index by the primary key; its first `eq` columns are
/// held to one value and `open` says that nothing narrows the next one. Columns that are
/// `fixed` (equal to one value in every row of the answer) order nothing and are passed
/// over, in the key and in ORDER BY alike. Read forwards a key gives ascending values with
/// NULL first, read from its end descending values with NULL last: a key column matches an
/// ORDER BY key that asks for that, or whose column is `never_null`. Rows that are equal in
/// every ORDER BY key are to come by primary key, descending when `tie_desc`.
///
/// The table's columns stand from `off` on in the block's row. Where other items are joined
/// to it (not `alone`), a row of it may come several times: what its key says of ties says
/// nothing of theirs.
#[allow(clippy::too_many_arguments)]
fn along(def: &TableDef, off: usize, alone: bool, index: Option<&IndexDef>, cols: &[u32], eq: usize, open: bool, okeys: &[Option<OKey>], tie_desc: bool, fixed: &dyn Fn(u32) -> bool, never_null: &dyn Fn(u32) -> bool) -> Along {
    let rowid = [def.columns.len() as u32];
    let pk: &[u32] = if def.pk.is_empty() { &rowid } else { &def.pk };
    let key: Vec<u32> = cols.iter().chain(if index.is_some() { pk.iter() } else { [].iter() }).copied().collect();
    let is = |col: u32, b: &B| if col < EXPR { matches!(b, B::Col(0, c) if *c == off + col as usize) } else { def.compiled().is_ok_and(|c| c.parts.get((col - EXPR) as usize).is_some_and(|(p, _)| p.same_at(b, off))) };
    let own = |c: usize| c.checked_sub(off).filter(|c| *c < row_width(def)).map(|c| c as u32);
    let (mut at, mut dir, mut sorted, mut nulls_apart) = (0, None, 0, false);
    let pass = |at: &mut usize| {
        while *at < key.len() && fixed(key[*at]) {
            *at += 1;
        }
    };
    for k in okeys {
        let Some(OKey { b, desc, nulls_first, fold }) = *k else { break };
        if matches!(b, B::Col(0, c) if own(*c).is_some_and(fixed)) {
            sorted += 1;
            continue;
        }
        pass(&mut at);
        if at == key.len() || !is(key[at], b) || dir.is_some_and(|d| d != desc) || def.key_as(key[at]).fold != fold {
            break;
        }
        let col = key[at];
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
    let unique = alone && at == key.len();
    if unique {
        sorted = okeys.len();
    }
    let mut rev = dir.unwrap_or(alone && tie_desc);
    // rows equal in the ORDER BY keys follow each other by what is left of the key: that is
    // the primary key once the index's own columns are used up
    let ties_by_key = at >= cols.len() || index.is_none();
    let full = sorted == okeys.len() && (!alone || unique || (ties_by_key && rev == tie_desc));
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
            let c = cmp_sort(&a.row[i], &b.row[i], o.desc, o.nulls_first, o.fold);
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
                rows.retain(|r| seen.insert(row_key(r, &self.s.fold)));
            }
            return rows;
        }
        let mut rows = std::mem::take(&mut self.rows);
        if self.s.distinct {
            let mut seen = HashSet::new();
            rows.retain(|k| seen.insert(row_key(&k.row[..self.width], &self.s.fold)));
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

/// Where the rows of a block's FROM and WHERE go.
struct Taker<'s> {
    grouper: Option<Grouper<'s>>,
    /// The rows of a block with window functions (and no GROUP BY), all of them.
    held: Option<Vec<Row>>,
    out: Gather<'s>,
    /// So many rows are passed over first.
    skip: usize,
    /// So many are enough: the first that come (`whole`), or the first in the order of which
    /// the leading `sorted` keys are the one they come in.
    stop: Option<usize>,
    whole: bool,
    sorted: usize,
    /// The rows that came.
    hits: u64,
}

impl Taker<'_> {
    /// A row; `key` is its primary key when the block reads one table. False: there are enough.
    fn take(&mut self, cx: &Ctx, row: &mut Row, env: &Env, key: &[u8]) -> Result<bool> {
        self.hits += 1;
        if let Some(g) = &mut self.grouper {
            g.add(cx, row, env)?;
            return Ok(true);
        }
        if let Some(held) = &mut self.held {
            held.push(row.clone());
            return Ok(true);
        }
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(true);
        }
        let kept = self.out.make(cx, row, env, key)?;
        if let Some(n) = self.stop {
            // Enough rows, and (when rows equal in the leading keys still have to be sorted)
            // this one starts the next run of them. The last row kept is the latest one, or
            // after the worse rows were dropped the worst of those kept: either way none kept
            // is beyond it in the leading keys.
            let out = &self.out;
            if out.len() >= n && (self.whole || out.rows.last().is_none_or(|last| out.cmp_keys(last, &kept, self.sorted) != std::cmp::Ordering::Equal)) {
                return Ok(false);
            }
        }
        self.out.push(kept);
        Ok(!(self.whole && self.stop.is_some_and(|n| self.out.len() >= n)))
    }
}

/// An aggregate while its group is read.
struct Running {
    state: Acc,
    /// With an ORDER BY inside the aggregate: the rows until all are there, their sort keys
    /// and their arguments.
    held: Vec<(Row, Row)>,
}

/// GROUP BY, one row at a time: the groups in the order they first appear.
struct Grouper<'g> {
    g: &'g PGroup,
    /// The numbers of the groups.
    keys: Keys,
    /// The values of a key that are not just a column of the row.
    made: Vec<HKey>,
    groups: Vec<(Row, Vec<Running>)>,
    /// The arguments of one aggregate: one buffer for every row.
    args: Row,
    /// The aggregate whose row the bare columns are read from.
    leads: Option<usize>,
}

impl<'g> Grouper<'g> {
    fn new(g: &'g PGroup) -> Self {
        let mut extremes = g.aggs.iter().enumerate().filter(|(_, a)| matches!(a.kind, AggKind::Min | AggKind::Max));
        let leads = extremes.next().map(|(i, _)| i).filter(|_| extremes.next().is_none() && !g.bare.is_empty());
        Grouper { g, keys: Keys::new(g.keys.len(), 0), made: vec![HKey::Null; g.keys.len()], groups: Vec::new(), args: Row::new(), leads }
    }

    fn fresh(&self) -> Vec<Running> {
        self.g.aggs.iter().map(|a| Running { state: Acc::new(a.kind, a.distinct, a.fold, a.user.as_ref()), held: Vec::new() }).collect()
    }

    fn add(&mut self, cx: &Ctx, row: &[Value], env: &Env) -> Result<()> {
        let e = Env { row, up: Some(env) };
        // without GROUP BY there is one group and nothing to look up
        let gi = if self.g.keys.is_empty() {
            0
        } else {
            let fold = |i: usize| self.g.fold.get(i).copied().unwrap_or(Collation::Binary);
            for (i, (made, k)) in self.made.iter_mut().zip(&self.g.keys).enumerate() {
                match fold(i) {
                    Collation::Binary if matches!(k, B::Col(0, _)) => {}
                    Collation::Binary => *made = cx.hkey(k, &e)?.unwrap_or(HKey::Null),
                    c => *made = user::hkey(c, cx.eval(k, &e)?),
                }
            }
            let key = |i: usize| match &self.g.keys[i] {
                B::Col(0, c) if fold(i) == Collation::Binary => KeyRef::of(&row[*c]),
                _ => KeyRef::made(&self.made[i]),
            };
            self.keys.number(key) as usize
        };
        if gi == self.groups.len() {
            let keys: Row = self.g.keys.iter().chain(&self.g.bare).map(|k| cx.eval(k, &e)).collect::<Result<_>>()?;
            let fresh = self.fresh();
            self.groups.push((keys, fresh));
        }
        let (keys, runs) = &mut self.groups[gi];
        for (i, (a, run)) in self.g.aggs.iter().zip(runs).enumerate() {
            if let Some(f) = &a.filter {
                if !cx.is_true(f, &e)? {
                    continue;
                }
            }
            // (the common shapes, count(*) and one argument, take the value where it lies)
            if let (true, [] | [_], false) = (a.order.is_empty(), &a.args[..], self.leads == Some(i)) {
                let mut slot = None;
                match a.args.first() {
                    Some(x) => run.state.update(std::slice::from_ref(cx.value(x, &e, &mut slot)?))?,
                    None => run.state.update(&[])?,
                }
                continue;
            }
            self.args.clear();
            for x in &a.args {
                self.args.push(cx.eval(x, &e)?);
            }
            if a.order.is_empty() {
                if self.leads == Some(i) && run.state.takes(&self.args) {
                    for (v, b) in keys[self.g.keys.len()..].iter_mut().zip(&self.g.bare) {
                        *v = cx.eval(b, &e)?;
                    }
                }
                run.state.update(&self.args)?;
            } else {
                let keys = a.order.iter().map(|o| cx.eval(&o.b, &e)).collect::<Result<_>>()?;
                run.held.push((keys, std::mem::take(&mut self.args)));
            }
        }
        Ok(())
    }

    fn finish(mut self, cx: &Ctx, env: &Env) -> Result<Vec<Row>> {
        if self.groups.is_empty() && self.g.keys.is_empty() {
            let fresh = self.fresh();
            self.groups.push((vec![Value::Null; self.g.bare.len()], fresh));
        }
        let mut out = Vec::with_capacity(self.groups.len());
        for (mut keys, runs) in self.groups {
            for (mut r, a) in runs.into_iter().zip(&self.g.aggs) {
                r.held.sort_by(|(x, _), (y, _)| cmp_by(x, y, &a.order));
                for (_, args) in &r.held {
                    r.state.update(args)?;
                }
                keys.push(r.state.finish()?);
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

/// Whether an index holds every row that passes the conditions: a partial one does when each
/// part of its own condition is one of them, or says that something is not NULL which one of
/// them compares.
fn holds_all(cx: &Ctx, def: &TableDef, ix: &IndexDef, src: &PSource, j: usize, conjs: &[&Conj]) -> bool {
    if !def.more.indexes.get(&ix.id).is_some_and(|m| m.filter.is_some()) {
        return true;
    }
    let Ok(compiled) = def.compiled() else { return false };
    compiled.filter_parts(ix.id).iter().all(|part| {
        let not_null = |c: &Conj| match part {
            B::IsNull(x, true) => match **x {
                B::Col(0, i) => c.keys.iter().any(|k| k.at == (j, i as u32) && !k.nulls) || c.inlist.iter().any(|k| k.at == (j, i as u32)),
                _ => false,
            },
            _ => false,
        };
        // (with the values the parameters have now)
        let given = |c: &Conj| {
            let mut e = c.e.clone();
            e.replace(&|b| if let B::Param(n, a) = b { Some(B::Lit(cx.param(*n, *a).clone())) } else { None });
            part.same_at(&e, src.off)
        };
        conjs.iter().any(|c| part.same_at(&c.e, src.off) || not_null(c) || (!cx.params.is_empty() && given(c)))
    })
}

/// The best way to reach the table's rows given conditions whose values may read the FROM
/// items in `avail`: the key with the longest prefix of equalities, then a list or a range
/// on the next column. Of two keys that are equally good, the one `prefer` likes.
fn find_path<'p>(cx: &Ctx, def: &'p TableDef, src: &PSource, j: usize, conjs: &[&'p Conj], avail: u64, prefer: Option<&dyn Fn(&Path<'p>) -> bool>) -> Option<Path<'p>> {
    let rowid = [def.columns.len() as u32];
    let mut keys: Vec<(Option<&IndexDef>, &[u32])> = Vec::new();
    keys.push((None, if def.pk.is_empty() { &rowid[..] } else { &def.pk[..] }));
    for ix in &def.indexes {
        if holds_all(cx, def, ix, src, j, conjs) {
            keys.push((Some(ix), &ix.columns[..]));
        }
    }
    let mut best: Option<(usize, Path<'p>)> = None;
    for (index, cols) in keys {
        // (a comparison serves a key that compares texts the same way)
        let usable = |c: u32, ops: &[Op]| {
            let fold = def.key_as(c).fold;
            conjs.iter().flat_map(|c| c.keys.iter()).find(|k| k.at == (j, c) && k.fold == fold && ops.contains(&k.op) && k.mask & !avail == 0)
        };
        let mut eq = Vec::new();
        for &c in cols {
            match usable(c, &[Op::Eq]) {
                Some(k) => eq.push((&k.val, k.nulls)),
                None => break,
            }
        }
        let mut tail = Tail::None;
        if eq.len() < cols.len() {
            let col = cols[eq.len()];
            let listed = |i: &&KeyIn| i.at == (j, col) && i.fold == def.key_as(col).fold && i.mask & !avail == 0;
            if let Some(i) = conjs.iter().flat_map(|c| &c.inlist).find(listed) {
                tail = Tail::In(&i.vals);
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

pub fn rows_of(columns: Vec<String>, rows: Vec<Row>) -> Rows {
    Rows { columns, rows, ..Rows::default() }
}

/// Bind what a write reads: the rows of the first of `from` joined with the others that pass
/// the condition, and expressions over them.
pub fn bind_matching(cx: &Ctx, with: &[parse::Cte], from: Vec<parse::From>, filter: Option<&Expr>, exprs: &[&Expr]) -> Result<(PSelect, Vec<B>)> {
    let mut items: Vec<Item> = exprs.iter().map(|e| Item::Expr((*e).clone(), None, String::new())).collect();
    if items.is_empty() {
        items.push(Item::Expr(Expr::Lit(Value::Null), None, String::new()));
    }
    let select = Select { items, from, filter: filter.cloned(), ..Select::default() };
    let mut b = Binder::new(cx);
    b.with(with);
    b.whole_rows = true;
    let (sel, ..) = b.select(&select, &[], None)?;
    let mut bound = sel.items.clone();
    bound.truncate(exprs.len());
    Ok((sel, bound))
}

/// The rows of a query with their names, for a statement that writes them.
pub fn rows_for(cx: &Ctx, with: &[parse::Cte], q: &Query) -> Result<(Vec<Row>, Arc<Plan>)> {
    let mut b = Binder::new(cx);
    b.with(with);
    let plan = Arc::new(b.query(q)?);
    let rows = cx.run(&plan, &cx.root())?;
    cx.results.borrow_mut().clear();
    Ok((Rc::try_unwrap(rows).unwrap_or_else(|rc| (*rc).clone()), plan))
}

/// What a statement's plan was made by, beside its text: while all of it is the same, the
/// plan holds.
#[derive(Clone, Copy, Debug, PartialEq)]
struct MadeBy {
    catalog: u64,
    functions: u64,
    params: usize,
}

/// The plan of a statement, kept for the next time it comes.
#[derive(Default)]
pub struct KeptPlan(Mutex<Option<(MadeBy, Arc<dyn Any + Send + Sync>)>>);

impl std::fmt::Debug for KeptPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeptPlan")
    }
}

impl KeptPlan {
    /// The plan kept, or the one `make` binds with the same context.
    pub fn get<T: Any + Send + Sync>(&self, cx: &Ctx, make: impl FnOnce() -> Result<T>) -> Result<Arc<T>> {
        let by = MadeBy { catalog: cx.view().version(), functions: cx.db().functions.version(), params: cx.params.len() };
        let found = self.0.lock().unwrap().as_ref().filter(|(b, _)| *b == by).map(|(_, p)| p.clone());
        if let Some(Ok(plan)) = found.map(|p| p.downcast()) {
            return Ok(plan);
        }
        cx.keeps.set(true);
        let made = make();
        // (it is taken back where the plan depends on more than that)
        let keep = cx.keeps.replace(false);
        let plan = Arc::new(made?);
        if keep {
            *self.0.lock().unwrap() = Some((by, plan.clone()));
        }
        Ok(plan)
    }
}

/// The rows of a bound query, for a statement that writes them.
pub fn rows_of_plan(cx: &Ctx, plan: &Arc<Plan>) -> Result<Vec<Row>> {
    let rows = cx.run(plan, &cx.root())?;
    cx.results.borrow_mut().clear();
    Ok(Rc::try_unwrap(rows).unwrap_or_else(|rc| (*rc).clone()))
}

/// The rows `bind_matching` bound.
pub fn rows_matching(cx: &Ctx, sel: &PSelect) -> Result<Vec<Row>> {
    let order: Vec<usize> = (0..sel.sources.len()).collect();
    let mut rows = Vec::new();
    cx.join(sel, &order, &cx.root(), None, false, &mut |row| {
        // (the values of one table's row are nobody else's)
        rows.push(if order.len() == 1 { std::mem::replace(row, vec![Value::Null; sel.width]) } else { row.clone() });
        Ok(true)
    })?;
    Ok(rows)
}

pub fn query(cx: &Ctx, q: &Query, kept: &KeptPlan) -> Result<Rows> {
    let plan = kept.get(cx, || Binder::new(cx).query(q))?;
    let rows = cx.run(&plan, &cx.root())?;
    cx.results.borrow_mut().clear();
    let rows = Rc::try_unwrap(rows).unwrap_or_else(|rc| (*rc).clone());
    let mut out = rows_of(plan.names.clone(), rows);
    if super::settings().decltypes {
        out.decltypes = Some(plan.declared());
    }
    if let Some(r) = cx.retrieval.borrow_mut().take() {
        out.strategy = Some(r.strategy);
        out.plan = Some(Box::new(r.plan));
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
    let plan = Arc::new(Binder::new(cx).query(q)?);
    let rows = cx.run(&plan, &cx.root())?;
    let mut steps = cx.steps.borrow_mut().take().unwrap_or_default();
    steps.push(format!("result: {} row(s)", rows.len()));
    let steps_json = Value::json(serde_json::Value::from(steps.clone()));
    match cx.retrieval.borrow_mut().take() {
        Some(r) => Ok(Rows {
            columns: ["strategy", "plan", "eligible", "estimated_recall", "steps"].iter().map(|c| c.to_string()).collect(),
            rows: vec![vec![Value::Text(r.strategy.clone()), Value::json(serde_json::to_value(&r.plan).unwrap_or_default()), Value::Int(r.eligible as i64), Value::Float(r.estimated_recall), steps_json]],
            strategy: Some(r.strategy),
            plan: Some(Box::new(r.plan)),
            eligible: Some(r.eligible),
            estimated_recall: Some(r.estimated_recall),
            fallback: r.fallback,
            ..Rows::default()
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
        // (u32::MAX: the row number)
        let columns = if table.pk.is_empty() { vec![u32::MAX] } else { table.pk.clone() };
        if key.len() != columns.len() {
            return Err(err(format!("WHY NOT ROW: the key of {} has {} column(s), {} given", table.name, columns.len(), key.len())));
        }
        let mut bytes = Vec::new();
        for (v, c) in key.iter().zip(columns) {
            match key_value(v.clone(), table.key_type(c)) {
                KeyVal::Val(v) => encode_key_as(&v, table.key_as(c), &mut bytes)?,
                _ => return Ok(None),
            }
        }
        cx.st().space(r.space)?.chunk_of(&retrieval::doc_name(table, &bytes)?, ordinal)
    })
}

fn why_not_bound(cx: &Ctx, plan: &Plan, chunk: impl FnOnce(&PRetrieve) -> Result<Option<String>>) -> Result<Rows> {
    let PBody::Select(s) = &plan.body else { return Err(err("WHY NOT needs a SELECT ... FROM retrieve(...)")) };
    let Some(r) = &s.retrieve else { return Err(err("WHY NOT needs a SELECT ... FROM retrieve(...)")) };
    // no chunk id holds this character, so the answer is that of a chunk that does not exist
    let chunk = chunk(r)?.unwrap_or_else(|| "\u{0}".to_string());
    let chunk = chunk.as_str();
    let (limit, offset) = cx.limits(plan, &cx.root())?;
    let mut applied = vec![false; s.conj.len()];
    let (search, allow) = cx.retrieve_request(s, r, &cx.root(), limit.map_or(10, |l| l.saturating_add(offset)), &mut applied)?;
    let w = cx.db().why_not_in(cx.st().space(r.space)?, &search, chunk, allow.as_ref())?;
    Ok(rows_of(
        ["stage", "detail", "csn", "explain_version"].iter().map(|c| c.to_string()).collect(),
        vec![vec![Value::Text(w.stage.to_string()), w.detail.clone().map_or(Value::Null, Value::json), Value::Int(w.csn as i64), Value::Int(w.explain_version as i64)]],
    ))
}

/// CREATE RETRIEVAL INDEX: check the definition against the table and record it. The index's
/// documents are derived from the table's rows when the transaction commits.
pub fn create_retrieval(db: &Database, st: &State, ov: &mut Overlay, spec: &RetrievalSpec) -> Result<Rows> {
    let name = &spec.name;
    schema::check_name("retrieval index", name)?;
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
    if table.is_temp() {
        return Err(err(format!("{} is a temporary table; a retrieval index is kept in the file and needs a table that is", table.name)));
    }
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
    ov.generation(TableOp::CreateGeneration { index: index.to_string(), number, def: Box::new(def) });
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
    for def in cx.view().catalog().tables.values() {
        let columns: Vec<serde_json::Value> = def.live().map(|(i, c)| serde_json::json!({ "name": c.name, "type": c.ty.name(), "not_null": c.not_null || def.pk.contains(&(i as u32)) })).collect();
        let pk: Vec<&str> = def.pk.iter().map(|&p| def.columns[p as usize].name.as_str()).collect();
        let indexes: Vec<serde_json::Value> =
            def.indexes.iter().map(|ix| serde_json::json!({ "name": ix.name, "unique": ix.unique, "columns": ix.columns.iter().map(|&c| def.columns.get(c as usize).map_or_else(|| def.more.parts.get((c.wrapping_sub(EXPR)) as usize).map_or("", |p| p.as_str()), |c| c.name.as_str())).collect::<Vec<_>>() })).collect();
        let catalog = cx.view().catalog();
        let retrieval: Vec<String> = catalog.index_names().into_iter().filter(|n| catalog.serving(n).is_some_and(|r| r.table == def.id)).collect();
        rows.push(vec![Value::Text(def.name.clone()), Value::Int(cx.view().rows(def.id) as i64), Value::json(columns.into()), Value::json(pk.into()), Value::json(indexes.into()), Value::json(retrieval.into())]);
    }
    rows_of(["name", "rows", "columns", "primary_key", "indexes", "retrieval_indexes"].iter().map(|c| c.to_string()).collect(), rows)
}
