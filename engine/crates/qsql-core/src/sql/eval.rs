//! Value-level semantics of the SQL dialect: three-valued logic, arithmetic, comparison,
//! casts, scalar functions and aggregates. Types are strict: an operation on values it is
//! not defined for is an error, never a guess.

use std::cmp::Ordering;
use std::collections::HashSet;

use super::parse::Op;
use crate::error::{Error, Result};
use crate::value::{HKey, Type, Value};

pub fn err(msg: impl Into<String>) -> Error {
    Error::Invalid(format!("sql: {}", msg.into()))
}

/// A condition's value: TRUE, FALSE or unknown (NULL).
pub fn truth(v: &Value) -> Result<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        other => Err(err(format!("a condition must be BOOLEAN, got {}", other.type_name()))),
    }
}

pub fn from_truth(t: Option<bool>) -> Value {
    t.map_or(Value::Null, Value::Bool)
}

pub fn compare(op: Op, a: &Value, b: &Value) -> Result<Value> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    let ord = match a.compare(b) {
        Some(o) => o,
        None => match (a, b, op) {
            (Value::Vector(x), Value::Vector(y), Op::Eq | Op::Ne) => {
                if x == y {
                    Ordering::Equal
                } else {
                    Ordering::Less
                }
            }
            (Value::Json(x), Value::Json(y), Op::Eq | Op::Ne) => {
                if x == y {
                    Ordering::Equal
                } else {
                    Ordering::Less
                }
            }
            _ => return Err(err(format!("cannot compare {} with {}; use CAST", a.type_name(), b.type_name()))),
        },
    };
    Ok(Value::Bool(match op {
        Op::Eq => ord == Ordering::Equal,
        Op::Ne => ord != Ordering::Equal,
        Op::Lt => ord == Ordering::Less,
        Op::Le => ord != Ordering::Greater,
        Op::Gt => ord == Ordering::Greater,
        Op::Ge => ord != Ordering::Less,
        _ => unreachable!("not a comparison"),
    }))
}

fn finite(f: f64) -> Result<Value> {
    if f.is_nan() {
        return Err(err("the result is not a number"));
    }
    Ok(Value::Float(f))
}

pub fn arith(op: Op, a: &Value, b: &Value) -> Result<Value> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    let name = match op {
        Op::Add => "add",
        Op::Sub => "subtract",
        Op::Mul => "multiply",
        Op::Div => "divide",
        Op::Mod => "take the remainder of",
        _ => "concatenate",
    };
    if op == Op::Concat {
        return match (a, b) {
            (Value::Text(x), Value::Text(y)) => Ok(Value::Text(format!("{x}{y}"))),
            _ => Err(err(format!("|| joins TEXT values, got {} and {}; use CAST or concat()", a.type_name(), b.type_name()))),
        };
    }
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => {
            let r = match op {
                Op::Add => x.checked_add(*y),
                Op::Sub => x.checked_sub(*y),
                Op::Mul => x.checked_mul(*y),
                Op::Div | Op::Mod => {
                    if *y == 0 {
                        return Err(err("division by zero"));
                    }
                    if op == Op::Div {
                        x.checked_div(*y)
                    } else {
                        x.checked_rem(*y)
                    }
                }
                _ => unreachable!(),
            };
            r.map(Value::Int).ok_or_else(|| err("integer overflow"))
        }
        (Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => {
            let f = |v: &Value| match v {
                Value::Int(i) => *i as f64,
                Value::Float(f) => *f,
                _ => unreachable!(),
            };
            let (x, y) = (f(a), f(b));
            match op {
                Op::Add => finite(x + y),
                Op::Sub => finite(x - y),
                Op::Mul => finite(x * y),
                Op::Div | Op::Mod if y == 0.0 => Err(err("division by zero")),
                Op::Div => finite(x / y),
                Op::Mod => finite(x % y),
                _ => unreachable!(),
            }
        }
        _ => Err(err(format!("cannot {name} {} and {}", a.type_name(), b.type_name()))),
    }
}

pub fn negate(v: &Value) -> Result<Value> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Int(i) => i.checked_neg().map(Value::Int).ok_or_else(|| err("integer overflow")),
        Value::Float(f) => Ok(Value::Float(-f)),
        other => Err(err(format!("cannot negate {}", other.type_name()))),
    }
}

