//! Value-level semantics of the SQL dialect: three-valued logic, arithmetic, comparison,
//! casts, scalar functions and aggregates. What a query computes is what SQLite computes: a
//! text in arithmetic is the number it begins with, a division by zero is NULL, an integer
//! that overflows goes on as a REAL, values of different types compare in the order NULL,
//! numbers, texts, BLOBs, and TRUE and FALSE count as 1 and 0. Only storing a value is strict
//! (`Type::store`), and the types SQLite does not have (VECTOR, JSON) refuse what does not
//! fit them.

use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashSet;

use super::date::{self, Kind};
use super::json::{self, Change};
use super::parse::Op;
use super::user::{self, Collation};
use crate::error::{Error, Result};
use crate::value::{number_in, HKey, Type, Value};

pub fn err(msg: impl Into<String>) -> Error {
    Error::Invalid(format!("sql: {}", msg.into()))
}

/// A condition's value: TRUE, FALSE or unknown (NULL). A number is true unless it is 0, a
/// text or a BLOB unless the number it begins with is 0 (as in SQLite).
#[inline]
pub fn truth(v: &Value) -> Result<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        Value::Int(i) => Ok(Some(*i != 0)),
        Value::Float(f) => Ok(Some(*f != 0.0)),
        other => truth_of_text(other),
    }
}

#[inline(never)]
fn truth_of_text(v: &Value) -> Result<Option<bool>> {
    match v {
        Value::Vector(_) => Err(err("a condition must be BOOLEAN or a number, got VECTOR")),
        other => Ok(Some(other.real() != 0.0)),
    }
}

pub fn from_truth(t: Option<bool>) -> Value {
    t.map_or(Value::Null, Value::Bool)
}

pub(super) fn holds(op: Op, ord: Ordering) -> bool {
    match op {
        Op::Eq => ord == Ordering::Equal,
        Op::Ne => ord != Ordering::Equal,
        Op::Lt => ord == Ordering::Less,
        Op::Le => ord != Ordering::Greater,
        Op::Gt => ord == Ordering::Greater,
        Op::Ge => ord != Ordering::Less,
        _ => unreachable!("not a comparison"),
    }
}

/// The order of two values that are not NULL: numbers by value (TRUE and FALSE being 1 and
/// 0), texts and BLOBs by their bytes, and of different types NULL, numbers, texts, BLOBs (as
/// in SQLite). Vectors and JSON values compare with their own kind only, and only by
/// equality: None for what does not compare.
fn order(op: Op, a: &Value, b: &Value) -> Option<Ordering> {
    if let Some(o) = a.compare(b) {
        return Some(o);
    }
    match (a, b) {
        (Value::Vector(x), Value::Vector(y)) if matches!(op, Op::Eq | Op::Ne) => Some(if x == y { Ordering::Equal } else { Ordering::Less }),
        (Value::Json(x), Value::Json(y)) if matches!(op, Op::Eq | Op::Ne) => Some(if x == y { Ordering::Equal } else { Ordering::Less }),
        (Value::Vector(_) | Value::Json(_), _) | (_, Value::Vector(_) | Value::Json(_)) => None,
        _ => Some(a.sort_cmp(b)),
    }
}

#[inline]
pub fn compare(op: Op, a: &Value, b: &Value) -> Result<Value> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    // (values of one kind, the common case, before the order of types)
    if let Some(o) = a.compare(b) {
        return Ok(Value::Bool(holds(op, o)));
    }
    compare_kinds(op, a, b)
}

#[inline(never)]
fn compare_kinds(op: Op, a: &Value, b: &Value) -> Result<Value> {
    match order(op, a, b) {
        Some(o) => Ok(Value::Bool(holds(op, o))),
        None => Err(err(format!("cannot compare {} with {}; use CAST", a.type_name(), b.type_name()))),
    }
}

/// The same between values of which one comes from a place that may hold any type (a column
/// without one, a part of a JSON document): vectors and JSON values too are ordered there,
/// after the other types.
pub fn compare_loose(op: Op, a: &Value, b: &Value) -> Value {
    if a.is_null() || b.is_null() {
        return Value::Null;
    }
    Value::Bool(holds(op, a.sort_cmp(b)))
}

/// A REAL that arithmetic has computed: NaN (infinity minus infinity, ...) is NULL.
fn real_result(f: f64) -> Value {
    if f.is_nan() {
        Value::Null
    } else {
        Value::Float(f)
    }
}

/// `+ - * / %` of two integers; None where SQLite goes on in REAL (an overflow).
fn int_math(op: Op, x: i64, y: i64) -> Option<Value> {
    Some(Value::Int(match op {
        Op::Add => x.checked_add(y)?,
        Op::Sub => x.checked_sub(y)?,
        Op::Mul => x.checked_mul(y)?,
        // a division by zero is NULL
        Op::Div if y == 0 => return Some(Value::Null),
        Op::Div => x.checked_div(y)?,
        Op::Mod if y == 0 => return Some(Value::Null),
        Op::Mod => x % if y == -1 { 1 } else { y },
        _ => unreachable!("not arithmetic"),
    }))
}

/// The same in REAL, of the values as they were given (`%` takes the integers they are cut to).
fn real_math(op: Op, a: &Value, b: &Value) -> Value {
    let (x, y) = (a.real(), b.real());
    match op {
        Op::Add => real_result(x + y),
        Op::Sub => real_result(x - y),
        Op::Mul => real_result(x * y),
        Op::Div if y == 0.0 => Value::Null,
        Op::Div => real_result(x / y),
        _ => {
            let (x, y) = (a.int(), b.int());
            match y {
                0 => Value::Null,
                -1 => Value::Float(0.0),
                y => Value::Float((x % y) as f64),
            }
        }
    }
}

/// The text a value is joined as by `||` and taken as by the functions of texts: a number as
/// SQLite writes it, a BLOB as its bytes (a sequence that is not UTF-8 is replaced).
pub fn as_text(v: &Value) -> Option<Cow<'_, str>> {
    match v {
        Value::Blob(b) => Some(String::from_utf8_lossy(b)),
        v => plain_text(v),
    }
}

pub fn arith(op: Op, a: &Value, b: &Value) -> Result<Value> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    match (op, a, b) {
        (Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod, Value::Int(x), Value::Int(y)) => return Ok(int_math(op, *x, *y).unwrap_or_else(|| real_math(op, a, b))),
        (Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod, Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => return Ok(real_math(op, a, b)),
        _ => {}
    }
    if let (Value::Vector(_), _) | (_, Value::Vector(_)) = (a, b) {
        return Err(err(format!("cannot compute with {} and {}", a.type_name(), b.type_name())));
    }
    Ok(match op {
        Op::Concat => {
            let (Some(x), Some(y)) = (as_text(a), as_text(b)) else { unreachable!("not a vector") };
            Value::Text([x, y].concat())
        }
        // the bits of the integers the two are (a REAL cut to one, a text the digits it begins with)
        Op::BitAnd => Value::Int(a.int() & b.int()),
        Op::BitOr => Value::Int(a.int() | b.int()),
        Op::Shl | Op::Shr => {
            let (x, y) = (a.int(), b.int());
            // a negative count shifts the other way; beyond 63 only the sign is left
            let left = (op == Op::Shl) == (y >= 0);
            Value::Int(match (left, y.unsigned_abs()) {
                (true, n @ 0..=63) => x << n,
                (true, _) => 0,
                (false, n @ 0..=63) => x >> n,
                (false, _) => x >> 63,
            })
        }
        // a text or a BLOB is the number it begins with, TRUE and FALSE are 1 and 0
        _ => match (a.numeric(), b.numeric()) {
            (Some(Value::Int(x)), Some(Value::Int(y))) => int_math(op, x, y).unwrap_or_else(|| real_math(op, &Value::Int(x), &Value::Int(y))),
            (Some(_), Some(_)) => real_math(op, a, b),
            _ => Value::Null,
        },
    })
}

/// `-x`, which SQLite computes as `0 - x`.
pub fn negate(v: &Value) -> Result<Value> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Int(i) => Ok(i.checked_neg().map_or(Value::Float(-(*i as f64)), Value::Int)),
        Value::Float(f) => Ok(Value::Float(0.0 - f)),
        Value::Bool(b) => Ok(Value::Int(-(*b as i64))),
        other => arith(Op::Sub, &Value::Int(0), other),
    }
}

