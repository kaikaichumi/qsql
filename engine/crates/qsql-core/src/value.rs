//! SQL values (E7): what a table cell, a parameter and a result cell hold, the column types,
//! and the two encodings a value has on disk.
//!
//! The row encoding is compact and self-describing (a column count, then one tagged value per
//! column), so a row written before a column was added still decodes. The key encoding is
//! order-preserving: comparing two encoded keys byte by byte gives the order of the values
//! (NULL first, then by value), and encodings concatenate into composite keys.

use std::cmp::Ordering;

use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};

use crate::error::{Error, Result};
use crate::vectors::Arrays;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
    Vector(Vec<f32>),
    /// (Apart from the value: a JSON document is 72 bytes before it holds anything, and with
    /// it inside every value was, the numbers and the texts of every row a statement reads.)
    Json(Box<serde_json::Value>),
}

impl Value {
    /// A JSON value.
    pub fn json(j: serde_json::Value) -> Self {
        Value::Json(Box::new(j))
    }
}

impl From<Vec<f32>> for Value {
    fn from(v: Vec<f32>) -> Self {
        Value::Vector(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Text(v.to_string())
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}

/// Results as JSON: numbers, strings, booleans and null as themselves, a vector as a list of
/// numbers, a blob as `{"$blob": "<base64>"}`.
impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Value::Null => s.serialize_unit(),
            Value::Bool(b) => s.serialize_bool(*b),
            Value::Int(i) => s.serialize_i64(*i),
            Value::Float(f) => s.serialize_f64(*f),
            Value::Text(t) => s.serialize_str(t),
            Value::Blob(b) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("$blob", &base64(b))?;
                m.end()
            }
            Value::Vector(v) => {
                let mut seq = s.serialize_seq(Some(v.len()))?;
                for x in v {
                    seq.serialize_element(x)?;
                }
                seq.end()
            }
            Value::Json(j) => j.serialize(s),
        }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        if c == b'=' {
            break;
        }
        let v = B64.iter().position(|&b| b == c)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

impl Value {
    /// A parameter or cell from JSON: a list of numbers is a vector, `{"$blob": "<base64>"}` a
    /// blob, any other object or list a JSON value.
    pub fn from_json(v: &serde_json::Value) -> Value {
        match v {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(*b),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(i) => Value::Int(i),
                None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            serde_json::Value::String(s) => Value::Text(s.clone()),
            serde_json::Value::Array(a) if !a.is_empty() && a.iter().all(serde_json::Value::is_number) => Value::Vector(a.iter().map(|x| x.as_f64().unwrap_or(f64::NAN) as f32).collect()),
            serde_json::Value::Object(o) if o.len() == 1 && o.get("$blob").is_some_and(serde_json::Value::is_string) => match unbase64(o["$blob"].as_str().unwrap_or("")) {
                Some(b) => Value::Blob(b),
                None => Value::json(v.clone()),
            },
            other => Value::json(other.clone()),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOLEAN",
            Value::Int(_) => "INTEGER",
            Value::Float(_) => "REAL",
            Value::Text(_) => "TEXT",
            Value::Blob(_) => "BLOB",
            Value::Vector(_) => "VECTOR",
            Value::Json(_) => "JSON",
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    fn rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Bool(_) | Value::Int(_) | Value::Float(_) => 2,
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
            Value::Vector(_) => 5,
            Value::Json(_) => 6,
        }
    }

    /// TRUE and FALSE as the numbers 1 and 0, which is how they compare with numbers and count
    /// in sums; every other value as it is.
    pub fn as_number(&self) -> std::borrow::Cow<'_, Value> {
        match self {
            Value::Bool(b) => std::borrow::Cow::Owned(Value::Int(*b as i64)),
            v => std::borrow::Cow::Borrowed(v),
        }
    }

    /// The order of two non-NULL values of comparable types (numbers with numbers, TRUE being 1
    /// and FALSE 0; otherwise the same type); None for a NULL or for types that do not compare.
    #[inline]
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Bool(a), Value::Int(b)) => Some((*a as i64).cmp(b)),
            (Value::Int(a), Value::Bool(b)) => Some(a.cmp(&(*b as i64))),
            (Value::Bool(a), Value::Float(b)) => Some(int_float(*a as i64, *b)),
            (Value::Float(a), Value::Bool(b)) => Some(int_float(*b as i64, *a).reverse()),
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Float(a), Value::Float(b)) => Some(a.partial_cmp(b).unwrap_or_else(|| a.total_cmp(b))),
            (Value::Int(a), Value::Float(b)) => Some(int_float(*a, *b)),
            (Value::Float(a), Value::Int(b)) => Some(int_float(*b, *a).reverse()),
            (Value::Text(a), Value::Text(b)) => Some(a.as_bytes().cmp(b.as_bytes())),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Blob(a), Value::Blob(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    /// A total order for sorting: NULL first, then by type, then by value.
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        if let Some(o) = self.compare(other) {
            return o;
        }
        self.rank().cmp(&other.rank()).then_with(|| match (self, other) {
            (Value::Vector(a), Value::Vector(b)) => a.iter().map(|x| x.to_bits()).cmp(b.iter().map(|x| x.to_bits())),
            (Value::Json(a), Value::Json(b)) => a.to_string().cmp(&b.to_string()),
            _ => Ordering::Equal,
        })
    }

    /// `sort_cmp` with texts compared without regard to the case of A to Z.
    pub fn sort_cmp_nocase(&self, other: &Value) -> Ordering {
        match (self, other) {
            (Value::Text(a), Value::Text(b)) => a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase())),
            _ => self.sort_cmp(other),
        }
    }

    /// A text with A to Z in lower case; every other value as it is.
    pub fn fold(self) -> Value {
        match self {
            Value::Text(mut t) => {
                t.make_ascii_lowercase();
                Value::Text(t)
            }
            v => v,
        }
    }
}