/// SQL LIKE: `%` matches any run of characters, `_` exactly one; `fold` ignores case.
pub fn like(text: &str, pattern: &str, fold: bool) -> bool {
    let norm = |s: &str| -> Vec<char> { if fold { s.to_lowercase().chars().collect() } else { s.chars().collect() } };
    let (t, p) = (norm(text), norm(pattern));
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || (p[pi] != '%' && p[pi] == t[ti])) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

pub fn float_text(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{f:.1}")
    } else {
        format!("{f}")
    }
}

pub fn text_of(v: &Value) -> Result<String> {
    Ok(match v {
        Value::Text(t) => t.clone(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => float_text(*f),
        Value::Bool(b) => b.to_string(),
        Value::Json(j) => j.to_string(),
        Value::Vector(x) => format!("[{}]", x.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")),
        Value::Blob(b) => String::from_utf8(b.clone()).map_err(|_| err("the BLOB is not UTF-8 text"))?,
        Value::Null => String::new(),
    })
}

pub fn cast(v: Value, ty: Type) -> Result<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let fail = |v: &Value| err(format!("cannot cast {} to {}", v.type_name(), ty.name()));
    Ok(match ty {
        Type::Int => match &v {
            Value::Int(_) => v,
            Value::Float(f) if f.is_finite() && f.abs() < 9.2e18 => Value::Int(f.trunc() as i64),
            Value::Bool(b) => Value::Int(*b as i64),
            Value::Text(t) => Value::Int(t.trim().parse::<i64>().map_err(|_| err(format!("{t:?} is not an integer")))?),
            _ => return Err(fail(&v)),
        },
        Type::Real => match &v {
            Value::Float(_) => v,
            Value::Int(i) => Value::Float(*i as f64),
            Value::Text(t) => Value::Float(t.trim().parse::<f64>().ok().filter(|f| !f.is_nan()).ok_or_else(|| err(format!("{t:?} is not a number")))?),
            _ => return Err(fail(&v)),
        },
        Type::Text => Value::Text(text_of(&v)?),
        Type::Bool => match &v {
            Value::Bool(_) => v,
            Value::Int(i) => Value::Bool(*i != 0),
            Value::Text(t) => match t.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" => Value::Bool(true),
                "false" | "f" | "0" | "no" => Value::Bool(false),
                _ => return Err(err(format!("{t:?} is not a boolean"))),
            },
            _ => return Err(fail(&v)),
        },
        Type::Blob => match v {
            Value::Blob(_) => v,
            Value::Text(t) => Value::Blob(t.into_bytes()),
            other => return Err(fail(&other)),
        },
        Type::Json => Type::Json.store(v).map_err(|e| err(format!("cannot cast {e}")))?,
        Type::Vector(n) => {
            let x = match v {
                Value::Vector(x) => x,
                Value::Text(t) => serde_json::from_str::<Vec<f32>>(&t).map_err(|_| err(format!("{t:?} is not a vector like [1, 2, 3]")))?,
                Value::Json(j) => serde_json::from_value::<Vec<f32>>(j).map_err(|_| err("the JSON value is not a list of numbers"))?,
                other => return Err(fail(&other)),
            };
            Type::Vector(n).store(Value::Vector(x)).map_err(|e| err(format!("cannot cast {e}")))?
        }
    })
}

// ---- scalar functions ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Func {
    Lower,
    Upper,
    Length,
    Substr,
    Trim,
    Ltrim,
    Rtrim,
    Replace,
    Instr,
    Concat,
    Coalesce,
    Nullif,
    Abs,
    Round,
    Floor,
    Ceil,
    Sign,
    Least,
    Greatest,
    Typeof,
    VectorDistance,
    VectorDims,
    JsonExtract,
    Now,
}