/// What LIKE ignores of the case of its operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// Of A to Z (LIKE, as in SQLite).
    Ascii,
    /// Of every letter (ILIKE).
    Every,
}

/// SQL LIKE: `%` matches any run of characters, `_` exactly one, and what follows the escape
/// character only itself. A text and a pattern end at a NUL, as C strings do in SQLite.
pub fn like(text: &str, pattern: &str, escape: Option<char>, case: Case) -> bool {
    let plain = |s: &str| s.bytes().all(|b| b != 0 && b < 0x80);
    if escape.is_none() && plain(text) && plain(pattern) {
        // most texts and patterns: without a list of their characters
        return run_like(text.as_bytes(), pattern.as_bytes(), |p| *p == b'%', |p| *p == b'_', |t, p| t.eq_ignore_ascii_case(p));
    }
    let (text, pattern) = (c_str(text), c_str(pattern));
    #[derive(PartialEq)]
    enum P {
        Any,
        One,
        Is(char),
    }
    let fold = |s: &str| -> Vec<char> {
        match case {
            Case::Ascii => s.chars().map(|c| c.to_ascii_lowercase()).collect(),
            Case::Every => s.to_lowercase().chars().collect(),
        }
    };
    let itself = |c: char| fold(c.encode_utf8(&mut [0; 4])).into_iter().map(P::Is);
    let mut p = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            // (a pattern that ends in the escape character matches nothing)
            let Some(c) = chars.next() else { return false };
            p.extend(itself(c));
            continue;
        }
        match c {
            '%' => p.push(P::Any),
            '_' => p.push(P::One),
            c => p.extend(itself(c)),
        }
    }
    run_like(&fold(text), &p, |p| *p == P::Any, |p| *p == P::One, |t, p| matches!(p, P::Is(c) if c == t))
}

fn run_like<T, P>(t: &[T], p: &[P], any: impl Fn(&P) -> bool, one: impl Fn(&P) -> bool, is: impl Fn(&T, &P) -> bool) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && any(&p[pi]) {
            star = pi;
            mark = ti;
            pi += 1;
        } else if pi < p.len() && (one(&p[pi]) || is(&t[ti], &p[pi])) {
            ti += 1;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(any)
}

/// GLOB: `*` matches any run of characters, `?` exactly one, `[a-z]` one of a set and `[^a-z]`
/// one that is not in it. Case counts. A text and a pattern end at a NUL.
pub fn glob(text: &str, pattern: &str) -> bool {
    let (text, pattern) = (c_str(text), c_str(pattern));
    enum P {
        Any,
        One,
        Is(char),
        Set(bool, Vec<(char, char)>),
        Never,
    }
    let mut p = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        p.push(match c {
            '*' => P::Any,
            '?' => P::One,
            '[' => {
                let negated = chars.next_if_eq(&'^').is_some();
                let mut set: Vec<(char, char)> = Vec::new();
                let mut closed = false;
                // a ] right behind the [ is one of the characters
                if chars.next_if_eq(&']').is_some() {
                    set.push((']', ']'));
                }
                while let Some(c) = chars.next() {
                    if c == ']' {
                        closed = true;
                        break;
                    }
                    if c == '-' && !set.is_empty() && chars.peek().is_some_and(|n| *n != ']') {
                        let last = set.len() - 1;
                        set[last].1 = chars.next().unwrap_or(c);
                        continue;
                    }
                    set.push((c, c));
                }
                if closed {
                    P::Set(negated, set)
                } else {
                    P::Never
                }
            }
            c => P::Is(c),
        });
    }
    let t: Vec<char> = text.chars().collect();
    run_like(
        &t,
        &p,
        |p| matches!(p, P::Any),
        |p| matches!(p, P::One),
        |t, p| match p {
            P::Is(c) => c == t,
            P::Set(negated, set) => set.iter().any(|(lo, hi)| lo <= t && t <= hi) != *negated,
            _ => false,
        },
    )
}

/// A float as text, as SQLite writes it: the digits it is read back from, 17 at the most.
pub fn float_text(f: f64) -> String {
    super::printf::real_text(f)
}

/// A text, a number (TRUE and FALSE being 1 and 0) or a JSON value as text; None for a blob
/// and a vector.
pub fn plain_text(v: &Value) -> Option<Cow<'_, str>> {
    Some(match v {
        Value::Text(t) => Cow::Borrowed(t),
        Value::Int(i) => Cow::Owned(i.to_string()),
        Value::Float(f) => Cow::Owned(float_text(*f)),
        Value::Bool(b) => Cow::Borrowed(if *b { "1" } else { "0" }),
        Value::Json(j) => Cow::Owned(json::text(j)),
        _ => return None,
    })
}