/// Compare an integer with a float exactly (a float cannot represent every i64).
fn int_float(a: i64, b: f64) -> Ordering {
    if b.is_nan() {
        return Ordering::Less;
    }
    if b >= 9.223_372_036_854_775_8e18 {
        return Ordering::Less;
    }
    if b < -9.223_372_036_854_775_8e18 {
        return Ordering::Greater;
    }
    let t = b.trunc();
    match a.cmp(&(t as i64)) {
        Ordering::Equal => 0.0f64.partial_cmp(&(b - t)).unwrap_or(Ordering::Equal),
        o => o,
    }
}

/// A value as a hashable key under SQL equality: 1, 1.0 and TRUE are the same key, NULLs are
/// equal to each other (the grouping rule).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HKey {
    Null,
    Int(i64),
    Float(u64),
    Text(String),
    Blob(Vec<u8>),
    Other(String),
}

/// JSON as text with the members of every object sorted: two objects are equal whatever the
/// order they are written in.
fn in_order(j: &serde_json::Value, out: &mut String) {
    use serde_json::Value as Json;
    match j {
        Json::Object(o) => {
            let mut members: Vec<_> = o.iter().collect();
            members.sort_by_key(|(k, _)| *k);
            out.push('{');
            for (k, v) in members {
                out.push_str(&Json::from(k.as_str()).to_string());
                out.push(':');
                in_order(v, out);
                out.push(',');
            }
            out.push('}');
        }
        Json::Array(a) => {
            out.push('[');
            for v in a {
                in_order(v, out);
                out.push(',');
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

impl HKey {
    pub fn of(v: &Value) -> HKey {
        match v {
            Value::Null => HKey::Null,
            Value::Bool(b) => HKey::Int(*b as i64),
            Value::Int(i) => HKey::Int(*i),
            Value::Float(f) => {
                if f.fract() == 0.0 && *f >= -9_223_372_036_854_775_808.0 && *f < 9_223_372_036_854_775_808.0 {
                    HKey::Int(*f as i64)
                } else {
                    HKey::Float(f.to_bits())
                }
            }
            Value::Text(t) => HKey::Text(t.clone()),
            Value::Blob(b) => HKey::Blob(b.clone()),
            Value::Vector(v) => HKey::Blob(v.iter().flat_map(|x| x.to_le_bytes()).collect()),
            Value::Json(j) => {
                let mut s = String::new();
                in_order(j, &mut s);
                HKey::Other(s)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Type {
    Bool,
    Int,
    Real,
    Text,
    Blob,
    /// f32 components; the dimension is checked on every write.
    Vector(u32),
    Json,
    /// INTEGER or REAL, whichever the value is (a whole REAL is kept as an INTEGER).
    Numeric,
    /// Whatever is given: a column without a type, or with a type that has no rules here
    /// (DATE, DATETIME, ...).
    Any,
}

impl Type {
    pub fn name(&self) -> String {
        match self {
            Type::Bool => "BOOLEAN".into(),
            Type::Int => "INTEGER".into(),
            Type::Real => "REAL".into(),
            Type::Text => "TEXT".into(),
            Type::Blob => "BLOB".into(),
            Type::Vector(n) => format!("VECTOR({n})"),
            Type::Json => "JSON".into(),
            Type::Numeric => "NUMERIC".into(),
            Type::Any => "ANY".into(),
        }
    }

    /// Whether a column of the type may hold numbers of both kinds, or values of several
    /// types: its keys are encoded so that 2 lies between 1.5 and 2.5.
    pub fn mixed(&self) -> bool {
        matches!(self, Type::Numeric | Type::Any)
    }

    /// The value as this type stores it, or why it cannot be stored: an integer widens to
    /// REAL, a whole REAL narrows to INTEGER, TRUE and FALSE are the numbers 1 and 0 and the
    /// other way round, a text that is a number becomes one in a column of numbers and a
    /// number its text in one of texts, JSON text is parsed; nothing else converts implicitly.
    /// (These are the conversions of SQLite's STRICT tables.)
    pub fn store(&self, v: Value) -> std::result::Result<Value, String> {
        let got = v.type_name();
        let v = match (self, v) {
            (Type::Int | Type::Real | Type::Numeric, Value::Text(t)) => number_in(&t).ok_or_else(|| format!("cannot store TEXT value in {} column", self.name()))?,
            (Type::Text, v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => Value::Text(crate::sql::plain_text(&v)),
            (_, v) => v,
        };
        match (self, v) {
            (_, Value::Null) => Ok(Value::Null),
            (Type::Bool, v @ Value::Bool(_)) => Ok(v),
            (Type::Bool, Value::Int(i @ (0 | 1))) => Ok(Value::Bool(i == 1)),
            (Type::Int, Value::Bool(b)) => Ok(Value::Int(b as i64)),
            (Type::Real, Value::Bool(b)) => Ok(Value::Float(b as i64 as f64)),
            (Type::Numeric | Type::Any, Value::Bool(b)) => Ok(Value::Int(b as i64)),
            (Type::Numeric | Type::Any, Value::Float(f)) if f.is_nan() => Err("NaN cannot be stored".into()),
            (Type::Numeric, Value::Float(f)) if f.fract() == 0.0 && (-9.2e18..=9.2e18).contains(&f) => Ok(Value::Int(f as i64)),
            (Type::Numeric, v @ (Value::Int(_) | Value::Float(_))) => Ok(v),
            (Type::Any, v) => Ok(v),
            (Type::Int, v @ Value::Int(_)) => Ok(v),
            (Type::Int, Value::Float(f)) if f.fract() == 0.0 && (-9.2e18..=9.2e18).contains(&f) => Ok(Value::Int(f as i64)),
            (Type::Real, Value::Float(f)) if f.is_nan() => Err("NaN cannot be stored".into()),
            // (a REAL column has one zero, as in SQLite)
            (Type::Real, Value::Float(f)) => Ok(Value::Float(f + 0.0)),
            (Type::Real, Value::Int(i)) => Ok(Value::Float(i as f64)),
            (Type::Text, v @ Value::Text(_)) => Ok(v),
            (Type::Blob, v @ Value::Blob(_)) => Ok(v),
            (Type::Vector(n), Value::Vector(x)) => {
                if x.len() != *n as usize {
                    return Err(format!("a vector of {} dimensions for VECTOR({n})", x.len()));
                }
                if x.iter().any(|c| !c.is_finite()) {
                    return Err("a vector with NaN or infinity".into());
                }
                Ok(Value::Vector(x))
            }
            (Type::Json, v @ Value::Json(_)) => Ok(v),
            (Type::Json, Value::Text(t)) => serde_json::from_str(&t).map(Value::json).map_err(|e| format!("text that is not JSON ({e})")),
            (Type::Json, Value::Bool(b)) => Ok(Value::json(b.into())),
            (Type::Json, Value::Int(i)) => Ok(Value::json(i.into())),
            (Type::Json, Value::Float(f)) => Ok(Value::json(f.into())),
            _ => Err(format!("cannot store {got} value in {} column", self.name())),
        }
    }
}

/// The number a text is: all of it, but for spaces around it (what SQLite's
/// `applyNumericAffinity` takes for one: the word `inf` is an infinity to arithmetic and to
/// CAST, and a text here).
pub fn number_in(text: &str) -> Option<Value> {
    match atof(text.as_bytes()) {
        (_, ..=0) => None,
        (r, _) if r.is_infinite() && !text.bytes().any(|b| b.is_ascii_digit()) => None,
        (r, 1) => Some(match atoi(text.as_bytes()) {
            (i, 0) => Value::Int(i),
            _ => Value::Float(r),
        }),
        (r, _) => Some(Value::Float(r)),
    }
}

// ---- texts as numbers, as SQLite reads them ----

fn space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// What SQLite's `sqlite3AtoF` makes of a text: the value of the longest start of it that is a
/// number (0.0 when none is), and whether all of it but for spaces around it is a number (1
/// for an integer, 2 for one with a point or an exponent), only a start of it is one with a
/// point or an exponent (-1), or neither (0).
///
/// The value is SQLite's (3.53 and later): the float nearest to the first 19 or 20 digits,
/// and what follows them counts for the size of the number only, so
/// `3500000000000000.2500001` is 3500000000000000.0. The text `inf` behind a sign, in any
/// case and with nothing after it, is an infinity (3.55).
pub fn atof(b: &[u8]) -> (f64, i8) {
    let n = b.len();
    let mut i = 0;
    while i < n && space(b[i]) {
        i += 1;
    }
    if i >= n {
        return (0.0, 0);
    }
    let negative = b[i] == b'-';
    if matches!(b[i], b'-' | b'+') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let from = *i;
        while *i < n && b[*i].is_ascii_digit() {
            *i += 1;
        }
        from..*i
    };
    let whole = digits(&mut i);
    if whole.is_empty() && b[i..].eq_ignore_ascii_case(b"inf") {
        return (if negative { f64::NEG_INFINITY } else { f64::INFINITY }, 2);
    }
    let mut kind = 1;
    let mut fraction = i..i;
    if i < n && b[i] == b'.' {
        i += 1;
        kind += 1;
        fraction = digits(&mut i);
    }
    let (mut exponent, mut valid) = (0i32, true);
    if i < n && matches!(b[i], b'e' | b'E') {
        i += 1;
        kind += 1;
        valid = false;
        let minus = i < n && b[i] == b'-';
        if i < n && matches!(b[i], b'-' | b'+') {
            i += 1;
        }
        for d in &b[digits(&mut i)] {
            exponent = (exponent * 10 + (d - b'0') as i32).min(10_000);
            valid = true;
        }
        if minus {
            exponent = -exponent;
        }
    }
    while i < n && space(b[i]) {
        i += 1;
    }
    let count = whole.len() + fraction.len();
    let code = if i == n && count > 0 && valid {
        kind
    } else if kind >= 2 && (kind == 3 || valid) && count > 0 {
        -1
    } else {
        0
    };
    if count == 0 {
        return (0.0, code);
    }
    // the digits as a whole number of 64 bits and a power of ten: once the number is full,
    // the digits that follow are left out
    const FULL: u64 = (u64::MAX - 9) / 10;
    let (mut s, mut d) = (0u64, exponent as i64);
    for (at, c) in b[whole.clone()].iter().enumerate() {
        s = s * 10 + (c - b'0') as u64;
        if s >= FULL && at > 0 {
            d += (whole.len() - at - 1) as i64;
            break;
        }
    }
    for c in &b[fraction] {
        if s < FULL {
            s = s * 10 + (c - b'0') as u64;
            d -= 1;
        }
    }
    let r = if s == 0 { 0.0 } else { crate::fp::from_decimal(s, d.clamp(-100_000, 100_000) as i32) };
    (if negative { -r } else { r }, code)
}

/// What SQLite's `sqlite3Atoi64` makes of a text: the integer its digits at the start make
/// (the nearest integer when they are too many), and whether that is all of it but for spaces
/// (0), there is more after the digits (1), there are no digits (-1), or they are too many (2;
/// 3 for exactly 9223372036854775808).
pub fn atoi(b: &[u8]) -> (i64, i8) {
    let n = b.len();
    let mut i = 0;
    while i < n && space(b[i]) {
        i += 1;
    }
    let negative = i < n && b[i] == b'-';
    if i < n && matches!(b[i], b'-' | b'+') {
        i += 1;
    }
    let start = i;
    while i < n && b[i] == b'0' {
        i += 1;
    }
    let from = i;
    let mut u: u128 = 0;
    while i < n && b[i].is_ascii_digit() {
        u = (u * 10 + (b[i] - b'0') as u128).min(1 << 70);
        i += 1;
    }
    let count = i - from;
    let mut code = 0;
    if count == 0 && start == i {
        code = -1;
    } else if b[i..].iter().any(|c| !space(*c)) {
        code = 1;
    }
    let limit = 1u128 << 63;
    if u >= limit {
        let value = if negative { i64::MIN } else { i64::MAX };
        return match (u == limit, negative) {
            (true, true) => (i64::MIN, code),
            (true, false) => (value, 3),
            _ => (value, 2),
        };
    }
    (if negative { -(u as i64) } else { u as i64 }, code)
}

/// The integer nearest to a float, as SQLite's `sqlite3RealToI64` takes it.
pub fn real_to_int(f: f64) -> i64 {
    if f < -9_223_372_036_854_774_784.0 {
        i64::MIN
    } else if f > 9_223_372_036_854_774_784.0 {
        i64::MAX
    } else {
        f as i64
    }
}

/// The number SQLite's arithmetic makes of a text or a BLOB: an integer when it begins with
/// one and has no point or exponent, else a REAL of the number it begins with (0 when it
/// begins with none).
pub fn number_of(b: &[u8]) -> Value {
    let (r, code) = atof(b);
    match code {
        ..=0 => match atoi(b) {
            (i, c) if code == 0 && c <= 1 => Value::Int(i),
            _ => Value::Float(r),
        },
        1 => match atoi(b) {
            (i, 0) => Value::Int(i),
            _ => Value::Float(r),
        },
        _ => Value::Float(r),
    }
}

impl Value {
    /// The bytes a text or a BLOB is read from as a number (a JSON value as its text).
    fn digits(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Value::Text(t) => std::borrow::Cow::Borrowed(t.as_bytes()),
            Value::Blob(b) => std::borrow::Cow::Borrowed(b),
            Value::Json(j) => std::borrow::Cow::Owned(j.to_string().into_bytes()),
            _ => std::borrow::Cow::Borrowed(&[]),
        }
    }

    /// The value as a number in arithmetic: a number as it is (TRUE and FALSE being 1 and 0),
    /// a text or a BLOB by `number_of`; None for NULL and a vector.
    pub fn numeric(&self) -> Option<Value> {
        Some(match self {
            Value::Int(_) | Value::Float(_) => self.clone(),
            Value::Bool(b) => Value::Int(*b as i64),
            Value::Text(_) | Value::Blob(_) | Value::Json(_) => number_of(&self.digits()),
            Value::Null | Value::Vector(_) => return None,
        })
    }

    /// The value as SQLite's `sqlite3_value_numeric_type` leaves it: a text that is a number
    /// all of it (but for spaces around it) is that number, TRUE and FALSE are 1 and 0, and
    /// anything else is as it is.
    pub fn numeric_type(&self) -> Value {
        match self {
            Value::Text(t) => number_in(t).unwrap_or_else(|| self.clone()),
            Value::Bool(b) => Value::Int(*b as i64),
            v => v.clone(),
        }
    }

    /// The value as a REAL (SQLite's `sqlite3_value_double`): a text by the number it begins
    /// with, NULL as 0.
    pub fn real(&self) -> f64 {
        match self {
            Value::Int(i) => *i as f64,
            Value::Float(f) => *f,
            Value::Bool(b) => *b as i64 as f64,
            Value::Text(_) | Value::Blob(_) | Value::Json(_) => atof(&self.digits()).0,
            Value::Null | Value::Vector(_) => 0.0,
        }
    }

    /// The value as an INTEGER (SQLite's `sqlite3_value_int64`): a REAL cut to the nearest
    /// integer, a text by the digits it begins with, NULL as 0.
    pub fn int(&self) -> i64 {
        match self {
            Value::Int(i) => *i,
            Value::Float(f) => real_to_int(*f),
            Value::Bool(b) => *b as i64,
            Value::Text(_) | Value::Blob(_) | Value::Json(_) => atoi(&self.digits()).0,
            Value::Null | Value::Vector(_) => 0,
        }
    }
}

// ---- row encoding ----

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn get_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    // (most numbers here are the length of something short)
    let first = *b.get(*pos)?;
    if first < 0x80 {
        *pos += 1;
        return Some(first as u64);
    }
    get_long_varint(b, pos)
}

fn get_long_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0u32);
    loop {
        let byte = *b.get(*pos)?;
        *pos += 1;
        v |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

pub fn encode_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::Int(i) => {
            out.push(3);
            put_varint(out, ((i << 1) ^ (i >> 63)) as u64);
        }
        Value::Float(f) => {
            out.push(4);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Value::Text(t) => {
            out.push(5);
            put_varint(out, t.len() as u64);
            out.extend_from_slice(t.as_bytes());
        }
        Value::Blob(b) => {
            out.push(6);
            put_varint(out, b.len() as u64);
            out.extend_from_slice(b);
        }
        Value::Vector(x) => {
            out.push(7);
            put_varint(out, x.len() as u64);
            for c in x {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
        Value::Json(j) => {
            let s = j.to_string();
            out.push(8);
            put_varint(out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
    }
}

/// None when the bytes end before the value does (the caller holds only a row's head).
/// The tag of a vector that lies apart from its row (see `vectors`): its length and its
/// number follow.
const APART: u8 = 9;

fn decode_value(b: &[u8], pos: &mut usize, vectors: Option<&Arrays>) -> Option<Value> {
    let tag = *b.get(*pos)?;
    *pos += 1;
    let bytes = |pos: &mut usize| -> Option<&[u8]> {
        let n = get_varint(b, pos)? as usize;
        let s = b.get(*pos..pos.checked_add(n)?)?;
        *pos += n;
        Some(s)
    };
    Some(match tag {
        0 => Value::Null,
        1 => Value::Bool(false),
        2 => Value::Bool(true),
        3 => {
            let z = get_varint(b, pos)?;
            Value::Int((z >> 1) as i64 ^ -((z & 1) as i64))
        }
        4 => {
            let s = b.get(*pos..*pos + 8)?;
            *pos += 8;
            Value::Float(f64::from_le_bytes(s.try_into().ok()?))
        }
        5 => Value::Text(String::from_utf8(bytes(pos)?.to_vec()).ok()?),
        6 => Value::Blob(bytes(pos)?.to_vec()),
        7 => {
            let n = get_varint(b, pos)? as usize;
            let s = b.get(*pos..pos.checked_add(n.checked_mul(4)?)?)?;
            *pos += n * 4;
            Value::Vector(s.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
        }
        8 => Value::json(serde_json::from_slice(bytes(pos)?).ok()?),
        APART => {
            let (dim, number) = (get_varint(b, pos)? as u32, get_varint(b, pos)? as u32);
            Value::Vector(vectors?.get(dim, number)?)
        }
        _ => return None,
    })
}

pub fn encode_row(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + values.len() * 8);
    put_varint(&mut out, values.len() as u64);
    for v in values {
        encode_value(v, &mut out);
    }
    out
}

/// The first `want` columns of an encoded row (fewer if the row has fewer). None when `bytes`
/// ends inside them: it is only the head of a long row and the whole row is needed.
pub fn decode_row(bytes: &[u8], want: usize) -> Option<Vec<Value>> {
    decode_row_with(bytes, want, None)
}

/// The same for a row as a table holds it, whose vectors may lie in `vectors`.
pub fn decode_row_with(bytes: &[u8], want: usize, vectors: Option<&Arrays>) -> Option<Vec<Value>> {
    let mut pos = 0;
    let n = (get_varint(bytes, &mut pos)? as usize).min(want);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(decode_value(bytes, &mut pos, vectors)?);
    }
    Some(out)
}

/// The vectors a stored row keeps apart: (column, length, number). None when `bytes` ends
/// inside the row.
pub fn apart(bytes: &[u8]) -> Option<Vec<(usize, u32, u32)>> {
    let (mut pos, mut out) = (0, Vec::new());
    for c in 0..get_varint(bytes, &mut pos)? as usize {
        if *bytes.get(pos)? == APART {
            pos += 1;
            out.push((c, get_varint(bytes, &mut pos)? as u32, get_varint(bytes, &mut pos)? as u32));
        } else {
            skip_value(bytes, &mut pos)?;
        }
    }
    Some(out)
}

/// The row with its vectors apart: `keep` is given the column and the vector, and returns the
/// number it is kept under, or None to leave it in the row. None for bytes that are no row.
pub fn set_apart(row: &[u8], keep: &mut dyn FnMut(usize, &[f32]) -> Result<Option<u32>>) -> Option<Result<Vec<u8>>> {
    let (mut pos, mut from) = (0, 0);
    let mut out = Vec::new();
    for c in 0..get_varint(row, &mut pos)? as usize {
        let at = pos;
        skip_value(row, &mut pos)?;
        if row[at] != 7 {
            continue;
        }
        let Some(Value::Vector(v)) = decode_value(row, &mut { at }, None) else { return None };
        match keep(c, &v) {
            Ok(Some(number)) => {
                out.extend_from_slice(&row[from..at]);
                out.push(APART);
                put_varint(&mut out, v.len() as u64);
                put_varint(&mut out, number as u64);
                from = pos;
            }
            Ok(None) => {}
            Err(e) => return Some(Err(e)),
        }
    }
    out.extend_from_slice(&row[from..]);
    Some(Ok(out))
}

/// The row with its vectors in it again; None where one cannot be read.
pub fn whole(row: &[u8], vectors: &Arrays) -> Option<Vec<u8>> {
    let (mut pos, mut from) = (0, 0);
    let mut out = Vec::new();
    for _ in 0..get_varint(row, &mut pos)? as usize {
        let at = pos;
        skip_value(row, &mut pos)?;
        if row[at] == APART {
            out.extend_from_slice(&row[from..at]);
            encode_value(&decode_value(row, &mut { at }, Some(vectors))?, &mut out);
            from = pos;
        }
    }
    out.extend_from_slice(&row[from..]);
    Some(out)
}

/// The row with other numbers for its vectors, where `to` has one for a length and a number.
pub fn renumbered(row: &[u8], to: &dyn Fn(u32, u32) -> Option<u32>) -> Option<Vec<u8>> {
    let (mut pos, mut from) = (0, 0);
    let mut out = Vec::new();
    for _ in 0..get_varint(row, &mut pos)? as usize {
        let at = pos;
        skip_value(row, &mut pos)?;
        if row[at] == APART {
            let mut p = at + 1;
            let (dim, number) = (get_varint(row, &mut p)? as u32, get_varint(row, &mut p)? as u32);
            if let Some(new) = to(dim, number) {
                out.extend_from_slice(&row[from..=at]);
                put_varint(&mut out, dim as u64);
                put_varint(&mut out, new as u64);
                from = pos;
            }
        }
    }
    out.extend_from_slice(&row[from..]);
    Some(out)
}

/// Step over one encoded value.
fn skip_value(b: &[u8], pos: &mut usize) -> Option<()> {
    let tag = *b.get(*pos)?;
    *pos += 1;
    match tag {
        0..=2 => {}
        3 => {
            get_varint(b, pos)?;
        }
        4 => *pos += 8,
        5 | 6 | 8 => {
            let n = get_varint(b, pos)? as usize;
            *pos = pos.checked_add(n)?;
        }
        7 => {
            let n = get_varint(b, pos)? as usize;
            *pos = pos.checked_add(n.checked_mul(4)?)?;
        }
        APART => {
            get_varint(b, pos)?;
            get_varint(b, pos)?;
        }
        _ => return None,
    }
    (*pos <= b.len()).then_some(())
}

/// Like `decode_row` for the columns marked in `used`; the others come back as NULL without
/// being built (a text that nobody reads is not copied).
pub fn decode_row_used(bytes: &[u8], used: &[bool]) -> Option<Vec<Value>> {
    let mut out = Vec::new();
    decode_row_into(bytes, used, &mut out, None)?;
    Some(out)
}

/// `decode_row_used` into `out` (emptied first), so a scan reuses one buffer for every row.
pub fn decode_row_into(bytes: &[u8], used: &[bool], out: &mut Vec<Value>, vectors: Option<&Arrays>) -> Option<()> {
    out.clear();
    out.reserve(used.len() + 1);
    let mut pos = 0;
    let n = (get_varint(bytes, &mut pos)? as usize).min(used.len());
    let last = used[..n].iter().rposition(|u| *u).map_or(0, |i| i + 1);
    for &u in &used[..last] {
        if u {
            out.push(decode_value(bytes, &mut pos, vectors)?);
        } else {
            skip_value(bytes, &mut pos)?;
            out.push(Value::Null);
        }
    }
    out.resize(n, Value::Null);
    Some(())
}

/// The columns marked in `used` into their places of `out`, the others left as they are; a
/// text goes into the one that is there. Returns how many columns the row has (it may be
/// older than the last ones of its table).
pub fn decode_row_over(bytes: &[u8], used: &[bool], out: &mut [Value], vectors: Option<&Arrays>) -> Option<usize> {
    let mut pos = 0;
    let n = (get_varint(bytes, &mut pos)? as usize).min(used.len());
    for (&u, v) in used[..n].iter().zip(out) {
        if !u {
            skip_value(bytes, &mut pos)?;
            continue;
        }
        match (bytes.get(pos)?, &mut *v) {
            (5, Value::Text(t)) => {
                pos += 1;
                let len = get_varint(bytes, &mut pos)? as usize;
                let text = std::str::from_utf8(bytes.get(pos..pos.checked_add(len)?)?).ok()?;
                pos += len;
                t.clear();
                t.push_str(text);
            }
            _ => *v = decode_value(bytes, &mut pos, vectors)?,
        }
    }
    Some(n)
}

/// The value at `pos` of a key, as `encode_key` wrote it, and where the next one begins. None
/// for what only says how a value compares (`KeyAs`).
pub fn key_value_at(key: &[u8], pos: &mut usize) -> Option<Value> {
    let start = *pos;
    let tag = *key.get(start)?;
    *pos = start + 1;
    let word = |pos: &mut usize| -> Option<u64> {
        let w = u64::from_be_bytes(key.get(*pos..*pos + 8)?.try_into().ok()?);
        *pos += 8;
        Some(w)
    };
    let bytes = |pos: &mut usize| -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            // up to the next zero: as it is (0 0 ends the value, 0 FF is a zero in it)
            let rest = key.get(*pos..)?;
            let n = rest.iter().position(|b| *b == 0)?;
            out.extend_from_slice(&rest[..n]);
            *pos += n + 2;
            match rest.get(n + 1)? {
                0 => return Some(out),
                _ => out.push(0),
            }
        }
    };
    Some(match tag {
        K_NULL => Value::Null,
        K_BOOL => {
            *pos += 1;
            Value::Bool(*key.get(start + 1)? != 0)
        }
        K_INT => Value::Int((word(pos)? ^ (1 << 63)) as i64),
        K_FLOAT => {
            let w = word(pos)?;
            Value::Float(f64::from_bits(if w >> 63 == 1 { w ^ (1 << 63) } else { !w }))
        }
        K_TEXT => Value::Text(String::from_utf8(bytes(pos)?).ok()?),
        K_BLOB => Value::Blob(bytes(pos)?),
        _ => return None,
    })
}

pub fn decode_one(bytes: &[u8]) -> Option<Value> {
    decode_value(bytes, &mut 0, None)
}

// ---- key encoding ----

/// The smallest tag: in every key column NULL comes before any value.
pub const K_NULL: u8 = 0x01;
/// `prefix + [K_NOT_NULL]` is the first key after the entries whose next column is NULL.
pub const K_NOT_NULL: u8 = K_NULL + 1;
const K_BOOL: u8 = 0x02;
const K_INT: u8 = 0x03;
const K_FLOAT: u8 = 0x04;
const K_TEXT: u8 = 0x05;
const K_BLOB: u8 = 0x06;
// The tags of a column that may hold numbers of both kinds or values of several types: every
// number has the same tag, then come the texts and the blobs (the order of `Value::sort_cmp`).
const K_NUMBER: u8 = 0x07;
const K_MIXED_TEXT: u8 = 0x08;
const K_MIXED_BLOB: u8 = 0x09;
/// Greater than every tag: `prefix + [K_END]` is the first key after everything that starts
/// with `prefix`.
pub const K_END: u8 = 0xFF;

fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    // (the bytes up to each zero at once: most texts have none)
    out.reserve(bytes.len() + 2);
    let mut rest = bytes;
    while let Some(zero) = rest.iter().position(|&b| b == 0) {
        out.extend_from_slice(&rest[..=zero]);
        out.push(0xFF);
        rest = &rest[zero + 1..];
    }
    out.extend_from_slice(rest);
    out.extend_from_slice(&[0, 0]);
}

/// The bytes the encoding of `v` in a key takes, but for those the zero bytes of a text or a
/// blob add: the room to make for it.
pub fn key_room(v: &Value) -> usize {
    match v {
        Value::Text(t) => t.len() + 3,
        Value::Blob(b) => b.len() + 3,
        _ => 11,
    }
}

/// Append the order-preserving encoding of `v`. Vectors and JSON have no order and cannot be
/// part of a key.
pub fn encode_key(v: &Value, out: &mut Vec<u8>) -> Result<()> {
    match v {
        Value::Null => out.push(K_NULL),
        Value::Bool(b) => out.extend_from_slice(&[K_BOOL, *b as u8]),
        Value::Int(i) => {
            out.push(K_INT);
            out.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Float(f) => {
            let f = if *f == 0.0 { 0.0 } else { *f };
            let bits = f.to_bits();
            let ordered = if bits >> 63 == 1 { !bits } else { bits ^ (1 << 63) };
            out.push(K_FLOAT);
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Value::Text(t) => {
            out.push(K_TEXT);
            escape(t.as_bytes(), out);
        }
        Value::Blob(b) => {
            out.push(K_BLOB);
            escape(b, out);
        }
        Value::Vector(_) | Value::Json(_) => return Err(Error::Invalid(format!("a {} value cannot be part of a key or an index", v.type_name()))),
    }
    Ok(())
}

/// How the values of a column are encoded in keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyAs {
    /// Texts without regard to the case of A to Z (`COLLATE NOCASE`).
    pub fold: bool,
    /// `Type::mixed`.
    pub mixed: bool,
}

/// `encode_key` for a column with rules of its own.
pub fn encode_key_as(v: &Value, how: KeyAs, out: &mut Vec<u8>) -> Result<()> {
    if how == KeyAs::default() {
        return encode_key(v, out);
    }
    match v {
        Value::Text(t) => {
            out.push(if how.mixed { K_MIXED_TEXT } else { K_TEXT });
            if how.fold {
                escape(t.to_ascii_lowercase().as_bytes(), out);
            } else {
                escape(t.as_bytes(), out);
            }
        }
        Value::Blob(b) if how.mixed => {
            out.push(K_MIXED_BLOB);
            escape(b, out);
        }
        Value::Bool(_) | Value::Int(_) | Value::Float(_) if how.mixed => {
            // the greatest float that is not greater, and how far the integer is beyond it
            let (f, beyond) = match *v.as_number() {
                Value::Int(i) => {
                    let mut f = i as f64;
                    if f as i128 > i as i128 {
                        f = f64::from_bits(if f > 0.0 { f.to_bits() - 1 } else { f.to_bits() + 1 });
                    }
                    (f, (i as i128 - f as i128) as u16)
                }
                Value::Float(f) => (if f == 0.0 { 0.0 } else { f }, 0),
                _ => unreachable!("a number"),
            };
            let bits = f.to_bits();
            let ordered = if bits >> 63 == 1 { !bits } else { bits ^ (1 << 63) };
            out.push(K_NUMBER);
            out.extend_from_slice(&ordered.to_be_bytes());
            out.extend_from_slice(&beyond.to_be_bytes());
        }
        _ => encode_key(v, out)?,
    }
    Ok(())
}

pub fn encode_keys(values: &[Value]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(values.len() * 10);
    for v in values {
        encode_key(v, &mut out)?;
    }
    Ok(out)
}

/// The byte length of the first `n` encoded values of `key`.
pub fn key_prefix_len(key: &[u8], n: usize) -> usize {
    let mut pos = 0;
    for _ in 0..n {
        match key.get(pos) {
            Some(&K_NULL) => pos += 1,
            Some(&K_BOOL) => pos += 2,
            Some(&K_INT) | Some(&K_FLOAT) => pos += 9,
            Some(&K_NUMBER) => pos += 11,
            Some(&K_TEXT) | Some(&K_BLOB) | Some(&K_MIXED_TEXT) | Some(&K_MIXED_BLOB) => {
                pos += 1;
                loop {
                    match (key.get(pos), key.get(pos + 1)) {
                        (Some(0), Some(0)) => {
                            pos += 2;
                            break;
                        }
                        (Some(0), Some(_)) => pos += 2,
                        (Some(_), _) => pos += 1,
                        (None, _) => return key.len(),
                    }
                }
            }
            _ => return key.len(),
        }
    }
    pos.min(key.len())
}

/// The integer a key made of one INTEGER value encodes.
pub fn key_int(key: &[u8]) -> Option<i64> {
    if key.len() == 9 && key[0] == K_INT {
        Some((u64::from_be_bytes(key[1..9].try_into().ok()?) ^ (1 << 63)) as i64)
    } else {
        None
    }
}

/// The text of a key that is exactly one encoded TEXT value.
pub fn decode_key_text(key: &[u8]) -> Option<String> {
    if key.first() != Some(&K_TEXT) {
        return None;
    }
    let mut out = Vec::with_capacity(key.len());
    let mut pos = 1;
    loop {
        match (key.get(pos), key.get(pos + 1)) {
            (Some(0), Some(0)) => {
                pos += 2;
                break;
            }
            (Some(0), Some(0xFF)) => {
                out.push(0);
                pos += 2;
            }
            (Some(&b), _) if b != 0 => {
                out.push(b);
                pos += 1;
            }
            _ => return None,
        }
    }
    if pos != key.len() {
        return None;
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rand(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    fn random_value(x: &mut u64, kind: u64) -> Value {
        match kind {
            0 => Value::Int((rand(x) as i64) >> (rand(x) % 64)),
            1 => Value::Float(((rand(x) as i64) >> (rand(x) % 64)) as f64 / 7.0),
            2 => {
                let n = rand(x) % 6;
                Value::Text((0..n).map(|_| ['a', 'b', '\0', '中', 'z', '\u{1}'][(rand(x) % 6) as usize]).collect())
            }
            3 => Value::Bool(rand(x) % 2 == 0),
            _ => {
                let n = rand(x) % 5;
                Value::Blob((0..n).map(|_| [0u8, 1, 0xFF, 0x7F][(rand(x) % 4) as usize]).collect())
            }
        }
    }

    /// A text or a blob in a key: every byte, 0xFF after each zero byte, two zero bytes at the
    /// end, wherever the zero bytes are. And the room made for a key holds it.
    #[test]
    fn a_text_in_a_key_is_escaped_byte_for_byte() {
        let texts: [&[u8]; 9] = [b"", b"a", b"\0", b"\0\0", b"a\0", b"\0a", b"ab\0cd\0\0ef", b"no zero in it at all", &[0xFF, 0, 0xFF]];
        for t in texts {
            let mut expected = vec![K_BLOB];
            for &b in t {
                expected.push(b);
                if b == 0 {
                    expected.push(0xFF);
                }
            }
            expected.extend_from_slice(&[0, 0]);
            let mut out = Vec::new();
            encode_key(&Value::Blob(t.to_vec()), &mut out).unwrap();
            assert_eq!(out, expected, "{t:?}");
            assert_eq!(key_room(&Value::Blob(t.to_vec())) + t.iter().filter(|b| **b == 0).count(), out.len());
        }
        for v in [Value::Null, Value::Bool(true), Value::Int(-7), Value::Float(1.5), Value::Text("文字".into())] {
            let mut out = Vec::new();
            encode_key_as(&v, KeyAs { fold: true, mixed: true }, &mut out).unwrap();
            assert!(out.len() <= key_room(&v), "{v:?}: {} bytes", out.len());
        }
    }

    #[test]
    fn key_order_is_value_order_and_rows_round_trip() {
        let mut x = 99u64;
        for kind in 0..5 {
            let mut values: Vec<Value> = (0..400).map(|_| random_value(&mut x, kind)).collect();
            values.push(Value::Null);
            for a in &values {
                for b in &values {
                    // composite keys: (a, 7) against (b, 7)
                    let ka = encode_keys(&[a.clone(), Value::Int(7)]).unwrap();
                    let kb = encode_keys(&[b.clone(), Value::Int(7)]).unwrap();
                    assert_eq!(ka.cmp(&kb), a.sort_cmp(b), "{a:?} vs {b:?}");
                    assert_eq!(key_prefix_len(&ka, 1), ka.len() - 9);
                }
            }
            let row = encode_row(&values);
            assert_eq!(decode_row(&row, usize::MAX).unwrap(), values);
            let used: Vec<bool> = (0..values.len()).map(|i| i % 3 != 1).collect();
            let some = decode_row_used(&row, &used).unwrap();
            assert!(some.iter().zip(&values).zip(&used).all(|((got, want), u)| if *u { got == want } else { got.is_null() }));
            assert_eq!(decode_row(&row, 3).unwrap(), values[..3]);
            assert!(decode_row(&row[..row.len() - 1], usize::MAX).is_none() || values.last() == Some(&Value::Null));
        }
        let mixed = vec![Value::Vector(vec![1.5, -2.0]), Value::json(serde_json::json!({"a": [1, "x"]})), Value::Int(i64::MIN), Value::Float(-0.0)];
        assert_eq!(decode_row(&encode_row(&mixed), 9).unwrap(), mixed);
        assert_eq!(key_int(&encode_keys(&[Value::Int(-42)]).unwrap()), Some(-42));
        assert!(encode_keys(&[Value::Vector(vec![1.0])]).is_err());
        assert_eq!(Value::Int(3).compare(&Value::Float(3.5)), Some(Ordering::Less));
        assert_eq!(Value::Int(i64::MAX).compare(&Value::Float(9.3e18)), Some(Ordering::Less));
        assert_eq!(HKey::of(&Value::Int(2)), HKey::of(&Value::Float(2.0)));
        assert_eq!(unbase64(&base64(b"\x00\xFFhello")).unwrap(), b"\x00\xFFhello");
        assert_eq!(Value::from_json(&serde_json::json!([1, 2.5])), Value::Vector(vec![1.0, 2.5]));
    }

    #[test]
    fn keys_of_mixed_and_folded_columns_keep_the_order() {
        let mut x = 7u64;
        let mut values: Vec<Value> = vec![Value::Null, Value::Bool(true), Value::Bool(false), Value::Int(i64::MAX), Value::Int(i64::MIN), Value::Int(i64::MAX - 1), Value::Float(9.223372036854775807e18), Value::Float(-9.223372036854775808e18), Value::Float(0.0), Value::Float(-0.0)];
        for kind in 0..5 {
            values.extend((0..80).map(|_| random_value(&mut x, kind)));
        }
        for d in [1i64 << 53, (1 << 53) + 1, (1 << 60) + 7, -(1 << 53) - 1, -(1 << 62) - 3] {
            values.extend([Value::Int(d), Value::Float(d as f64), Value::Int(d + 1), Value::Int(d - 1)]);
        }
        let how = KeyAs { fold: false, mixed: true };
        for a in &values {
            for b in &values {
                let key = |v: &Value| {
                    let mut out = Vec::new();
                    encode_key_as(v, how, &mut out).unwrap();
                    assert_eq!(key_prefix_len(&out, 1), out.len());
                    encode_key(&Value::Int(7), &mut out).unwrap();
                    out
                };
                assert_eq!(key(a).cmp(&key(b)), a.sort_cmp(b), "{a:?} vs {b:?}");
                assert_eq!(a.sort_cmp(b) == Ordering::Equal, HKey::of(a) == HKey::of(b), "{a:?} vs {b:?}");
            }
        }
        let words = ["", "a", "A", "b", "B", "ab", "Ab", "Zz", "zZ", "中", "É", "é"].map(Value::from);
        for a in &words {
            for b in &words {
                let key = |v: &Value| {
                    let mut out = Vec::new();
                    encode_key_as(v, KeyAs { fold: true, mixed: false }, &mut out).unwrap();
                    out
                };
                assert_eq!(key(a).cmp(&key(b)), a.sort_cmp_nocase(b), "{a:?} vs {b:?}");
                assert_eq!(a.sort_cmp_nocase(b), a.clone().fold().sort_cmp(&b.clone().fold()));
            }
        }
        assert_eq!(Type::Bool.store(Value::Int(1)), Ok(Value::Bool(true)));
        assert!(Type::Bool.store(Value::Int(2)).is_err() && Type::Int.store(Value::Text("1a".into())).is_err() && Type::Numeric.store(Value::Text("".into())).is_err() && Type::Real.store(Value::Text("inf".into())).is_err());
        assert_eq!(Type::Int.store(Value::Text(" 12 ".into())), Ok(Value::Int(12)));
        assert_eq!(Type::Real.store(Value::Text("1.5e1".into())), Ok(Value::Float(15.0)));
        assert_eq!(Type::Text.store(Value::Float(2.0)), Ok(Value::Text("2.0".into())));
        assert_eq!(Type::Numeric.store(Value::Float(3.0)), Ok(Value::Int(3)));
        assert_eq!(Type::Any.store(Value::Float(3.0)), Ok(Value::Float(3.0)));
    }
}
