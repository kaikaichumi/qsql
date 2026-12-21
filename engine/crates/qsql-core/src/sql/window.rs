//! Window functions: what `f(...) OVER (PARTITION BY ... ORDER BY ... ROWS ...)` computes over
//! one partition, whose rows are given in the window's order. The semantics are SQLite's.

use std::cmp::Ordering;

use super::eval::{arith, err, AggKind, AggState};
use super::parse::{self, Exclude, Expr, FrameUnit, Op};
use super::user::{Collation, UserAgg};
use crate::error::Result;
use crate::value::Value;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WinFunc {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    First,
    Last,
    Nth,
    /// An aggregate over the frame, and the collation of its argument (`AggKind::User`: a
    /// program's, `compute_user`).
    Agg(AggKind, Collation),
}

impl WinFunc {
    /// The function of this name, and the fewest and most arguments it takes (an aggregate is
    /// not among them).
    pub fn by_name(name: &str) -> Option<(WinFunc, usize, usize)> {
        Some(match name {
            "row_number" => (WinFunc::RowNumber, 0, 0),
            "rank" => (WinFunc::Rank, 0, 0),
            "dense_rank" => (WinFunc::DenseRank, 0, 0),
            "percent_rank" => (WinFunc::PercentRank, 0, 0),
            "cume_dist" => (WinFunc::CumeDist, 0, 0),
            "ntile" => (WinFunc::Ntile, 1, 1),
            "lag" => (WinFunc::Lag, 1, 3),
            "lead" => (WinFunc::Lead, 1, 3),
            "first_value" => (WinFunc::First, 1, 1),
            "last_value" => (WinFunc::Last, 1, 1),
            "nth_value" => (WinFunc::Nth, 2, 2),
            _ => return None,
        })
    }
}

/// One end of a frame, its distance being a bound expression or a value.
#[derive(Clone)]
pub enum Edge<T> {
    Unbounded,
    Current,
    Preceding(T),
    Following(T),
}

impl<T> Edge<T> {
    fn map<U>(&self, f: &mut dyn FnMut(&T) -> Result<U>) -> Result<Edge<U>> {
        Ok(match self {
            Edge::Unbounded => Edge::Unbounded,
            Edge::Current => Edge::Current,
            Edge::Preceding(x) => Edge::Preceding(f(x)?),
            Edge::Following(x) => Edge::Following(f(x)?),
        })
    }
}

#[derive(Clone)]
pub struct Frame<T> {
    pub unit: FrameUnit,
    pub start: Edge<T>,
    pub end: Edge<T>,
    pub exclude: Exclude,
}

impl<T> Frame<T> {
    /// The frame when none is written: up to the rows equal to this one, or everything where
    /// there is no order.
    pub fn default_for(ordered: bool) -> Frame<T> {
        Frame { unit: FrameUnit::Range, start: Edge::Unbounded, end: if ordered { Edge::Current } else { Edge::Unbounded }, exclude: Exclude::Nothing }
    }

    /// A written frame, its distances bound by `bind`; `keys` is the number of ORDER BY keys.
    pub fn of(f: &parse::Frame, keys: usize, bind: &mut dyn FnMut(&Expr) -> Result<T>) -> Result<Frame<T>> {
        let mut edge = |e: &parse::Edge| -> Result<Edge<T>> {
            Ok(match e {
                parse::Edge::Unbounded => Edge::Unbounded,
                parse::Edge::Current => Edge::Current,
                parse::Edge::Preceding(x) => Edge::Preceding(bind(x)?),
                parse::Edge::Following(x) => Edge::Following(bind(x)?),
            })
        };
        let out = Frame { unit: f.unit, start: edge(&f.start)?, end: edge(&f.end)?, exclude: f.exclude };
        let distance = |e: &Edge<T>| matches!(e, Edge::Preceding(_) | Edge::Following(_));
        if f.unit == FrameUnit::Range && keys != 1 && (distance(&out.start) || distance(&out.end)) {
            return Err(err("RANGE with a distance needs exactly one ORDER BY expression"));
        }
        if f.unit == FrameUnit::Groups && keys == 0 {
            return Err(err("GROUPS needs an ORDER BY in the window"));
        }
        Ok(out)
    }