pub fn text_of(v: &Value) -> Result<String> {
    Ok(match v {
        Value::Vector(x) => format!("[{}]", x.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")),
        Value::Null => String::new(),
        v => as_text(v).unwrap_or_default().into_owned(),
    })
}

/// Whether a REAL is the integer `i` and small enough that SQLite takes it for one
/// (`sqlite3RealSameAsInt`).
fn same_as_int(r: f64, i: i64) -> bool {
    r == 0.0 || (r.to_bits() == (i as f64).to_bits() && (-2_251_799_813_685_248..2_251_799_813_685_248).contains(&i))
}

/// The number `CAST(x AS NUMERIC)` makes of a text or a BLOB: an integer when it is one or
/// begins with one, or is a REAL that is a small whole number; else the REAL it begins with.
fn numeric_of(b: &[u8]) -> Value {
    let (r, code) = crate::value::atof(b);
    if let (0 | 1, (i, ..=1)) = (code, crate::value::atoi(b)) {
        return Value::Int(i);
    }
    let i = crate::value::real_to_int(r);
    if same_as_int(r, i) {
        Value::Int(i)
    } else {
        Value::Float(r)
    }
}

/// CAST as SQLite does it: to INTEGER the integer a text begins with or a REAL is cut to (the
/// nearest one beyond them), to REAL the number a text begins with, to NUMERIC an integer
/// where the text is one (a REAL stays one), to TEXT a number as it is written and a BLOB's
/// bytes, to BLOB the bytes of the text. BOOLEAN, JSON and VECTOR are Qsql's own.
pub fn cast(v: Value, ty: Type) -> Result<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let fail = |v: &Value| err(format!("cannot cast {} to {}", v.type_name(), ty.name()));
    if matches!(ty, Type::Int | Type::Real | Type::Numeric | Type::Text | Type::Blob) && matches!(v, Value::Vector(_)) {
        return Err(fail(&v));
    }
    Ok(match ty {
        Type::Int => Value::Int(v.int()),
        Type::Real => Value::Float(v.real()),
        Type::Numeric => match &v {
            Value::Int(_) | Value::Float(_) => v,
            Value::Bool(b) => Value::Int(*b as i64),
            Value::Text(t) => numeric_of(t.as_bytes()),
            Value::Blob(b) => numeric_of(b),
            Value::Json(j) => numeric_of(json::text(j).as_bytes()),
            _ => return Err(fail(&v)),
        },
        Type::Any => v,
        Type::Text => Value::Text(text_of(&v)?),
        Type::Bool => match &v {
            Value::Bool(_) => v,
            Value::Int(i) => Value::Bool(*i != 0),
            Value::Float(f) => Value::Bool(*f != 0.0),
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
            other => Value::Blob(text_of(&other)?.into_bytes()),
        },
        Type::Json => Type::Json.store(v).map_err(|e| err(format!("cannot cast {e}")))?,
        Type::Vector(n) => {
            let x = match v {
                Value::Vector(x) => x,
                Value::Text(t) => serde_json::from_str::<Vec<f32>>(&t).map_err(|_| err(format!("{t:?} is not a vector like [1, 2, 3]")))?,
                Value::Json(j) => serde_json::from_value::<Vec<f32>>(*j).map_err(|_| err("the JSON value is not a list of numbers"))?,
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
    OctetLength,
    Substr,
    Trim,
    Ltrim,
    Rtrim,
    Replace,
    Instr,
    Concat,
    ConcatWs,
    Coalesce,
    Nullif,
    Iif,
    Abs,
    Round,
    Floor,
    Ceil,
    Trunc,
    Sign,
    Mod,
    Pi,
    Power,
    Log,
    Atan2,
    /// A function of one number: by its place in `MATHS`.
    Math(u8),
    Least,
    Greatest,
    /// The same over values of any type, in the order of types.
    LeastLoose,
    GreatestLoose,
    /// The same with texts compared without regard to the case of A to Z (the collation of
    /// the first argument that has one).
    LeastNoCase,
    GreatestNoCase,
    /// The same under RTRIM or a program's collation.
    LeastBy(Collation),
    GreatestBy(Collation),
    Typeof,
    VectorDistance,
    VectorDims,
    Date(Kind),
    Strftime,
    TimeDiff,
    Printf,
    Hex,
    Unhex,
    Quote,
    Char,
    Unicode,
    Random,
    RandomBlob,
    ZeroBlob,
    Glob,
    Like,
    BitNot,
    /// Its first argument (`likely()` and its like).
    Same,
    Changes,
    TotalChanges,
    LastRowid,
    Version,
    JsonExtract,
    JsonArrow,
    JsonArrowText,
    Json,
    JsonPretty,
    JsonArray,
    JsonObject,
    JsonArrayLength,
    JsonType,
    JsonValid,
    JsonQuote,
    JsonChange(Change),
    JsonRemove,
    JsonPatch,
    /// A JSON value that leaves the JSON functions, as text.
    JsonText,
    /// The same, unless the document it is made from is a JSON value (see `Ctx::document`).
    JsonOutside,
}

type Maths = (&'static str, fn(f64) -> f64);

const MATHS: [Maths; 19] = [
    ("sqrt", f64::sqrt),
    ("exp", f64::exp),
    ("ln", f64::ln),
    ("log10", f64::log10),
    ("log2", f64::log2),
    ("sin", f64::sin),
    ("cos", f64::cos),
    ("tan", f64::tan),
    ("asin", f64::asin),
    ("acos", f64::acos),
    ("atan", f64::atan),
    ("sinh", f64::sinh),
    ("cosh", f64::cosh),
    ("tanh", f64::tanh),
    ("asinh", f64::asinh),
    ("acosh", f64::acosh),
    ("atanh", f64::atanh),
    ("degrees", f64::to_degrees),
    ("radians", f64::to_radians),
];

const MANY: usize = usize::MAX;

/// The function with this name and the numbers of arguments it takes.
fn signature(name: &str) -> Option<(Func, usize, usize)> {
    Some(match name {
        "lower" => (Func::Lower, 1, 1),
        "upper" => (Func::Upper, 1, 1),
        "length" | "char_length" => (Func::Length, 1, 1),
        "octet_length" => (Func::OctetLength, 1, 1),
        "substr" | "substring" => (Func::Substr, 2, 3),
        "trim" => (Func::Trim, 1, 2),
        "ltrim" => (Func::Ltrim, 1, 2),
        "rtrim" => (Func::Rtrim, 1, 2),
        "replace" => (Func::Replace, 3, 3),
        "instr" => (Func::Instr, 2, 2),
        "concat" => (Func::Concat, 1, MANY),
        "concat_ws" => (Func::ConcatWs, 2, MANY),
        "coalesce" => (Func::Coalesce, 2, MANY),
        "ifnull" => (Func::Coalesce, 2, 2),
        "nullif" => (Func::Nullif, 2, 2),
        "iif" | "if" => (Func::Iif, 2, MANY),
        "abs" => (Func::Abs, 1, 1),
        "round" => (Func::Round, 1, 2),
        "floor" => (Func::Floor, 1, 1),
        "ceil" | "ceiling" => (Func::Ceil, 1, 1),
        "trunc" => (Func::Trunc, 1, 1),
        "sign" => (Func::Sign, 1, 1),
        "mod" => (Func::Mod, 2, 2),
        "pi" => (Func::Pi, 0, 0),
        "pow" | "power" => (Func::Power, 2, 2),
        "log" => (Func::Log, 1, 2),
        "atan2" => (Func::Atan2, 2, 2),
        "least" | "min" => (Func::Least, 1, MANY),
        "greatest" | "max" => (Func::Greatest, 1, MANY),
        "typeof" => (Func::Typeof, 1, 1),
        "vector_distance" => (Func::VectorDistance, 2, 3),
        "vector_dims" => (Func::VectorDims, 1, 1),
        "date" => (Func::Date(Kind::Date), 0, MANY),
        "time" => (Func::Date(Kind::Time), 0, MANY),
        "datetime" => (Func::Date(Kind::DateTime), 0, MANY),
        "julianday" => (Func::Date(Kind::JulianDay), 0, MANY),
        "unixepoch" => (Func::Date(Kind::UnixEpoch), 0, MANY),
        "now" | "current_timestamp" => (Func::Date(Kind::DateTime), 0, 0),
        "current_date" => (Func::Date(Kind::Date), 0, 0),
        "current_time" => (Func::Date(Kind::Time), 0, 0),
        "strftime" => (Func::Strftime, 1, MANY),
        "timediff" => (Func::TimeDiff, 2, 2),
        "printf" | "format" => (Func::Printf, 0, MANY),
        "hex" => (Func::Hex, 1, 1),
        "unhex" => (Func::Unhex, 1, 2),
        "quote" => (Func::Quote, 1, 1),
        "char" => (Func::Char, 0, MANY),
        "unicode" => (Func::Unicode, 1, 1),
        "random" => (Func::Random, 0, 0),
        "randomblob" => (Func::RandomBlob, 1, 1),
        "zeroblob" => (Func::ZeroBlob, 1, 1),
        "glob" => (Func::Glob, 2, 2),
        "like" => (Func::Like, 2, 3),
        "bit_not" => (Func::BitNot, 1, 1),
        "likely" | "unlikely" | super::parse::PLUS => (Func::Same, 1, 1),
        "likelihood" => (Func::Same, 2, 2),
        "changes" => (Func::Changes, 0, 0),
        "total_changes" => (Func::TotalChanges, 0, 0),
        "last_insert_rowid" => (Func::LastRowid, 0, 0),
        "qsql_version" => (Func::Version, 0, 0),
        "json_extract" => (Func::JsonExtract, 2, MANY),
        "json_arrow" => (Func::JsonArrow, 2, 2),
        "json_arrow_text" => (Func::JsonArrowText, 2, 2),
        "json" => (Func::Json, 1, 1),
        "json_pretty" => (Func::JsonPretty, 1, 2),
        "json_array" => (Func::JsonArray, 0, MANY),
        "json_object" => (Func::JsonObject, 0, MANY),
        "json_array_length" => (Func::JsonArrayLength, 1, 2),
        "json_type" => (Func::JsonType, 1, 2),
        "json_valid" => (Func::JsonValid, 1, 2),
        "json_quote" => (Func::JsonQuote, 1, 1),
        "json_set" => (Func::JsonChange(Change::Set), 1, MANY),
        "json_insert" => (Func::JsonChange(Change::Insert), 1, MANY),
        "json_replace" => (Func::JsonChange(Change::Replace), 1, MANY),
        "json_remove" => (Func::JsonRemove, 1, MANY),
        "json_patch" => (Func::JsonPatch, 2, 2),
        _ => (Func::Math(MATHS.iter().position(|(n, _)| *n == name)? as u8), 1, 1),
    })
}

/// Whether there is a scalar function of this name.
pub fn is_func(name: &str) -> bool {
    signature(name).is_some()
}

pub fn func_by_name(name: &str, nargs: usize) -> Result<Func> {
    let (f, lo, hi) = signature(name).ok_or_else(|| err(format!("unknown function {name}()")))?;
    if nargs < lo || nargs > hi {
        let want = if lo == hi {
            format!("{lo}")
        } else if hi == MANY {
            format!("at least {lo}")
        } else {
            format!("{lo} to {hi}")
        };
        return Err(err(format!("{name}() takes {want} argument{}, got {nargs}", if (lo, hi) == (1, 1) { "" } else { "s" })));
    }
    if (f == Func::JsonObject && nargs % 2 == 1) || (matches!(f, Func::JsonChange(_)) && nargs % 2 == 0) {
        return Err(err(format!("{name}(): names or paths, and values, come in pairs")));
    }
    Ok(f)
}

impl Func {
    /// Whether the function returns a JSON value: JSON for the JSON functions around it, and
    /// for everything else a text (`JsonText`, `JsonOutside`).
    pub fn gives_json(self) -> bool {
        matches!(self, Func::JsonExtract | Func::JsonArrow | Func::Json | Func::JsonArray | Func::JsonObject | Func::JsonQuote | Func::JsonChange(_) | Func::JsonRemove | Func::JsonPatch)
    }

    /// Whether it does so from a document that is its first argument.
    pub fn of_document(self) -> bool {
        self.gives_json() && !matches!(self, Func::Json | Func::JsonArray | Func::JsonObject | Func::JsonQuote)
    }

    /// Whether an argument that comes from a JSON function is taken as JSON, not as a text.
    pub fn takes_json(self) -> bool {
        self.gives_json() || matches!(self, Func::JsonArrowText | Func::JsonPretty | Func::JsonArrayLength | Func::JsonType | Func::JsonValid)
    }

    /// The function for arguments that may be of any type.
    pub fn loose(self) -> Func {
        match self {
            Func::Least => Func::LeastLoose,
            Func::Greatest => Func::GreatestLoose,
            f => f,
        }
    }

    /// Whether two calls with the same arguments may return different values.
    pub fn varies(self) -> bool {
        matches!(self, Func::Random | Func::RandomBlob)
    }

    /// Whether the result may be of any type, whatever the arguments are.
    pub fn any_type(self) -> bool {
        matches!(self, Func::JsonExtract | Func::JsonArrow | Func::JsonArrowText | Func::JsonOutside)
    }
}

thread_local! {
    /// What this thread's last INSERT, UPDATE or DELETE did: the rows it changed, the rows
    /// changed by all of them together, and the row number or INTEGER key of the last row
    /// inserted.
    static CHANGES: Cell<(i64, i64, i64)> = const { Cell::new((0, 0, 0)) };
    static RANDOM: Cell<u64> = const { Cell::new(0) };
}

/// Note what a statement that changes rows has done, for `changes()` and its like.
pub fn changed(rows: usize) {
    CHANGES.with(|c| {
        let (_, total, last) = c.get();
        c.set((rows as i64, total + rows as i64, last));
    });
}

/// Note the number of a row that was inserted.
pub fn inserted(rowid: i64) {
    CHANGES.with(|c| {
        let (changes, total, _) = c.get();
        c.set((changes, total, rowid));
    });
}

/// Note rows that triggers and references changed: they count in `total_changes()` only.
pub fn changed_beside(rows: usize) {
    CHANGES.with(|c| {
        let (changes, total, last) = c.get();
        c.set((changes, total + rows as i64, last));
    });
}

pub fn set_changes(to: (i64, i64, i64)) {
    CHANGES.with(|c| c.set(to));
}

/// `(changes(), total_changes(), last_insert_rowid())` of this thread.
pub fn changes() -> (i64, i64, i64) {
    CHANGES.with(Cell::get)
}

/// The next random number of this thread (splitmix64, seeded by the system).
pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    RANDOM.with(|r| {
        let mut s = r.get();
        if s == 0 {
            s = std::collections::hash_map::RandomState::new().build_hasher().finish() | 1;
        }
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        r.set(s);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    })
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02X}")).collect()
}

/// A value as an SQL literal.
pub fn quote(v: &Value) -> Result<String> {
    Ok(match v {
        Value::Null => "NULL".into(),
        Value::Bool(_) | Value::Int(_) | Value::Vector(_) => text_of(v)?,
        // the text of the REAL, which gives the same float back (SQLite 3.49 wrote 20 digits
        // after the first where 15 did not; should 17 ever not do, the shortest that does)
        Value::Float(f) if f.is_finite() => {
            let s = float_text(*f);
            if s.parse::<f64>() == Ok(*f) {
                s
            } else {
                format!("{f:?}")
            }
        }
        Value::Float(f) => (if *f > 0.0 { "9.0e+999" } else { "-9.0e+999" }).into(),
        Value::Blob(b) => format!("X'{}'", hex(b)),
        // (a text up to a NUL, where SQLite's literal of it ends)
        Value::Text(_) | Value::Json(_) => format!("'{}'", text_of(v)?.split('\0').next().unwrap_or_default().replace('\'', "''")),
    })
}

/// A text as SQLite's functions that read it as a C string see it: up to its first NUL.
#[inline]
pub fn c_str(t: &str) -> &str {
    match t.find('\0') {
        Some(end) => &t[..end],
        None => t,
    }
}

/// A text, a number as it is written, or a BLOB's bytes, as SQLite's functions take them.
fn text_arg<'a>(name: &str, v: &'a Value) -> Result<Cow<'a, str>> {
    as_text(v).ok_or_else(|| err(format!("{name}() needs TEXT, got {}", v.type_name())))
}

/// An integer as SQLite's functions take one: a REAL cut, a text by the digits it begins with.
fn int_arg(name: &str, v: &Value) -> Result<i64> {
    match v {
        Value::Vector(_) => Err(err(format!("{name}() needs an INTEGER, got VECTOR"))),
        v => Ok(v.int()),
    }
}

/// A REAL as SQLite's functions take one: a text by the number it begins with.
fn float_arg(name: &str, v: &Value) -> Result<f64> {
    match v {
        Value::Vector(_) => Err(err(format!("{name}() needs a number, got VECTOR"))),
        v => Ok(v.real()),
    }
}

/// The number of an argument that is one, or a text that is one all of it; None for any other
/// text and a BLOB, for which SQLite's functions of mathematics give NULL.
fn number_arg(v: &Value) -> Option<f64> {
    match v {
        Value::Int(_) | Value::Float(_) | Value::Bool(_) => Some(v.real()),
        Value::Text(t) => number_in(t).map(|n| n.real()),
        _ => None,
    }
}

/// A number a function has computed: outside its domain the result is NULL, as in SQLite.
fn real(f: f64) -> Value {
    if f.is_nan() {
        Value::Null
    } else {
        Value::Float(f)
    }
}

/// Characters [from, to) of `len` for `substr(x, start, count)`: counted from 1, from the end
/// for a negative start; a negative count takes what lies before the start.
fn span(len: usize, start: i64, count: Option<i64>) -> (usize, usize) {
    let len = len as i64;
    // without a count: from the start to the end, and from the beginning where the start
    // lies before it, however far (SQLite up to 3.53 gave nothing from 2^31 before it on)
    let Some(count) = count else {
        let from = if start < 0 { start.saturating_add(len).max(0) } else { (start - 1).max(0) };
        return (from.min(len) as usize, len as usize);
    };
    let (mut p1, mut p2) = (start, count);
    if p1 < 0 {
        p1 = p1.saturating_add(len);
        if p1 < 0 {
            p2 = if p2 < 0 { 0 } else { p2.saturating_add(p1) };
            p1 = 0;
        }
    } else if p1 > 0 {
        p1 -= 1;
    } else if p2 > 0 {
        p2 -= 1;
    }
    if p2 < 0 {
        p2 = if p2 < -p1 { p1 } else { p2.saturating_neg() };
        p1 -= p2;
    }
    let from = p1.min(len);
    (from as usize, p1.saturating_add(p2).clamp(from, len) as usize)
}

/// The character of `LIKE ... ESCAPE`.
pub fn escape_char(v: Option<&Value>) -> Result<Option<char>> {
    let Some(v) = v else { return Ok(None) };
    let text = text_arg("ESCAPE", v)?;
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(Some(c)),
        _ => Err(err("ESCAPE expression must be a single character")),
    }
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
        Func::ConcatWs => {
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            // (a value of no bytes is kept, as SQLite 3.53 keeps it; 3.49 left such a value
            // out with its separator)
            let parts: Vec<String> = args[1..].iter().filter(|v| !v.is_null()).map(text_of).collect::<Result<_>>()?;
            return Ok(Value::Text(parts.join(&*text_arg("concat_ws", &args[0])?)));
        }
        Func::Iif => {
            // pairs of a condition and a value, then the value when no condition holds
            for pair in args.chunks(2) {
                match pair {
                    [cond, v] => {
                        if truth(cond)? == Some(true) {
                            return Ok(v.clone());
                        }
                    }
                    last => return Ok(last[0].clone()),
                }
            }
            return Ok(Value::Null);
        }
        Func::Typeof => return Ok(Value::Text(args[0].type_name().to_ascii_lowercase())),
        Func::Nullif => {
            return Ok(match compare(Op::Eq, &args[0], &args[1])? {
                Value::Bool(true) => Value::Null,
                _ => args[0].clone(),
            })
        }
        Func::Same => return Ok(args[0].clone()),
        // (a pattern that is empty, or a BLOB that begins with a zero byte, finds nothing to
        // replace before the value to put in is looked at)
        Func::Replace if !args[0].is_null() && !args[1].is_null() && as_text(&args[1]).is_some_and(|p| p.is_empty() || p.starts_with('\0')) => return Ok(Value::Text(text_arg("replace", &args[0])?.into_owned())),
        Func::Quote => return Ok(Value::Text(quote(&args[0])?)),
        Func::Printf => {
            return Ok(match args.first() {
                None | Some(Value::Null) => Value::Null,
                Some(f) => Value::Text(super::printf::printf(&text_arg("printf", f)?, &args[1..])?),
            })
        }
        Func::Char => {
            let char_of = |v: &Value| u32::try_from(v.int()).ok().and_then(char::from_u32).unwrap_or('\u{FFFD}');
            return Ok(Value::Text(args.iter().map(char_of).collect()));
        }
        Func::Hex if args[0].is_null() => return Ok(Value::Text(String::new())),
        Func::Changes => return Ok(Value::Int(changes().0)),
        Func::TotalChanges => return Ok(Value::Int(changes().1)),
        Func::LastRowid => return Ok(Value::Int(changes().2)),
        Func::Version => return Ok(Value::from(env!("CARGO_PKG_VERSION"))),
        Func::JsonQuote => return Ok(Value::json(json::to_json(&args[0])?)),
        Func::JsonArray => return Ok(Value::json(args.iter().map(json::to_json).collect::<Result<Vec<_>>>()?.into())),
        Func::JsonObject => {
            let mut o = serde_json::Map::new();
            for pair in args.chunks(2) {
                let Value::Text(name) = &pair[0] else { return Err(err("json_object() labels must be TEXT")) };
                o.insert(name.clone(), json::to_json(&pair[1])?);
            }
            return Ok(Value::json(o.into()));
        }
        Func::JsonChange(how) => {
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            let mut doc = json::document(&args[0])?;
            json::change(&mut doc, &args[1..], how)?;
            return Ok(Value::json(doc));
        }
        Func::JsonText | Func::JsonOutside => {
            return Ok(match &args[0] {
                Value::Json(j) => Value::Text(json::text(j)),
                v => v.clone(),
            })
        }
        _ => {}
    }
    if args.iter().any(Value::is_null) {
        // (a text that is no JSON is an error whatever is asked of it)
        if matches!(f, Func::JsonExtract | Func::JsonType | Func::JsonArrayLength | Func::JsonRemove) && !args[0].is_null() {
            json::document(&args[0])?;
        }
        return Ok(Value::Null);
    }
    let trim = |name: &str, left: bool, right: bool| -> Result<Value> {
        let s = text_arg(name, &args[0])?;
        let chars: Vec<char> = match args.get(1) {
            // (the characters up to a NUL, where SQLite's text of them ends)
            Some(c) => text_arg(name, c)?.chars().take_while(|c| *c != '\0').collect(),
            None => vec![' '],
        };
        let mut out = &*s;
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
            Value::Blob(b) => Value::Int(b.len() as i64),
            Value::Vector(x) => Value::Int(x.len() as i64),
            // (the characters before the first NUL, as in SQLite)
            v => Value::Int(text_arg("length", v)?.chars().take_while(|c| *c != '\0').count() as i64),
        },
        Func::OctetLength => match &args[0] {
            Value::Blob(b) => Value::Int(b.len() as i64),
            v => Value::Int(text_arg("octet_length", v)?.len() as i64),
        },
        Func::Substr => {
            let start = int_arg("substr", &args[1])?;
            let count = args.get(2).map(|l| int_arg("substr", l)).transpose()?;
            if let Value::Blob(b) = &args[0] {
                let (from, to) = span(b.len(), start, count);
                return Ok(Value::Blob(b[from..to].to_vec()));
            }
            let whole = text_arg("substr", &args[0])?;
            let s = c_str(&whole);
            if s.is_ascii() {
                let (from, to) = span(s.len(), start, count);
                return Ok(Value::Text(s[from..to].to_string()));
            }
            let (from, to) = span(s.chars().count(), start, count);
            Value::Text(s.chars().skip(from).take(to - from).collect())
        }
        Func::Trim => trim("trim", true, true)?,
        Func::Ltrim => trim("ltrim", true, false)?,
        Func::Rtrim => trim("rtrim", false, true)?,
        Func::Replace => {
            let (s, from, to) = (text_arg("replace", &args[0])?, text_arg("replace", &args[1])?, text_arg("replace", &args[2])?);
            Value::Text(if from.is_empty() { s.to_string() } else { s.replace(&*from, &to) })
        }
        Func::Instr => {
            // (two BLOBs by their bytes; anything else as texts)
            if let (Value::Blob(s), Value::Blob(sub)) = (&args[0], &args[1]) {
                let at = if sub.is_empty() { Some(0) } else { s.windows(sub.len()).position(|w| w == sub) };
                return Ok(Value::Int(at.map_or(0, |i| i as i64 + 1)));
            }
            let (s, sub) = (text_arg("instr", &args[0])?, text_arg("instr", &args[1])?);
            Value::Int(s.find(&*sub).map_or(0, |b| s[..b].chars().count() as i64 + 1))
        }
        Func::Abs => match &args[0] {
            Value::Int(i) => Value::Int(i.checked_abs().ok_or_else(|| err("integer overflow"))?),
            Value::Bool(b) => Value::Int(*b as i64),
            // (anything else is the REAL it is read as)
            v => Value::Float(float_arg("abs", v)?.abs()),
        },
        Func::Round => {
            let x = float_arg("round", &args[0])?;
            let digits = match args.get(1) {
                Some(d) => int_arg("round", d)?.clamp(0, 30),
                None => 0,
            };
            // (a float of 2^52 and more has nothing behind the point)
            if x.is_nan() || x.abs() > 4_503_599_627_370_496.0 {
                Value::Float(x)
            } else if digits == 0 {
                // (a half goes away from zero, and what lies below a half does not: SQLite up
                // to 3.53 added a half, which took 0.49999999999999994 up to 1; through a
                // whole number, so that nothing is -0.0)
                Value::Float(x.round() as i64 as f64)
            } else {
                Value::Float(super::printf::round(x, digits as usize))
            }
        }
        // an integer, or a text that is one, stays one; what is no number is NULL
        Func::Floor | Func::Ceil | Func::Trunc => match args[0].numeric_type() {
            v @ Value::Int(_) => v,
            Value::Float(x) => Value::Float(match f {
                Func::Floor => x.floor(),
                Func::Ceil => x.ceil(),
                _ => x.trunc(),
            }),
            _ => Value::Null,
        },
        Func::Sign => match number_arg(&args[0]) {
            Some(x) => Value::Int(if x > 0.0 {
                1
            } else if x < 0.0 {
                -1
            } else {
                0
            }),
            None => Value::Null,
        },
        // (of floats, as SQLite's mod() is; `%` keeps whole numbers whole)
        Func::Mod => match (number_arg(&args[0]), number_arg(&args[1])) {
            (Some(x), Some(y)) => real(x % y),
            _ => Value::Null,
        },
        Func::Pi => Value::Float(std::f64::consts::PI),
        Func::Power => match (number_arg(&args[0]), number_arg(&args[1])) {
            (Some(x), Some(y)) => real(x.powf(y)),
            _ => Value::Null,
        },
        Func::Atan2 => match (number_arg(&args[0]), number_arg(&args[1])) {
            (Some(x), Some(y)) => real(x.atan2(y)),
            _ => Value::Null,
        },
        Func::Log => match number_arg(&args[0]) {
            // of 0 and less there is none, and in a base of 0 and less, or of 1, neither (a
            // base below 1 had none in SQLite up to 3.53, which also took the number a text
            // or a BLOB begins with for the second argument)
            Some(x) if x > 0.0 => match args.get(1) {
                None => Value::Float(x.log10()),
                Some(v) if x.ln() != 0.0 => match number_arg(v) {
                    Some(y) if y > 0.0 => real(y.ln() / x.ln()),
                    _ => Value::Null,
                },
                Some(_) => Value::Null,
            },
            _ => Value::Null,
        },
        Func::Math(i) => {
            let (name, f) = MATHS[i as usize];
            match number_arg(&args[0]) {
                // (the logarithm of 0 and less has no value)
                Some(x) if x <= 0.0 && name.starts_with('l') => Value::Null,
                Some(x) => real(f(x)),
                None => Value::Null,
            }
        }
        Func::Least | Func::Greatest | Func::LeastLoose | Func::GreatestLoose | Func::LeastNoCase | Func::GreatestNoCase | Func::LeastBy(_) | Func::GreatestBy(_) => {
            let mut best = &args[0];
            let least = matches!(f, Func::Least | Func::LeastLoose | Func::LeastNoCase | Func::LeastBy(_));
            for a in &args[1..] {
                let ord = match f {
                    Func::LeastNoCase | Func::GreatestNoCase => Some(a.sort_cmp_nocase(best)),
                    Func::LeastBy(c) | Func::GreatestBy(c) => Some(user::sort_cmp(c, a, best)),
                    Func::LeastLoose | Func::GreatestLoose => Some(a.sort_cmp(best)),
                    _ => order(Op::Lt, a, best),
                };
                let ord = ord.ok_or_else(|| err(format!("cannot compare {} with {}", a.type_name(), best.type_name())))?;
                // (of equal values min() takes the last and max() the first, as in SQLite)
                if if least { ord != Ordering::Greater } else { ord == Ordering::Greater } {
                    best = a;
                }
            }
            best.clone()
        }
        Func::Date(kind) => date::call(kind, args),
        Func::Strftime => date::strftime(c_str(&text_arg("strftime", &args[0])?), &args[1..]).unwrap_or(Value::Null),
        Func::TimeDiff => date::timediff(&args[0], &args[1]),
        Func::Hex => Value::Text(match &args[0] {
            Value::Blob(b) => hex(b),
            v => hex(text_arg("hex", v)?.as_bytes()),
        }),
        Func::Unhex => {
            let text = text_arg("unhex", &args[0])?;
            let skip = args.get(1).map(|v| text_arg("unhex", v)).transpose()?.unwrap_or_default();
            let mut out = Vec::with_capacity(text.len() / 2);
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                match c.to_digit(16) {
                    Some(hi) => match chars.next().and_then(|c| c.to_digit(16)) {
                        Some(lo) => out.push((hi << 4 | lo) as u8),
                        None => return Ok(Value::Null),
                    },
                    // (NUL is always passed over, as in SQLite)
                    None if c == '\0' || skip.contains(c) => {}
                    None => return Ok(Value::Null),
                }
            }
            Value::Blob(out)
        }
        // (a text that begins with NUL is empty to SQLite here)
        Func::Unicode => text_arg("unicode", &args[0])?.chars().next().filter(|c| *c != '\0').map_or(Value::Null, |c| Value::Int(c as i64)),
        Func::Random => Value::Int(random() as i64),
        Func::RandomBlob | Func::ZeroBlob => {
            let least = (f == Func::RandomBlob) as i64;
            let n = int_arg("randomblob", &args[0])?.max(least);
            if n > 1_000_000_000 {
                return Err(err("a blob of more than a billion bytes"));
            }
            let n = n as usize;
            Value::Blob(if f == Func::ZeroBlob { vec![0; n] } else { (0..n.div_ceil(8)).flat_map(|_| random().to_le_bytes()).take(n).collect() })
        }
        Func::Glob => Value::Bool(glob(&text_arg("glob", &args[1])?, &text_arg("glob", &args[0])?)),
        Func::Like => Value::Bool(like(&text_arg("like", &args[1])?, &text_arg("like", &args[0])?, escape_char(args.get(2))?, Case::Ascii)),
        Func::BitNot => Value::Int(!int_arg("~", &args[0])?),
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
        Func::Json => Value::json(json::document(&args[0])?),
        Func::JsonExtract => json::extract(&json::document(&args[0])?, &args[1..])?,
        Func::JsonArrow => json::arrow(&json::document(&args[0])?, &args[1], false)?,
        Func::JsonArrowText => json::arrow(&json::document(&args[0])?, &args[1], true)?,
        Func::JsonPretty => {
            let doc = json::document(&args[0])?;
            let indent = args.get(1).map(|v| text_arg("json_pretty", v)).transpose()?.unwrap_or(Cow::Borrowed("    "));
            let mut out = Vec::new();
            let mut s = serde_json::Serializer::with_formatter(&mut out, serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes()));
            serde::Serialize::serialize(&doc, &mut s).map_err(|e| err(e.to_string()))?;
            Value::Text(String::from_utf8_lossy(&out).into_owned())
        }
        Func::JsonArrayLength => json::part(&json::document(&args[0])?, args.get(1))?.map_or(Value::Null, |j| Value::Int(j.as_array().map_or(0, Vec::len) as i64)),
        Func::JsonType => json::part(&json::document(&args[0])?, args.get(1))?.map_or(Value::Null, |j| Value::from(json::type_name(j))),
        Func::JsonValid => Value::Bool(json::document(&args[0]).is_ok()),
        Func::JsonRemove => {
            let mut doc = json::document(&args[0])?;
            json::remove(&mut doc, &args[1..])?.map_or(Value::Null, |_| Value::json(doc))
        }
        Func::JsonPatch => Value::json(json::patch(json::document(&args[0])?, &json::document(&args[1])?)),
        Func::Coalesce
        | Func::Concat
        | Func::ConcatWs
        | Func::Iif
        | Func::Typeof
        | Func::Nullif
        | Func::Same
        | Func::Quote
        | Func::Printf
        | Func::Char
        | Func::Changes
        | Func::TotalChanges
        | Func::LastRowid
        | Func::Version
        | Func::JsonQuote
        | Func::JsonArray
        | Func::JsonObject
        | Func::JsonChange(_)
        | Func::JsonText
        | Func::JsonOutside => unreachable!("handled above"),
    })
}