pub fn func_by_name(name: &str, nargs: usize) -> Result<Func> {
    let (f, lo, hi) = match name {
        "lower" => (Func::Lower, 1, 1),
        "upper" => (Func::Upper, 1, 1),
        "length" | "char_length" => (Func::Length, 1, 1),
        "substr" | "substring" => (Func::Substr, 2, 3),
        "trim" => (Func::Trim, 1, 2),
        "ltrim" => (Func::Ltrim, 1, 2),
        "rtrim" => (Func::Rtrim, 1, 2),
        "replace" => (Func::Replace, 3, 3),
        "instr" => (Func::Instr, 2, 2),
        "concat" => (Func::Concat, 1, usize::MAX),
        "coalesce" => (Func::Coalesce, 1, usize::MAX),
        "ifnull" => (Func::Coalesce, 2, 2),
        "nullif" => (Func::Nullif, 2, 2),
        "abs" => (Func::Abs, 1, 1),
        "round" => (Func::Round, 1, 2),
        "floor" => (Func::Floor, 1, 1),
        "ceil" | "ceiling" => (Func::Ceil, 1, 1),
        "sign" => (Func::Sign, 1, 1),
        "least" | "min" => (Func::Least, 1, usize::MAX),
        "greatest" | "max" => (Func::Greatest, 1, usize::MAX),
        "typeof" => (Func::Typeof, 1, 1),
        "vector_distance" => (Func::VectorDistance, 2, 3),
        "vector_dims" => (Func::VectorDims, 1, 1),
        "json_extract" => (Func::JsonExtract, 2, 2),
        "now" | "current_timestamp" => (Func::Now, 0, 0),
        _ => {
            return Err(err(format!(
                "unknown function {name}(); functions: lower, upper, length, substr, trim, ltrim, rtrim, replace, instr, concat, coalesce, ifnull, nullif, abs, round, floor, ceil, sign, least, greatest, typeof, vector_distance, vector_dims, json_extract, now, and the aggregates count, sum, avg, min, max, group_concat"
            )))
        }
    };
    if nargs < lo || nargs > hi {
        let want = if lo == hi { format!("{lo}") } else if hi == usize::MAX { format!("at least {lo}") } else { format!("{lo} to {hi}") };
        return Err(err(format!("{name}() takes {want} arguments, got {nargs}")));
    }
    Ok(f)
}

fn text_arg<'a>(name: &str, v: &'a Value) -> Result<&'a str> {
    match v {
        Value::Text(t) => Ok(t),
        other => Err(err(format!("{name}() needs TEXT, got {}", other.type_name()))),
    }
}

fn int_arg(name: &str, v: &Value) -> Result<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        other => Err(err(format!("{name}() needs an INTEGER, got {}", other.type_name()))),
    }
}

fn float_arg(name: &str, v: &Value) -> Result<f64> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Float(f) => Ok(*f),
        other => Err(err(format!("{name}() needs a number, got {}", other.type_name()))),
    }
}

fn civil(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // days since 1970-01-01 to a calendar date (proleptic Gregorian)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn json_path(j: &serde_json::Value, path: &str) -> Result<Value> {
    let rest = path.strip_prefix('$').ok_or_else(|| err(format!("a JSON path starts with $, got {path:?}")))?;
    let mut cur = j;
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'.' {
            let start = i + 1;
            i = start;
            while i < b.len() && b[i] != b'.' && b[i] != b'[' {
                i += 1;
            }
            match cur.get(&rest[start..i]) {
                Some(next) => cur = next,
                None => return Ok(Value::Null),
            }
        } else if b[i] == b'[' {
            let end = rest[i..].find(']').ok_or_else(|| err(format!("bad JSON path {path:?}")))? + i;
            let idx: usize = rest[i + 1..end].parse().map_err(|_| err(format!("bad JSON path {path:?}")))?;
            match cur.get(idx) {
                Some(next) => cur = next,
                None => return Ok(Value::Null),
            }
            i = end + 1;
        } else {
            return Err(err(format!("bad JSON path {path:?}")));
        }
    }
    Ok(match cur {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0))),
        serde_json::Value::String(s) => Value::Text(s.clone()),
        other => Value::Json(other.clone()),
    })
}