    pub fn map<U>(&self, f: &mut dyn FnMut(&T) -> Result<U>) -> Result<Frame<U>> {
        Ok(Frame { unit: self.unit, start: self.start.map(f)?, end: self.end.map(f)?, exclude: self.exclude })
    }
}

/// The rows of one partition in the window's order.
pub struct Partition<'p> {
    /// The function's arguments for each row.
    pub args: Vec<&'p [Value]>,
    /// Whether the row passes the FILTER (empty: every row does).
    pub pass: Vec<bool>,
    /// The first ORDER BY value of each row (empty without an ORDER BY), and whether the
    /// order descends.
    pub keys: Vec<&'p Value>,
    pub desc: bool,
    /// The number of the group of equal rows each row is in, and where each group starts
    /// (with the number of rows behind the last one).
    pub group: Vec<usize>,
    pub starts: Vec<usize>,
}

/// The rows of a frame: up to three runs, since EXCLUDE may take some out of the middle.
type Runs = [(usize, usize); 3];

impl Partition<'_> {
    fn len(&self) -> usize {
        self.args.len()
    }

    fn peers(&self, i: usize) -> (usize, usize) {
        (self.starts[self.group[i]], self.starts[self.group[i] + 1])
    }

    /// The frame of row `i`, before anything is excluded.
    fn bounds(&self, f: &Frame<Value>, i: usize) -> (usize, usize) {
        let n = self.len();
        let (lo, hi) = match f.unit {
            FrameUnit::Rows => {
                let by = |v: &Value| if let Value::Int(d) = v { *d as usize } else { 0 };
                let lo = match &f.start {
                    Edge::Unbounded => 0,
                    Edge::Current => i,
                    Edge::Preceding(d) => i.saturating_sub(by(d)),
                    Edge::Following(d) => i.saturating_add(by(d)).min(n),
                };
                let hi = match &f.end {
                    Edge::Unbounded => n,
                    Edge::Current => i + 1,
                    Edge::Preceding(d) => (i + 1).saturating_sub(by(d)),
                    Edge::Following(d) => i.saturating_add(by(d)).saturating_add(1).min(n),
                };
                (lo, hi)
            }
            FrameUnit::Groups => {
                let groups = self.starts.len() - 1;
                let g = self.group[i];
                let by = |v: &Value| if let Value::Int(d) = v { *d as usize } else { 0 };
                let lo = match &f.start {
                    Edge::Unbounded => 0,
                    Edge::Current => g,
                    Edge::Preceding(d) => g.saturating_sub(by(d)),
                    Edge::Following(d) => g.saturating_add(by(d)).min(groups),
                };
                let hi = match &f.end {
                    Edge::Unbounded => groups,
                    Edge::Current => g + 1,
                    Edge::Preceding(d) => (g + 1).saturating_sub(by(d)),
                    Edge::Following(d) => g.saturating_add(by(d)).saturating_add(1).min(groups),
                };
                (self.starts[lo], self.starts[hi])
            }
            FrameUnit::Range => {
                let (first, last) = self.peers(i);
                let lo = match &f.start {
                    Edge::Unbounded => 0,
                    Edge::Current => first,
                    Edge::Preceding(d) => self.at_distance(i, d, true, true).unwrap_or(first),
                    Edge::Following(d) => self.at_distance(i, d, false, true).unwrap_or(first),
                };
                let hi = match &f.end {
                    Edge::Unbounded => n,
                    Edge::Current => last,
                    Edge::Preceding(d) => self.at_distance(i, d, true, false).unwrap_or(last),
                    Edge::Following(d) => self.at_distance(i, d, false, false).unwrap_or(last),
                };
                (lo, hi)
            }
        };
        (lo, hi.max(lo))
    }

    /// Where the rows begin (`start`), or end, whose key is `d` before or after that of row
    /// `i`. None when that row's key is no number: then only its equals are in its frame.
    fn at_distance(&self, i: usize, d: &Value, before: bool, start: bool) -> Option<usize> {
        let key = self.keys[i];
        if !matches!(key, Value::Int(_) | Value::Float(_) | Value::Bool(_)) {
            return None;
        }
        let op = if before != self.desc { Op::Sub } else { Op::Add };
        let bound = arith(op, key, d).unwrap_or_else(|_| {
            let f = |v: &Value| match *v.as_number() {
                Value::Int(i) => i as f64,
                Value::Float(f) => f,
                _ => 0.0,
            };
            Value::Float(if op == Op::Add { f(key) + f(d) } else { f(key) - f(d) })
        });
        // the rows with a key of their own lie together, those without one before or after them
        let from = self.keys.iter().position(|k| !k.is_null()).unwrap_or(0);
        let to = self.keys.iter().rposition(|k| !k.is_null()).map_or(0, |p| p + 1);
        let keys = &self.keys[from..to];
        let left = keys.partition_point(|k| {
            let o = if self.desc { k.sort_cmp(&bound).reverse() } else { k.sort_cmp(&bound) };
            o == Ordering::Less || (!start && o == Ordering::Equal)
        });
        Some(from + left)
    }

    fn runs(&self, f: &Frame<Value>, i: usize) -> Runs {
        let (lo, hi) = self.bounds(f, i);
        let none = (hi, hi);
        let without = |a: usize, b: usize| {
            let (a, b) = (a.clamp(lo, hi), b.clamp(lo, hi));
            [(lo, a), none, (b, hi)]
        };
        let (first, last) = self.peers(i);
        match f.exclude {
            Exclude::Nothing => [(lo, hi), none, none],
            Exclude::Current => without(i, i + 1),
            Exclude::Group => without(first, last),
            Exclude::Ties => {
                let mut runs = without(first, last);
                if (lo..hi).contains(&i) {
                    runs[1] = (i, i + 1);
                }
                runs
            }
        }
    }

    fn passes(&self, i: usize) -> bool {
        self.pass.is_empty() || self.pass[i]
    }
}