// ---- aggregates ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggKind {
    CountStar,
    Count,
    Sum,
    Total,
    Avg,
    Min,
    Max,
    Concat,
    JsonArray,
    JsonObject,
    /// A program's (`user::Acc`, which runs it).
    User,
}

/// Whether a call of this name with so many arguments is an aggregate.
pub fn is_aggregate_name(name: &str, nargs: usize) -> bool {
    match name {
        "count" | "sum" | "total" | "avg" | "group_concat" | "string_agg" | "json_group_array" | "json_group_object" => true,
        "min" | "max" => nargs == 1,
        _ => false,
    }
}

pub fn agg_by_name(name: &str, star: bool, nargs: usize) -> Result<AggKind> {
    let kind = match name {
        // count() is count(*)
        "count" if star || nargs == 0 => return Ok(AggKind::CountStar),
        "count" => AggKind::Count,
        "sum" => AggKind::Sum,
        "total" => AggKind::Total,
        "avg" => AggKind::Avg,
        "min" => AggKind::Min,
        "max" => AggKind::Max,
        "group_concat" | "string_agg" => AggKind::Concat,
        "json_group_array" => AggKind::JsonArray,
        "json_group_object" => AggKind::JsonObject,
        _ => return Err(err(format!("{name}() is not an aggregate"))),
    };
    let (ok, want) = match kind {
        AggKind::Concat => ((1..=2).contains(&nargs), "one argument and an optional separator"),
        AggKind::JsonObject => (nargs == 2, "a name and a value"),
        _ => (nargs == 1, "one argument"),
    };
    if !ok || star {
        return Err(err(format!("{name}() takes {want}")));
    }
    Ok(kind)
}