pub fn call(f: Func, args: &[Value]) -> Result<Value> {
    // functions that see NULL arguments
    match f {
        Func::Coalesce => return Ok(args.iter().find(|v| !v.is_null()).cloned().unwrap_or(Value::Null)),
        Func::Concat => {
            let mut out = String::new();
            for a in args {
                out.push_str(&text_of(a)?);
            }
            return Ok(Value::Text(out));
        }
        Func::Typeof => return Ok(Value::Text(args[0].type_name().to_ascii_lowercase())),
        Func::Now => {
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            return Ok(Value::Text(civil(secs)));
        }
        Func::Nullif => {
            return Ok(match compare(Op::Eq, &args[0], &args[1])? {
                Value::Bool(true) => Value::Null,
                _ => args[0].clone(),
            })
        }
        _ => {}
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let trim = |name: &str, left: bool, right: bool| -> Result<Value> {
        let s = text_arg(name, &args[0])?;
        let chars: Vec<char> = match args.get(1) {
            Some(c) => text_arg(name, c)?.chars().collect(),
            None => vec![' ', '\t', '\n', '\r'],
        };
        let mut out = s;
        if left {
            out = out.trim_start_matches(|c| chars.contains(&c));
        }
        if right {
            out = out.trim_end_matches(|c| chars.contains(&c));
        }
        Ok(Value::Text(out.to_string()))
    };
    Ok(match f {
        Func::Lower => Value::Text(text_arg("lower", &args[0])?.to_lowercase()),
        Func::Upper => Value::Text(text_arg("upper", &args[0])?.to_uppercase()),
        Func::Length => match &args[0] {
            Value::Text(t) => Value::Int(t.chars().count() as i64),
            Value::Blob(b) => Value::Int(b.len() as i64),
            Value::Vector(x) => Value::Int(x.len() as i64),
            other => return Err(err(format!("length() needs TEXT or a BLOB, got {}", other.type_name()))),
        },
        Func::Substr => {
            let s: Vec<char> = text_arg("substr", &args[0])?.chars().collect();
            let start = int_arg("substr", &args[1])?;
            let end = match args.get(2) {
                Some(l) => {
                    let l = int_arg("substr", l)?;
                    if l < 0 {
                        return Err(err("substr() needs a length that is not negative"));
                    }
                    start.saturating_add(l)
                }
                None => i64::MAX,
            };
            // characters at positions [start, end), counted from 1
            let from = (start.max(1) - 1).min(s.len() as i64) as usize;
            let to = (end.max(1) - 1).min(s.len() as i64) as usize;
            Value::Text(s[from..to.max(from)].iter().collect())
        }
        Func::Trim => trim("trim", true, true)?,
        Func::Ltrim => trim("ltrim", true, false)?,
        Func::Rtrim => trim("rtrim", false, true)?,
        Func::Replace => {
            let (s, from, to) = (text_arg("replace", &args[0])?, text_arg("replace", &args[1])?, text_arg("replace", &args[2])?);
            Value::Text(if from.is_empty() { s.to_string() } else { s.replace(from, to) })
        }
        Func::Instr => {
            let (s, sub) = (text_arg("instr", &args[0])?, text_arg("instr", &args[1])?);
            Value::Int(s.find(sub).map_or(0, |b| s[..b].chars().count() as i64 + 1))
        }
        Func::Abs => match &args[0] {
            Value::Int(i) => Value::Int(i.checked_abs().ok_or_else(|| err("integer overflow"))?),
            Value::Float(x) => Value::Float(x.abs()),
            other => return Err(err(format!("abs() needs a number, got {}", other.type_name()))),
        },
        Func::Round => {
            let x = float_arg("round", &args[0])?;
            let digits = match args.get(1) {
                Some(d) => int_arg("round", d)?.clamp(0, 15),
                None => 0,
            };
            let scale = 10f64.powi(digits as i32);
            Value::Float((x * scale).round() / scale)
        }
        Func::Floor => match &args[0] {
            Value::Int(_) => args[0].clone(),
            v => Value::Float(float_arg("floor", v)?.floor()),
        },
        Func::Ceil => match &args[0] {
            Value::Int(_) => args[0].clone(),
            v => Value::Float(float_arg("ceil", v)?.ceil()),
        },
        Func::Sign => match &args[0] {
            Value::Int(i) => Value::Int(i.signum()),
            v => {
                let x = float_arg("sign", v)?;
                Value::Int(if x > 0.0 { 1 } else if x < 0.0 { -1 } else { 0 })
            }
        },
        Func::Least | Func::Greatest => {
            let mut best = &args[0];
            for a in &args[1..] {
                let ord = a.compare(best).ok_or_else(|| err(format!("cannot compare {} with {}", a.type_name(), best.type_name())))?;
                if (f == Func::Least && ord == Ordering::Less) || (f == Func::Greatest && ord == Ordering::Greater) {
                    best = a;
                }
            }
            best.clone()
        }
        Func::VectorDims => match &args[0] {
            Value::Vector(x) => Value::Int(x.len() as i64),
            other => return Err(err(format!("vector_dims() needs a VECTOR, got {}", other.type_name()))),
        },
        Func::VectorDistance => {
            let (Value::Vector(a), Value::Vector(b)) = (&args[0], &args[1]) else {
                return Err(err(format!("vector_distance() needs two VECTORs, got {} and {}", args[0].type_name(), args[1].type_name())));
            };
            if a.len() != b.len() {
                return Err(err(format!("vector_distance() of vectors with {} and {} dimensions", a.len(), b.len())));
            }
            let metric = match args.get(2) {
                Some(m) => text_arg("vector_distance", m)?.to_ascii_lowercase(),
                None => "l2".to_string(),
            };
            let pairs = || a.iter().zip(b).map(|(x, y)| (*x as f64, *y as f64));
            Value::Float(match metric.as_str() {
                "l2" | "euclidean" => pairs().map(|(x, y)| (x - y) * (x - y)).sum::<f64>().sqrt(),
                "l1" | "manhattan" => pairs().map(|(x, y)| (x - y).abs()).sum::<f64>(),
                "dot" => -pairs().map(|(x, y)| x * y).sum::<f64>(),
                "cosine" => {
                    let (dot, aa, bb) = pairs().fold((0.0, 0.0, 0.0), |(d, p, q), (x, y)| (d + x * y, p + x * x, q + y * y));
                    if aa == 0.0 || bb == 0.0 {
                        return Ok(Value::Null);
                    }
                    1.0 - dot / (aa.sqrt() * bb.sqrt())
                }
                other => return Err(err(format!("unknown metric {other:?}; metrics: l2, l1, cosine, dot"))),
            })
        }
        Func::JsonExtract => {
            let path = text_arg("json_extract", &args[1])?;
            match &args[0] {
                Value::Json(j) => json_path(j, path)?,
                Value::Text(t) => json_path(&serde_json::from_str(t).map_err(|e| err(format!("json_extract(): the text is not JSON ({e})")))?, path)?,
                other => return Err(err(format!("json_extract() needs JSON, got {}", other.type_name()))),
            }
        }
        Func::Coalesce | Func::Concat | Func::Typeof | Func::Now | Func::Nullif => unreachable!("handled above"),
    })
}

// ---- aggregates ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggKind {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Concat,
}