/// The aggregate of every run of rows whose length is a power of two, at places that are
/// multiples of it: any frame is put together from a few of them. With `last` the runs are
/// put together from the end, so that of equal values min() and max() keep the last.
struct Tree {
    levels: Vec<Vec<AggState>>,
    last: bool,
}

impl Tree {
    fn new(rows: Vec<AggState>, last: bool) -> Tree {
        let mut levels = vec![rows];
        while levels.last().is_some_and(|l| l.len() > 1) {
            let below = levels.last().expect("just seen");
            let next = below
                .chunks(2)
                .map(|c| {
                    let (first, then) = if last && c.len() == 2 { (&c[1], Some(&c[0])) } else { (&c[0], c.get(1)) };
                    let mut s = first.clone();
                    if let Some(o) = then {
                        s.merge(o);
                    }
                    s
                })
                .collect();
            levels.push(next);
        }
        Tree { levels, last }
    }

    fn add(&self, (mut lo, mut hi): (usize, usize), into: &mut AggState) {
        while lo < hi {
            let mut level = 0;
            if self.last {
                while level + 1 < self.levels.len() && hi % (2 << level) == 0 && lo + (2 << level) <= hi {
                    level += 1;
                }
                into.merge(&self.levels[level][(hi >> level) - 1]);
                hi -= 1 << level;
            } else {
                while level + 1 < self.levels.len() && lo % (2 << level) == 0 && lo + (2 << level) <= hi {
                    level += 1;
                }
                into.merge(&self.levels[level][lo >> level]);
                lo += 1 << level;
            }
        }
    }
}