impl AggKind {
    /// Whether the result is JSON (see `Func::gives_json`).
    pub fn gives_json(self) -> bool {
        matches!(self, AggKind::JsonArray | AggKind::JsonObject)
    }

    /// Whether the states of two runs of rows can be put together into that of both.
    pub fn merges(self) -> bool {
        !matches!(self, AggKind::Concat | AggKind::JsonArray | AggKind::JsonObject)
    }
}

/// A sum of floats that keeps what each addition rounds away (Neumaier).
#[derive(Clone, Copy, Debug, Default)]
struct Sum {
    sum: f64,
    lost: f64,
}

impl Sum {
    /// The two floats that are this integer together: a large one has more digits than a
    /// float (as SQLite divides it, so that a sum of large integers ends in the same digits).
    fn parts(i: i64) -> (f64, f64) {
        if i.unsigned_abs() < 1 << 52 {
            return (i as f64, 0.0);
        }
        let small = i % 16384;
        ((i - small) as f64, small as f64)
    }

    fn add_int(&mut self, i: i64) {
        let (big, small) = Sum::parts(i);
        self.add(big);
        if small != 0.0 {
            self.add(small);
        }
    }

    fn add(&mut self, x: f64) {
        let t = self.sum + x;
        if t.is_finite() {
            self.lost += if self.sum.abs() > x.abs() { (self.sum - t) + x } else { (x - t) + self.sum };
        }
        self.sum = t;
    }