pub fn agg_by_name(name: &str, star: bool, nargs: usize) -> Result<Option<AggKind>> {
    let kind = match name {
        "count" if star => return Ok(Some(AggKind::CountStar)),
        "count" => AggKind::Count,
        "sum" => AggKind::Sum,
        "avg" => AggKind::Avg,
        "min" if nargs == 1 => AggKind::Min,
        "max" if nargs == 1 => AggKind::Max,
        "group_concat" | "string_agg" => AggKind::Concat,
        _ => return Ok(None),
    };
    let ok = if kind == AggKind::Concat { (1..=2).contains(&nargs) } else { nargs == 1 };
    if !ok || star {
        return Err(err(format!("{name}() takes one argument{}", if kind == AggKind::Concat { " and an optional separator" } else { "" })));
    }
    Ok(Some(kind))
}

pub struct AggState {
    kind: AggKind,
    seen: Option<HashSet<HKey>>,
    count: i64,
    int: Option<i64>,
    float: f64,
    any_float: bool,
    best: Option<Value>,
    parts: Vec<String>,
    sep: Option<String>,
}

impl AggState {
    pub fn new(kind: AggKind, distinct: bool) -> Self {
        AggState { kind, seen: distinct.then(HashSet::new), count: 0, int: Some(0), float: 0.0, any_float: false, best: None, parts: Vec::new(), sep: None }
    }