/// The integer a value is without a loss (a REAL that is a whole number, a text that is an
/// integer), as SQLite's MustBeInt takes it.
fn whole(v: &Value) -> Option<i64> {
    match v.numeric_type() {
        Value::Int(i) => Some(i),
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.2e18 => Some(f as i64),
        _ => None,
    }
}

/// The distances of a frame's ends as numbers: of rows and groups whole ones, of a range any
/// that is not negative (a text that is one is that number, as in SQLite).
pub fn distances(frame: Frame<Value>) -> Result<Frame<Value>> {
    let unit = frame.unit;
    let check = |d: &Value, which: &str| -> Result<Value> {
        let ok = match unit {
            FrameUnit::Range => match d.numeric_type() {
                v @ (Value::Int(_) | Value::Float(_)) if v.real() >= 0.0 => Some(v),
                _ => None,
            },
            _ => whole(d).filter(|d| *d >= 0).map(Value::Int),
        };
        ok.ok_or_else(|| err(format!("frame {which} offset must be a non-negative {}", if unit == FrameUnit::Range { "number" } else { "integer" })))
    };
    Ok(Frame { start: frame.start.map(&mut |d| check(d, "starting"))?, end: frame.end.map(&mut |d| check(d, "ending"))?, ..frame })
}

/// The function's value for every row of the partition, in its order.
pub fn compute(func: WinFunc, p: &Partition<'_>, frame: &Frame<Value>) -> Result<Vec<Value>> {
    let n = p.len();
    let each = |f: &mut dyn FnMut(usize) -> Result<Value>| (0..n).map(f).collect::<Result<Vec<Value>>>();
    match func {
        WinFunc::RowNumber => each(&mut |i| Ok(Value::Int(i as i64 + 1))),
        WinFunc::Rank => each(&mut |i| Ok(Value::Int(p.peers(i).0 as i64 + 1))),
        WinFunc::DenseRank => each(&mut |i| Ok(Value::Int(p.group[i] as i64 + 1))),
        WinFunc::PercentRank => each(&mut |i| Ok(Value::Float(if n > 1 { p.peers(i).0 as f64 / (n - 1) as f64 } else { 0.0 }))),
        WinFunc::CumeDist => each(&mut |i| Ok(Value::Float(p.peers(i).1 as f64 / n as f64))),
        WinFunc::Ntile => each(&mut |i| {
            // (the integer the argument is read as, as in SQLite)
            let k = match p.args[i][0].int() {
                k if k > 0 => k as usize,
                _ => return Err(err("argument of ntile must be a positive integer")),
            };
            // the first `rest` parts are one row longer
            let (size, rest) = (n / k, n % k);
            let long = rest * (size + 1);
            Ok(Value::Int(if i < long { i / (size + 1) } else { rest + (i - long) / size.max(1) } as i64 + 1))
        }),
        WinFunc::Lag | WinFunc::Lead => each(&mut |i| {
            let args = p.args[i];
            // (a text is the number it begins with; a distance that is no whole number reaches
            // no row, as in SQLite)
            let by = match args.get(1).map(Value::numeric) {
                None => 1,
                Some(Some(Value::Int(d))) => d,
                Some(Some(Value::Float(f))) if f.fract() == 0.0 && f.abs() < 9.2e18 => f as i64,
                Some(Some(_)) => return Ok(args.get(2).cloned().unwrap_or(Value::Null)),
                Some(None) => return Ok(Value::Null),
            };
            let at = if func == WinFunc::Lag { (i as i64).checked_sub(by) } else { (i as i64).checked_add(by) };
            Ok(match at.filter(|a| (0..n as i64).contains(a)) {
                Some(a) => p.args[a as usize][0].clone(),
                None => args.get(2).cloned().unwrap_or(Value::Null),
            })
        }),
        WinFunc::First => each(&mut |i| Ok(p.runs(frame, i).iter().find(|(a, b)| a < b).map_or(Value::Null, |r| p.args[r.0][0].clone()))),
        WinFunc::Last => each(&mut |i| Ok(p.runs(frame, i).iter().rev().find(|(a, b)| a < b).map_or(Value::Null, |r| p.args[r.1 - 1][0].clone()))),
        WinFunc::Nth => each(&mut |i| {
            let mut left = match whole(&p.args[i][1]) {
                Some(k) if k > 0 => k as usize - 1,
                _ => return Err(err("second argument to nth_value must be a positive integer")),
            };
            for (a, b) in p.runs(frame, i) {
                if left < b - a {
                    return Ok(p.args[a + left][0].clone());
                }
                left -= b - a;
            }
            Ok(Value::Null)
        }),
        WinFunc::Agg(kind, fold) => {
            let fresh = AggState::new(kind, false, fold);
            let grows = matches!(frame.start, Edge::Unbounded) && frame.exclude == Exclude::Nothing;
            if grows {
                // every frame is the one before and some rows more
                let (mut state, mut to) = (fresh, 0);
                return each(&mut |i| {
                    let (_, hi) = p.bounds(frame, i);
                    while to < hi {
                        if p.passes(to) {
                            state.update(p.args[to])?;
                        }
                        to += 1;
                    }
                    state.clone().finish()
                });
            }
            // (of equal values min() and max() over a frame that rows leave keep the last, as
            // SQLite's index of the frame's values in the order they came does)
            let last = matches!(kind, AggKind::Min | AggKind::Max) && frame.exclude == Exclude::Nothing;
            let runs: Vec<Runs> = (0..n).map(|i| p.runs(frame, i)).collect();
            let rows: usize = runs.iter().flatten().map(|(a, b)| b - a).sum();
            if kind.merges() && rows > 8 * n + 64 {
                let mut each_row = Vec::with_capacity(n);
                for i in 0..n {
                    let mut s = fresh.clone();
                    if p.passes(i) {
                        s.update(p.args[i])?;
                    }
                    each_row.push(s);
                }
                let tree = Tree::new(each_row, last);
                return runs
                    .into_iter()
                    .map(|r| {
                        let mut s = fresh.clone();
                        r.into_iter().for_each(|run| tree.add(run, &mut s));
                        s.finish()
                    })
                    .collect();
            }
            runs.into_iter()
                .map(|r| {
                    let mut s = fresh.clone();
                    let rows = r.into_iter().flat_map(|(a, b)| a..b).filter(|&i| p.passes(i));
                    if last {
                        for i in rows.rev() {
                            s.update(p.args[i])?;
                        }
                    } else {
                        for i in rows {
                            s.update(p.args[i])?;
                        }
                    }
                    s.finish()
                })
                .collect()
        }
    }
}