    fn value(&self) -> f64 {
        self.sum + self.lost
    }
}

#[derive(Clone)]
pub struct AggState {
    kind: AggKind,
    /// The collation of min() and max(), and of DISTINCT.
    fold: Collation,
    seen: Option<HashSet<HKey>>,
    count: i64,
    /// The sum while every value was an integer and it fits one.
    int: i64,
    /// The sum once one was not, or it did not.
    float: Option<Sum>,
    any_float: bool,
    best: Option<Value>,
    text: Option<String>,
    json: Vec<(String, serde_json::Value)>,
}

impl AggState {
    pub fn new(kind: AggKind, distinct: bool, fold: Collation) -> Self {
        AggState { kind, fold, seen: distinct.then(HashSet::new), count: 0, int: 0, float: None, any_float: false, best: None, text: None, json: Vec::new() }
    }

    /// One input row: the values of the arguments (none for `count(*)`).
    pub fn update(&mut self, args: &[Value]) -> Result<()> {
        let Some(v) = args.first() else {
            self.count += 1;
            return Ok(());
        };
        if v.is_null() && !self.kind.gives_json() {
            return Ok(());
        }
        if let Some(seen) = &mut self.seen {
            let key = if self.fold == Collation::Binary { HKey::of(v) } else { user::hkey(self.fold, v.clone()) };
            if !seen.insert(key) {
                return Ok(());
            }
        }
        self.count += 1;
        match self.kind {
            // (a text that is an integer all of it adds as one; any other text, and a BLOB, as
            // the REAL it is read as, as in SQLite)
            AggKind::Sum | AggKind::Total | AggKind::Avg => match v {
                Value::Int(i) => self.add_int(*i),
                Value::Bool(b) => self.add_int(*b as i64),
                Value::Text(t) if matches!(number_in(t), Some(Value::Int(_))) => self.add_int(v.int()),
                Value::Vector(_) => return Err(err("sum(), total() and avg() need numbers, got VECTOR")),
                other => {
                    self.any_float = true;
                    self.as_float().add(other.real());
                }
            },
            AggKind::Min | AggKind::Max => {
                if self.best.as_ref().is_none_or(|b| self.better(v, b)) {
                    self.best = Some(v.clone());
                }
            }
            AggKind::Concat => match &mut self.text {
                None => self.text = Some(text_of(v)?),
                Some(t) => {
                    match args.get(1) {
                        None => t.push(','),
                        Some(sep) => t.push_str(&text_of(sep)?),
                    }
                    t.push_str(&text_of(v)?);
                }
            },
            AggKind::JsonArray => self.json.push((String::new(), json::to_json(v)?)),
            AggKind::JsonObject => {
                // any value names a member by its text, as in SQLite; a NULL, of which SQLite
                // makes an object that is no JSON, is refused
                if v.is_null() {
                    return Err(err("json_group_object() labels must not be NULL"));
                }
                self.json.push((text_of(v)?, json::to_json(&args[1])?));
            }
            AggKind::Count | AggKind::CountStar => {}
            AggKind::User => unreachable!("a program's aggregate is run by user::Acc"),
        }
        Ok(())
    }