    /// One input row: `v` is the argument (ignored for `count(*)`), `sep` a separator.
    pub fn update(&mut self, v: Value, sep: Option<Value>) -> Result<()> {
        if self.kind == AggKind::CountStar {
            self.count += 1;
            return Ok(());
        }
        if v.is_null() {
            return Ok(());
        }
        if let Some(seen) = &mut self.seen {
            if !seen.insert(HKey::of(&v)) {
                return Ok(());
            }
        }
        self.count += 1;
        match self.kind {
            AggKind::Sum | AggKind::Avg => match v {
                Value::Int(i) => {
                    self.int = self.int.and_then(|s| s.checked_add(i));
                    self.float += i as f64;
                }
                Value::Float(x) => {
                    self.any_float = true;
                    self.float += x;
                }
                other => return Err(err(format!("sum() and avg() need numbers, got {}", other.type_name()))),
            },
            AggKind::Min | AggKind::Max => {
                let better = match &self.best {
                    None => true,
                    Some(b) => {
                        let ord = v.compare(b).ok_or_else(|| err(format!("cannot compare {} with {}", v.type_name(), b.type_name())))?;
                        (self.kind == AggKind::Min && ord == Ordering::Less) || (self.kind == AggKind::Max && ord == Ordering::Greater)
                    }
                };
                if better {
                    self.best = Some(v);
                }
            }
            AggKind::Concat => {
                if self.sep.is_none() {
                    self.sep = Some(match sep {
                        Some(Value::Text(s)) => s,
                        Some(Value::Null) | None => ",".to_string(),
                        Some(other) => return Err(err(format!("the separator must be TEXT, got {}", other.type_name()))),
                    });
                }
                self.parts.push(text_of(&v)?);
            }
            AggKind::Count | AggKind::CountStar => {}
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Value> {
        Ok(match self.kind {
            AggKind::CountStar | AggKind::Count => Value::Int(self.count),
            AggKind::Sum if self.count == 0 => Value::Null,
            AggKind::Sum if self.any_float => Value::Float(self.float),
            AggKind::Sum => Value::Int(self.int.ok_or_else(|| err("integer overflow in sum()"))?),
            AggKind::Avg if self.count == 0 => Value::Null,
            AggKind::Avg => Value::Float(self.float / self.count as f64),
            AggKind::Min | AggKind::Max => self.best.unwrap_or(Value::Null),
            AggKind::Concat if self.parts.is_empty() => Value::Null,
            AggKind::Concat => Value::Text(self.parts.join(self.sep.as_deref().unwrap_or(","))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_semantics() {
        assert!(like("颱風假停班", "颱風%班", false));
        assert!(like("abc", "a_c", false) && !like("abc", "a_d", false) && !like("ABC", "abc", false) && like("ABC", "a%", true));
        assert!(like("", "%", false) && !like("a", "", false) && like("a%b", "a%", false));
        assert_eq!(arith(Op::Div, &Value::Int(7), &Value::Int(2)).unwrap(), Value::Int(3));
        assert_eq!(arith(Op::Add, &Value::Int(1), &Value::Float(0.5)).unwrap(), Value::Float(1.5));
        assert!(arith(Op::Add, &Value::Int(i64::MAX), &Value::Int(1)).is_err());
        assert!(arith(Op::Div, &Value::Int(1), &Value::Int(0)).is_err());
        assert_eq!(arith(Op::Add, &Value::Null, &Value::Int(1)).unwrap(), Value::Null);
        assert!(compare(Op::Eq, &Value::Int(1), &Value::Text("1".into())).is_err());
        assert_eq!(compare(Op::Eq, &Value::Int(1), &Value::Float(1.0)).unwrap(), Value::Bool(true));
        assert_eq!(cast(Value::Text(" 42 ".into()), Type::Int).unwrap(), Value::Int(42));
        assert_eq!(cast(Value::Float(2.0), Type::Text).unwrap(), Value::Text("2.0".into()));
        assert_eq!(call(Func::Substr, &[Value::Text("臺灣颱風".into()), Value::Int(2), Value::Int(2)]).unwrap(), Value::Text("灣颱".into()));
        assert_eq!(call(Func::Substr, &[Value::Text("abc".into()), Value::Int(0), Value::Int(2)]).unwrap(), Value::Text("a".into()));
        assert_eq!(call(Func::JsonExtract, &[Value::Json(serde_json::json!({"a": [{"b": 5}]})), Value::Text("$.a[0].b".into())]).unwrap(), Value::Int(5));
        assert_eq!(call(Func::VectorDistance, &[Value::Vector(vec![0.0, 3.0]), Value::Vector(vec![4.0, 0.0])]).unwrap(), Value::Float(5.0));
        assert_eq!(civil(1_762_819_200), "2025-11-11 00:00:00");
        let mut s = AggState::new(AggKind::Sum, false);
        for v in [Value::Int(1), Value::Null, Value::Float(0.5)] {
            s.update(v, None).unwrap();
        }
        assert_eq!(s.finish().unwrap(), Value::Float(1.5));
        let mut c = AggState::new(AggKind::Count, true);
        for v in [Value::Int(1), Value::Float(1.0), Value::Int(2)] {
            c.update(v, None).unwrap();
        }
        assert_eq!(c.finish().unwrap(), Value::Int(2));
    }
}