/// A program's aggregate over every row's frame, called as SQLite calls it: as the frame
/// moves, `inverse` for the rows that leave it, then `step` for those that come, then `value`
/// (`finish` once the partition is done, its result and failure not wanted: SQLite ignores
/// them too). With EXCLUDE the frame is no run of rows: every row's is computed anew, its
/// result being `finish`'s.
pub fn compute_user(agg: &UserAgg, p: &Partition<'_>, frame: &Frame<Value>) -> Result<Vec<Value>> {
    let n = p.len();
    let mut out = Vec::with_capacity(n);
    if frame.exclude != Exclude::Nothing {
        for i in 0..n {
            let mut state = agg.start()?;
            for j in p.runs(frame, i).into_iter().flat_map(|(a, b)| a..b).filter(|&j| p.passes(j)) {
                state.step(p.args[j]).map_err(|e| agg.failed(e))?;
            }
            out.push(state.finish().map_err(|e| agg.failed(e))?);
        }
        return Ok(out);
    }
    let mut state = agg.start()?;
    // the rows of the frame the state has: lo..hi
    let (mut lo, mut hi) = (0, 0);
    for i in 0..n {
        let (a, b) = p.bounds(frame, i);
        if a < lo || b < hi {
            // (the ends of a frame only move on as the rows do; should one not, it is made anew)
            let _ = state.finish();
            (state, lo, hi) = (agg.start()?, a, a);
        }
        while lo < a.min(hi) {
            if p.passes(lo) {
                state.inverse(p.args[lo]).map_err(|e| agg.failed(e))?;
            }
            lo += 1;
        }
        if lo < a {
            (lo, hi) = (a, a.max(hi));
        }
        while hi < b {
            if p.passes(hi) {
                state.step(p.args[hi]).map_err(|e| agg.failed(e))?;
            }
            hi += 1;
        }
        out.push(state.value().map_err(|e| agg.failed(e))?);
    }
    let _ = state.finish();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn partition(keys: &[i64]) -> (Vec<Vec<Value>>, Vec<usize>, Vec<usize>) {
        let args = keys.iter().map(|k| vec![Value::Int(*k)]).collect();
        let (mut group, mut starts) = (Vec::new(), Vec::new());
        for (i, k) in keys.iter().enumerate() {
            if i == 0 || keys[i - 1] != *k {
                starts.push(i);
            }
            group.push(starts.len() - 1);
        }
        starts.push(keys.len());
        (args, group, starts)
    }

    /// Every frame against the rows picked one by one.
    #[test]
    fn frames_agree_with_their_definition() {
        let keys: Vec<i64> = vec![1, 1, 2, 4, 4, 4, 5, 9, 9, 10, 12, 12, 20];
        let (args, group, starts) = partition(&keys);
        let p = Partition { args: args.iter().map(Vec::as_slice).collect(), pass: Vec::new(), keys: args.iter().map(|a| &a[0]).collect(), desc: false, group: group.clone(), starts };
        let edges = |start: bool| {
            let mut out = vec![(Edge::Unbounded, if start { i64::MIN } else { i64::MAX }), (Edge::Current, 0)];
            for d in [0, 1, 3] {
                out.push((Edge::Preceding(Value::Int(d)), -d));
                out.push((Edge::Following(Value::Int(d)), d));
            }
            out
        };
        for unit in [FrameUnit::Rows, FrameUnit::Range, FrameUnit::Groups] {
            for (start, s) in edges(true) {
                for (end, e) in edges(false) {
                    for exclude in [Exclude::Nothing, Exclude::Current, Exclude::Group, Exclude::Ties] {
                        let frame = Frame { unit, start: start.clone(), end: end.clone(), exclude };
                        for kind in [AggKind::Sum, AggKind::Count, AggKind::Min, AggKind::Max, AggKind::Concat] {
                            let got = compute(WinFunc::Agg(kind, Collation::Binary), &p, &frame).unwrap();
                            for i in 0..keys.len() {
                                let mut want = AggState::new(kind, false, Collation::Binary);
                                for j in 0..keys.len() {
                                    let away = match unit {
                                        FrameUnit::Rows => j as i64 - i as i64,
                                        FrameUnit::Range => keys[j] - keys[i],
                                        FrameUnit::Groups => group[j] as i64 - group[i] as i64,
                                    };
                                    let out = match exclude {
                                        Exclude::Nothing => false,
                                        Exclude::Current => i == j,
                                        Exclude::Group => group[i] == group[j],
                                        Exclude::Ties => group[i] == group[j] && i != j,
                                    };
                                    if away >= s && away <= e && !out {
                                        want.update(&args[j]).unwrap();
                                    }
                                }
                                assert_eq!(got[i], want.finish().unwrap(), "{unit:?} {s}..{e} {exclude:?} {kind:?} row {i}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn long_frames_by_the_tree() {
        let keys: Vec<i64> = (0..500).map(|i| i * 7 % 101).collect();
        let args: Vec<Vec<Value>> = keys.iter().map(|k| vec![Value::Int(*k)]).collect();
        let p = Partition { args: args.iter().map(Vec::as_slice).collect(), pass: (0..500).map(|i| i % 3 != 0).collect(), keys: Vec::new(), desc: false, group: (0..500).collect(), starts: (0..=500).collect() };
        let frame = Frame { unit: FrameUnit::Rows, start: Edge::Preceding(Value::Int(60)), end: Edge::Following(Value::Int(45)), exclude: Exclude::Current };
        for kind in [AggKind::Sum, AggKind::Avg, AggKind::Min, AggKind::Max, AggKind::Count, AggKind::Total] {
            let got = compute(WinFunc::Agg(kind, Collation::Binary), &p, &frame).unwrap();
            for i in 0..500usize {
                let mut want = AggState::new(kind, false, Collation::Binary);
                for j in (i.saturating_sub(60)..(i + 46).min(500)).filter(|j| *j != i && j % 3 != 0) {
                    want.update(&args[j]).unwrap();
                }
                assert_eq!(got[i], want.finish().unwrap());
            }
        }
    }

    /// Of equal values (1 and 1.0) min() and max() over a frame rows leave take the last, by
    /// the tree for long frames and row by row for short ones.
    #[test]
    fn min_and_max_of_a_moving_frame_keep_the_last_of_equal_values() {
        let args: Vec<Vec<Value>> = (0..500i64).map(|i| vec![if i % 2 == 0 { Value::Int(i * 7 % 13) } else { Value::Float((i * 7 % 13) as f64) }]).collect();
        let p = Partition { args: args.iter().map(Vec::as_slice).collect(), pass: Vec::new(), keys: Vec::new(), desc: false, group: (0..500).collect(), starts: (0..=500).collect() };
        for (before, after) in [(60, 45), (2, 1)] {
            let frame = Frame { unit: FrameUnit::Rows, start: Edge::Preceding(Value::Int(before)), end: Edge::Following(Value::Int(after)), exclude: Exclude::Nothing };
            for kind in [AggKind::Min, AggKind::Max] {
                let got = compute(WinFunc::Agg(kind, Collation::Binary), &p, &frame).unwrap();
                for i in 0..500usize {
                    let rows = i.saturating_sub(before as usize)..(i + after as usize + 1).min(500);
                    let want = rows.map(|j| &args[j][0]).reduce(|best, v| if (v.sort_cmp(best) == Ordering::Less) == (kind == AggKind::Min) || v.sort_cmp(best) == Ordering::Equal { v } else { best }).unwrap();
                    assert!(matches!((&got[i], want), (Value::Int(a), Value::Int(b)) if a == b) || matches!((&got[i], want), (Value::Float(a), Value::Float(b)) if a == b), "{kind:?} row {i}: {:?}, want {want:?}", got[i]);
                }
            }
        }
    }

    #[test]
    fn places() {
        let (args, group, starts) = partition(&[1, 2, 2, 3, 5]);
        let p = Partition { args: args.iter().map(Vec::as_slice).collect(), pass: Vec::new(), keys: args.iter().map(|a| &a[0]).collect(), desc: false, group, starts };
        let run = |f| compute(f, &p, &Frame::default_for(true)).unwrap();
        let ints = |v: &[i64]| v.iter().map(|i| Value::Int(*i)).collect::<Vec<_>>();
        assert_eq!((run(WinFunc::RowNumber), run(WinFunc::Rank), run(WinFunc::DenseRank)), (ints(&[1, 2, 3, 4, 5]), ints(&[1, 2, 2, 4, 5]), ints(&[1, 2, 2, 3, 4])));
        assert_eq!((run(WinFunc::First), run(WinFunc::Last)), (ints(&[1; 5]), ints(&[1, 2, 2, 3, 5])));
        assert_eq!(run(WinFunc::CumeDist)[1], Value::Float(0.6));
        assert_eq!(run(WinFunc::Lag)[..2], [Value::Null, Value::Int(1)]);
        let two: Vec<Vec<Value>> = (0..5).map(|_| vec![Value::Int(2)]).collect();
        let p = Partition { args: two.iter().map(Vec::as_slice).collect(), ..p };
        assert_eq!(compute(WinFunc::Ntile, &p, &Frame::default_for(true)).unwrap(), ints(&[1, 1, 1, 2, 2]));
    }
}