    /// Whether `update` would make this value the least (or greatest) one so far.
    pub fn takes(&self, args: &[Value]) -> bool {
        args.first().is_some_and(|v| !v.is_null() && self.best.as_ref().is_none_or(|b| self.better(v, b)))
    }

    fn as_float(&mut self) -> &mut Sum {
        let int = self.int;
        self.float.get_or_insert_with(|| {
            let (sum, lost) = Sum::parts(int);
            Sum { sum, lost }
        })
    }

    fn add_int(&mut self, i: i64) {
        match (&mut self.float, self.int.checked_add(i)) {
            (None, Some(s)) => self.int = s,
            _ => self.as_float().add_int(i),
        }
    }

    fn better(&self, v: &Value, than: &Value) -> bool {
        let ord = user::sort_cmp(self.fold, v, than);
        ord == if self.kind == AggKind::Min { Ordering::Less } else { Ordering::Greater }
    }

    /// Add what another state has seen, after what this one has (`AggKind::merges`).
    pub fn merge(&mut self, other: &AggState) {
        self.count += other.count;
        self.any_float |= other.any_float;
        match &other.float {
            Some(s) => {
                let mine = self.as_float();
                mine.add(s.sum);
                mine.add(s.lost);
            }
            None => self.add_int(other.int),
        }
        if let Some(v) = &other.best {
            if self.best.as_ref().is_none_or(|b| self.better(v, b)) {
                self.best = Some(v.clone());
            }
        }
    }

