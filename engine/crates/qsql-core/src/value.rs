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

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
    Vector(Vec<f32>),
    Json(serde_json::Value),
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
                None => Value::Json(v.clone()),
            },
            other => Value::Json(other.clone()),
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
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Float(_) => 2,
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
            Value::Vector(_) => 5,
            Value::Json(_) => 6,
        }
    }

    /// The order of two non-NULL values of comparable types (numbers with numbers, otherwise
    /// the same type); None for a NULL or for types that do not compare.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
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

/// A value as a hashable key under SQL equality: 1 and 1.0 are the same key, NULLs are equal
/// to each other (the grouping rule).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HKey {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    Text(String),
    Blob(Vec<u8>),
    Other(String),
}

impl HKey {
    pub fn of(v: &Value) -> HKey {
        match v {
            Value::Null => HKey::Null,
            Value::Bool(b) => HKey::Bool(*b),
            Value::Int(i) => HKey::Int(*i),
            Value::Float(f) => {
                if f.fract() == 0.0 && *f >= -9.2e18 && *f <= 9.2e18 {
                    HKey::Int(*f as i64)
                } else {
                    HKey::Float(f.to_bits())
                }
            }
            Value::Text(t) => HKey::Text(t.clone()),
            Value::Blob(b) => HKey::Blob(b.clone()),
            Value::Vector(v) => HKey::Blob(v.iter().flat_map(|x| x.to_le_bytes()).collect()),
            Value::Json(j) => HKey::Other(j.to_string()),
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
        }
    }

    /// The value as this type stores it, or why it cannot be stored: an integer widens to
    /// REAL, a whole REAL narrows to INTEGER, JSON text is parsed; nothing else converts
    /// implicitly.
    pub fn store(&self, v: Value) -> std::result::Result<Value, String> {
        let got = v.type_name();
        match (self, v) {
            (_, Value::Null) => Ok(Value::Null),
            (Type::Bool, v @ Value::Bool(_)) => Ok(v),
            (Type::Int, v @ Value::Int(_)) => Ok(v),
            (Type::Int, Value::Float(f)) if f.fract() == 0.0 && (-9.2e18..=9.2e18).contains(&f) => Ok(Value::Int(f as i64)),
            (Type::Real, Value::Float(f)) if f.is_nan() => Err("NaN cannot be stored".into()),
            (Type::Real, v @ Value::Float(_)) => Ok(v),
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
            (Type::Json, Value::Text(t)) => serde_json::from_str(&t).map(Value::Json).map_err(|e| format!("text that is not JSON ({e})")),
            (Type::Json, Value::Bool(b)) => Ok(Value::Json(b.into())),
            (Type::Json, Value::Int(i)) => Ok(Value::Json(i.into())),
            (Type::Json, Value::Float(f)) => Ok(Value::Json(f.into())),
            _ => Err(format!("a {got} value for a {} column", self.name())),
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

fn get_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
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
fn decode_value(b: &[u8], pos: &mut usize) -> Option<Value> {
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
        8 => Value::Json(serde_json::from_slice(bytes(pos)?).ok()?),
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
    let mut pos = 0;
    let n = (get_varint(bytes, &mut pos)? as usize).min(want);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(decode_value(bytes, &mut pos)?);
    }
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
        _ => return None,
    }
    (*pos <= b.len()).then_some(())
}

/// Like `decode_row` for the columns marked in `used`; the others come back as NULL without
/// being built (a text that nobody reads is not copied).
pub fn decode_row_used(bytes: &[u8], used: &[bool]) -> Option<Vec<Value>> {
    let mut out = Vec::new();
    decode_row_into(bytes, used, &mut out)?;
    Some(out)
}

/// `decode_row_used` into `out` (emptied first), so a scan reuses one buffer for every row.
pub fn decode_row_into(bytes: &[u8], used: &[bool], out: &mut Vec<Value>) -> Option<()> {
    out.clear();
    out.reserve(used.len() + 1);
    let mut pos = 0;
    let n = (get_varint(bytes, &mut pos)? as usize).min(used.len());
    let last = used[..n].iter().rposition(|u| *u).map_or(0, |i| i + 1);
    for &u in &used[..last] {
        if u {
            out.push(decode_value(bytes, &mut pos)?);
        } else {
            skip_value(bytes, &mut pos)?;
            out.push(Value::Null);
        }
    }
    out.resize(n, Value::Null);
    Some(())
}

pub fn decode_one(bytes: &[u8]) -> Option<Value> {
    decode_value(bytes, &mut 0)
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
/// Greater than every tag: `prefix + [K_END]` is the first key after everything that starts
/// with `prefix`.
pub const K_END: u8 = 0xFF;

fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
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
            Some(&K_TEXT) | Some(&K_BLOB) => {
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
        let mixed = vec![Value::Vector(vec![1.5, -2.0]), Value::Json(serde_json::json!({"a": [1, "x"]})), Value::Int(i64::MIN), Value::Float(-0.0)];
        assert_eq!(decode_row(&encode_row(&mixed), 9).unwrap(), mixed);
        assert_eq!(key_int(&encode_keys(&[Value::Int(-42)]).unwrap()), Some(-42));
        assert!(encode_keys(&[Value::Vector(vec![1.0])]).is_err());
        assert_eq!(Value::Int(3).compare(&Value::Float(3.5)), Some(Ordering::Less));
        assert_eq!(Value::Int(i64::MAX).compare(&Value::Float(9.3e18)), Some(Ordering::Less));
        assert_eq!(HKey::of(&Value::Int(2)), HKey::of(&Value::Float(2.0)));
        assert_eq!(unbase64(&base64(b"\x00\xFFhello")).unwrap(), b"\x00\xFFhello");
        assert_eq!(Value::from_json(&serde_json::json!([1, 2.5])), Value::Vector(vec![1.0, 2.5]));
    }
}