    pub fn finish(self) -> Result<Value> {
        let sum = || self.float.map_or(self.int as f64, |s| s.value());
        Ok(match self.kind {
            AggKind::CountStar | AggKind::Count => Value::Int(self.count),
            AggKind::Total => Value::Float(sum()),
            AggKind::Sum | AggKind::Avg if self.count == 0 => Value::Null,
            AggKind::Sum if self.any_float => Value::Float(sum()),
            AggKind::Sum if self.float.is_some() => return Err(err("integer overflow")),
            AggKind::Sum => Value::Int(self.int),
            AggKind::Avg => Value::Float(sum() / self.count as f64),
            AggKind::Min | AggKind::Max => self.best.unwrap_or(Value::Null),
            AggKind::Concat => self.text.map_or(Value::Null, Value::Text),
            AggKind::JsonArray => Value::json(self.json.into_iter().map(|(_, v)| v).collect::<Vec<_>>().into()),
            AggKind::JsonObject => Value::json(self.json.into_iter().collect::<serde_json::Map<_, _>>().into()),
            AggKind::User => unreachable!("a program's aggregate is run by user::Acc"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_semantics() {
        let l = |t: &str, p: &str| like(t, p, None, Case::Ascii);
        assert!(l("颱風假停班", "颱風%班") && l("abc", "a_c") && !l("abc", "a_d") && l("ABC", "abc") && l("ABC", "a%"));
        assert!(l("", "%") && !l("a", "") && l("a%b", "a%") && l("É", "É") && !l("É", "é") && like("É", "é", None, Case::Every));
        assert!(like("50%", "50!%", Some('!'), Case::Ascii) && !like("505", "50!%", Some('!'), Case::Ascii) && !like("a", "a!", Some('!'), Case::Ascii));
        assert!(glob("amy", "[a-c]*") && !glob("dave", "[a-c]*") && glob("dave", "[^a-c]*") && !glob("Amy", "amy") && glob("a]b", "a[]]b") && glob("a-b", "a[x-]b") && !glob("a", "[a"));
        assert_eq!(arith(Op::Div, &Value::Int(7), &Value::Int(2)).unwrap(), Value::Int(3));
        assert_eq!(arith(Op::Add, &Value::Int(1), &Value::Float(0.5)).unwrap(), Value::Float(1.5));
        assert_eq!(arith(Op::Add, &Value::Bool(true), &Value::Int(1)).unwrap(), Value::Int(2));
        // as in SQLite: an overflow goes on in REAL, a division by zero is NULL, a text is the
        // number it begins with
        assert_eq!(arith(Op::Add, &Value::Int(i64::MAX), &Value::Int(1)).unwrap(), Value::Float(9.223_372_036_854_775_8e18));
        assert_eq!(arith(Op::Div, &Value::Int(1), &Value::Int(0)).unwrap(), Value::Null);
        assert_eq!(arith(Op::Mod, &Value::Float(5.5), &Value::Float(0.5)).unwrap(), Value::Null);
        assert_eq!(arith(Op::Add, &Value::Text("1".into()), &Value::Int(1)).unwrap(), Value::Int(2));
        assert_eq!(arith(Op::Mul, &Value::Text(" 12abc".into()), &Value::Int(2)).unwrap(), Value::Int(24));
        assert_eq!(arith(Op::Add, &Value::Text("1.5x".into()), &Value::Int(1)).unwrap(), Value::Float(2.5));
        assert_eq!(arith(Op::Mod, &Value::Text("1e3".into()), &Value::Int(7)).unwrap(), Value::Float(1.0));
        assert_eq!(arith(Op::BitAnd, &Value::Float(5.7), &Value::Int(3)).unwrap(), Value::Int(1));
        assert_eq!(negate(&Value::Int(i64::MIN)).unwrap(), Value::Float(9.223_372_036_854_775_8e18));
        assert_eq!(arith(Op::Shl, &Value::Int(1), &Value::Int(64)).unwrap(), Value::Int(0));
        assert_eq!(arith(Op::Shr, &Value::Int(-8), &Value::Int(1)).unwrap(), Value::Int(-4));
        assert_eq!(arith(Op::Shr, &Value::Int(1), &Value::Int(-4)).unwrap(), Value::Int(16));
        assert_eq!(arith(Op::Add, &Value::Null, &Value::Int(1)).unwrap(), Value::Null);
        assert_eq!(arith(Op::Concat, &Value::Text("n".into()), &Value::Float(1.5)).unwrap(), Value::Text("n1.5".into()));
        assert_eq!(compare(Op::Eq, &Value::Int(1), &Value::Text("1".into())).unwrap(), Value::Bool(false));
        assert_eq!(compare(Op::Lt, &Value::Text("a".into()), &Value::Blob(vec![0])).unwrap(), Value::Bool(true));
        assert!(compare(Op::Lt, &Value::Vector(vec![1.0]), &Value::Int(1)).is_err());
        assert_eq!([truth(&Value::from("1abc")).unwrap(), truth(&Value::from("0x1")).unwrap(), truth(&Value::Blob(b"2".to_vec())).unwrap()], [Some(true), Some(false), Some(true)]);
        assert_eq!(compare_loose(Op::Lt, &Value::Int(1), &Value::Text("1".into())), Value::Bool(true));
        assert_eq!(compare(Op::Eq, &Value::Int(1), &Value::Float(1.0)).unwrap(), Value::Bool(true));
        assert_eq!(compare(Op::Eq, &Value::Bool(true), &Value::Int(1)).unwrap(), Value::Bool(true));
        assert_eq!(cast(Value::Text(" 42 ".into()), Type::Int).unwrap(), Value::Int(42));
        assert_eq!(cast(Value::Float(2.0), Type::Text).unwrap(), Value::Text("2.0".into()));
        assert_eq!([cast(Value::from("12abc"), Type::Int).unwrap(), cast(Value::Float(1e20), Type::Int).unwrap(), cast(Value::from("1e5"), Type::Int).unwrap()], [Value::Int(12), Value::Int(i64::MAX), Value::Int(1)]);
        assert_eq!([cast(Value::Float(5.0), Type::Numeric).unwrap(), cast(Value::from("5.0"), Type::Numeric).unwrap(), cast(Value::from("2020-01-01"), Type::Numeric).unwrap()], [Value::Float(5.0), Value::Int(5), Value::Int(2020)]);
        assert_eq!(call(Func::JsonExtract, &[Value::json(serde_json::json!({"a": [{"b": 5}]})), Value::Text("$.a[0].b".into())]).unwrap(), Value::Int(5));
        assert_eq!(call(Func::VectorDistance, &[Value::Vector(vec![0.0, 3.0]), Value::Vector(vec![4.0, 0.0])]).unwrap(), Value::Float(5.0));
    }

    #[test]
    fn parts_of_a_text() {
        let sub = |s: &str, a: i64, n: Option<i64>| {
            let mut args = vec![Value::from(s), Value::Int(a)];
            args.extend(n.map(Value::Int));
            match call(Func::Substr, &args).unwrap() {
                Value::Text(t) => t,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!((sub("臺灣颱風", 2, Some(2)), sub("abc", 0, Some(2)), sub("abcdef", -3, Some(2))), ("灣颱".into(), "a".into(), "de".into()));
        assert_eq!((sub("abc", -5, Some(3)), sub("abc", -10, Some(3)), sub("abc", 2, None), sub("abc", 0, None)), ("a".into(), "".into(), "bc".into(), "abc".into()));
        assert_eq!((sub("abcdef", 4, Some(-2)), sub("abcdef", 2, Some(-5)), sub("abcdef", -1, Some(-2)), sub("abc", 9, Some(2))), ("bc".into(), "a".into(), "de".into(), "".into()));
    }

    #[test]
    fn numbers_as_text() {
        let t = |f: f64| float_text(f);
        assert_eq!([t(1.0), t(0.1 + 0.2), t(1e20), t(-1.5e-7), t(123456789012345.0), t(1e15), t(0.0001), t(f64::INFINITY)], ["1.0", "0.30000000000000004", "1.0e+20", "-1.5e-07", "123456789012345.0", "1000000000000000.0", "0.0001", "Inf"]);
        assert_eq!([t(0.1), t(1e16), t(1e17), t(1.0 / 3.0), t(4.35), t(5e-324)], ["0.1", "10000000000000000.0", "1.0e+17", "0.33333333333333332", "4.35", "4.9406564584124654e-324"]);
    }

    #[test]
    fn aggregates() {
        let run = |kind, distinct, vals: &[Value]| {
            let mut s = AggState::new(kind, distinct, Collation::Binary);
            for v in vals {
                s.update(std::slice::from_ref(v)).unwrap();
            }
            s.finish()
        };
        assert_eq!(run(AggKind::Sum, false, &[Value::Int(1), Value::Null, Value::Float(0.5)]).unwrap(), Value::Float(1.5));
        assert_eq!(run(AggKind::Count, true, &[Value::Int(1), Value::Float(1.0), Value::Int(2)]).unwrap(), Value::Int(2));
        assert_eq!(run(AggKind::Sum, false, &[]).unwrap(), Value::Null);
        assert_eq!(run(AggKind::Total, false, &[]).unwrap(), Value::Float(0.0));
        assert!(run(AggKind::Sum, false, &[Value::Int(i64::MAX), Value::Int(1)]).is_err());
        assert_eq!(run(AggKind::Sum, false, &(0..10).map(|_| Value::Float(0.1)).collect::<Vec<_>>()).unwrap(), Value::Float(1.0));
        // a run of rows in two parts gives what it gives in one
        for kind in [AggKind::Count, AggKind::Sum, AggKind::Avg, AggKind::Min, AggKind::Max, AggKind::Total] {
            let vals: Vec<Value> = [3, 1, 4, 1, 5].iter().map(|i| Value::Int(*i)).collect();
            for cut in 0..=5 {
                let mut a = AggState::new(kind, false, Collation::Binary);
                let mut b = a.clone();
                vals[..cut].iter().for_each(|v| a.update(std::slice::from_ref(v)).unwrap());
                vals[cut..].iter().for_each(|v| b.update(std::slice::from_ref(v)).unwrap());
                a.merge(&b);
                assert_eq!(a.finish().unwrap(), run(kind, false, &vals).unwrap());
            }
        }
    }
}
