//! The JSON functions of SQLite. A document is a JSON value (a JSON column, or what another
//! JSON function returned) or a TEXT that holds one.

use serde_json::{Map, Value as Json};

use super::eval::{err, float_text};
use crate::error::Result;
use crate::value::Value;

/// One step of a path: `.name`, `[2]`, `[#-1]` (the last), `[#]` (behind the last).
enum Step {
    Key(String),
    At(usize),
    FromEnd(usize),
}

fn steps(path: &str) -> Result<Vec<Step>> {
    let bad = || err(format!("bad JSON path {path:?}; a path is $ and then .name or [number]"));
    let mut rest = path.strip_prefix('$').ok_or_else(bad)?;
    let mut out = Vec::new();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('.') {
            if let Some(q) = r.strip_prefix('"') {
                let end = q.find('"').ok_or_else(bad)?;
                out.push(Step::Key(q[..end].to_string()));
                rest = &q[end + 1..];
            } else {
                let end = r.find(['.', '[']).unwrap_or(r.len());
                if end == 0 {
                    return Err(bad());
                }
                out.push(Step::Key(r[..end].to_string()));
                rest = &r[end..];
            }
        } else if let Some(r) = rest.strip_prefix('[') {
            let end = r.find(']').ok_or_else(bad)?;
            let index = r[..end].trim();
            out.push(match index.strip_prefix('#') {
                Some("") => Step::FromEnd(0),
                Some(n) => Step::FromEnd(n.strip_prefix('-').and_then(|n| n.trim().parse().ok()).ok_or_else(bad)?),
                None => Step::At(index.parse().map_err(|_| bad())?),
            });
            rest = &r[end + 1..];
        } else {
            return Err(bad());
        }
    }
    Ok(out)
}

fn index(step: &Step, len: usize) -> Option<usize> {
    match step {
        Step::At(i) => Some(*i),
        Step::FromEnd(n) => len.checked_sub(*n),
        Step::Key(_) => None,
    }
}

fn find<'j>(mut at: &'j Json, steps: &[Step]) -> Option<&'j Json> {
    for s in steps {
        at = match (s, at) {
            (Step::Key(k), Json::Object(o)) => o.get(k)?,
            (s, Json::Array(a)) => a.get(index(s, a.len())?)?,
            _ => return None,
        };
    }
    Some(at)
}

/// A document as text. A float is written as SQLite writes it, or with the digits it takes to
/// read the same float back.
pub fn text(j: &Json) -> String {
    fn write(j: &Json, out: &mut String) {
        match j {
            Json::Number(n) if n.is_f64() => {
                let f = n.as_f64().unwrap_or(0.0);
                let s = float_text(f);
                if f == 0.0 && f.is_sign_negative() {
                    // (the text of a REAL has one zero; JSON has two)
                    out.push_str("-0.0");
                } else if s.parse::<f64>() == Ok(f) {
                    out.push_str(&s);
                } else {
                    out.push_str(&n.to_string());
                }
            }
            Json::Array(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(v, out);
                }
                out.push(']');
            }
            Json::Object(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Json::from(k.as_str()).to_string());
                    out.push(':');
                    write(v, out);
                }
                out.push('}');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(j, &mut out);
    out
}

/// The document an argument holds.
pub fn document(v: &Value) -> Result<Json> {
    match v {
        Value::Json(j) => Ok((**j).clone()),
        Value::Text(t) => serde_json::from_str(t).map_err(|e| err(format!("malformed JSON ({e})"))),
        Value::Int(_) | Value::Float(_) | Value::Bool(_) => to_json(v),
        other => Err(err(format!("JSON is expected, got {}", other.type_name()))),
    }
}

/// A value as part of a document: a text is a string, TRUE and FALSE the numbers they count as.
pub fn to_json(v: &Value) -> Result<Json> {
    Ok(match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::from(*b as i64),
        Value::Int(i) => Json::from(*i),
        // (a zero has no sign)
        Value::Float(f) => Json::from(*f + 0.0),
        Value::Text(t) => Json::from(t.as_str()),
        Value::Vector(x) => Json::from(x.iter().map(|c| *c as f64).collect::<Vec<f64>>()),
        Value::Json(j) => (**j).clone(),
        Value::Blob(_) => return Err(err("JSON cannot hold a BLOB; use hex() or CAST it to TEXT")),
    })
}

/// A part of a document as a value: a string is a TEXT, a number a number, a list or an object
/// stays JSON.
pub fn to_value(j: &Json) -> Value {
    match j {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0))),
        Json::String(s) => Value::Text(s.clone()),
        other => Value::json(other.clone()),
    }
}

fn path_of(v: &Value) -> Result<Option<&str>> {
    match v {
        Value::Null => Ok(None),
        Value::Text(t) => Ok(Some(t)),
        other => Err(err(format!("a JSON path is a TEXT, got {}", other.type_name()))),
    }
}

/// `json_extract(doc, path, ...)`: the part at the path; for several paths a list of them.
pub fn extract(doc: &Json, paths: &[Value]) -> Result<Value> {
    if let [path] = paths {
        let Some(path) = path_of(path)? else { return Ok(Value::Null) };
        return Ok(find(doc, &steps(path)?).map_or(Value::Null, to_value));
    }
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let Some(path) = path_of(p)? else { return Ok(Value::Null) };
        out.push(find(doc, &steps(path)?).cloned().unwrap_or(Json::Null));
    }
    Ok(Value::json(Json::Array(out)))
}

/// `doc -> step` and `doc ->> step` (`as_text`): the step is a path, a name or a position.
pub fn arrow(doc: &Json, step: &Value, as_text: bool) -> Result<Value> {
    let steps = match step {
        Value::Text(t) if t.starts_with('$') => steps(t)?,
        Value::Text(t) => vec![Step::Key(t.clone())],
        Value::Int(i) if *i >= 0 => vec![Step::At(*i as usize)],
        Value::Int(i) => vec![Step::FromEnd(i.unsigned_abs() as usize)],
        other => return Err(err(format!("after -> comes a name, a position or a path, got {}", other.type_name()))),
    };
    let Some(found) = find(doc, &steps) else { return Ok(Value::Null) };
    Ok(if !as_text {
        Value::json(found.clone())
    } else {
        match to_value(found) {
            Value::Json(j) => Value::Text(text(&j)),
            v => v,
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Put the value there, whether something is there or not.
    Set,
    Insert,
    Replace,
}

/// `json_set`, `json_insert`, `json_replace`: pairs of a path and the value to put there.
pub fn change(doc: &mut Json, pairs: &[Value], how: Change) -> Result<()> {
    for pair in pairs.chunks(2) {
        let Some(path) = path_of(&pair[0])? else { continue };
        put(doc, &steps(path)?, to_json(&pair[1])?, how);
    }
    Ok(())
}

/// Put a value at the end of a path; false where the path leads nowhere.
fn put(at: &mut Json, steps: &[Step], v: Json, how: Change) -> bool {
    let Some((step, rest)) = steps.split_first() else {
        if how != Change::Insert {
            *at = v;
        }
        return true;
    };
    // where nothing is yet: the value with all that the steps after this one need
    let made = |v: Json| {
        let mut new = match rest.first() {
            None => return Some(v),
            Some(Step::Key(_)) => Json::Object(Map::new()),
            Some(_) => Json::Array(Vec::new()),
        };
        put(&mut new, rest, v, how).then_some(new)
    };
    match (step, at) {
        (Step::Key(k), Json::Object(o)) => {
            if o.contains_key(k) {
                return put(o.get_mut(k).expect("it is there"), rest, v, how);
            }
            if let Some(new) = Some(v).filter(|_| how != Change::Replace).and_then(made) {
                o.insert(k.clone(), new);
                return true;
            }
        }
        (step, Json::Array(a)) => {
            let Some(i) = index(step, a.len()) else { return false };
            if i < a.len() {
                return put(&mut a[i], rest, v, how);
            }
            if let Some(new) = Some(v).filter(|_| i == a.len() && how != Change::Replace).and_then(made) {
                a.push(new);
                return true;
            }
        }
        _ => {}
    }
    false
}

pub fn remove(doc: &mut Json, paths: &[Value]) -> Result<Option<()>> {
    for p in paths {
        let Some(path) = path_of(p)? else { return Ok(None) };
        let steps = steps(path)?;
        let Some((last, up)) = steps.split_last() else { return Ok(None) };
        let mut at = Some(&mut *doc);
        for s in up {
            at = match (s, at) {
                (Step::Key(k), Some(Json::Object(o))) => o.get_mut(k),
                (s, Some(Json::Array(a))) => index(s, a.len()).and_then(|i| a.get_mut(i)),
                _ => None,
            };
        }
        match (last, at) {
            (Step::Key(k), Some(Json::Object(o))) => {
                // (the members behind it keep their order)
                o.shift_remove(k);
            }
            (s, Some(Json::Array(a))) => {
                if let Some(i) = index(s, a.len()).filter(|i| *i < a.len()) {
                    a.remove(i);
                }
            }
            _ => {}
        }
    }
    Ok(Some(()))
}

/// RFC 7396: members of the patch replace those of the target, NULL removes them.
pub fn patch(target: Json, patch: &Json) -> Json {
    let Json::Object(p) = patch else { return patch.clone() };
    let mut out = match target {
        Json::Object(o) => o,
        _ => Map::new(),
    };
    for (k, v) in p {
        if v.is_null() {
            out.shift_remove(k);
        } else {
            let old = out.get(k).cloned().unwrap_or(Json::Null);
            out.insert(k.clone(), self::patch(old, v));
        }
    }
    Json::Object(out)
}

pub fn type_name(j: &Json) -> &'static str {
    match j {
        Json::Null => "null",
        Json::Bool(true) => "true",
        Json::Bool(false) => "false",
        Json::Number(n) if n.is_f64() => "real",
        Json::Number(_) => "integer",
        Json::String(_) => "text",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// The part at an optional path.
pub fn part<'j>(doc: &'j Json, path: Option<&Value>) -> Result<Option<&'j Json>> {
    match path {
        None => Ok(Some(doc)),
        Some(p) => match path_of(p)? {
            Some(p) => Ok(find(doc, &steps(p)?)),
            None => Ok(None),
        },
    }
}

/// The columns of `json_each()` and `json_tree()`.
pub const COLUMNS: [&str; 8] = ["key", "value", "type", "atom", "id", "parent", "fullkey", "path"];

/// The rows of `json_each(doc[, path])`, or with `deep` of `json_tree(doc[, path])`.
pub fn table(doc: &Value, path: Option<&Value>, deep: bool) -> Result<Vec<Vec<Value>>> {
    let is_json = matches!(doc, Value::Json(_));
    let doc = document(doc)?;
    let root = match path {
        None => "$".to_string(),
        Some(p) => match path_of(p)? {
            Some(p) => p.to_string(),
            None => return Ok(Vec::new()),
        },
    };
    let Some(top) = find(&doc, &steps(&root)?) else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    let mut walk = Walk { out: &mut out, deep, is_json };
    if deep || !matches!(top, Json::Array(_) | Json::Object(_)) {
        // the key of the part itself: the last step that led to it
        let key = match steps(&root)?.pop() {
            Some(Step::Key(k)) => Value::Text(k),
            Some(Step::At(i)) => Value::Int(i as i64),
            _ => Value::Null,
        };
        walk.visit(top, key, Value::Null, root.clone(), root);
    } else {
        walk.members(top, Value::Null, &root);
    }
    Ok(out)
}

struct Walk<'o> {
    out: &'o mut Vec<Vec<Value>>,
    deep: bool,
    is_json: bool,
}

impl Walk<'_> {
    fn visit(&mut self, j: &Json, key: Value, parent: Value, fullkey: String, path: String) {
        let id = Value::Int(self.out.len() as i64);
        let plain = !matches!(j, Json::Array(_) | Json::Object(_));
        let value = match to_value(j) {
            // a list of values like SQLite's: TRUE and FALSE are the numbers 1 and 0
            Value::Bool(b) => Value::Int(b as i64),
            Value::Json(j) if !self.is_json => Value::Text(text(&j)),
            v => v,
        };
        let atom = if plain { value.clone() } else { Value::Null };
        self.out.push(vec![key, value, Value::from(type_name(j)), atom, id.clone(), parent, Value::Text(fullkey.clone()), Value::Text(path)]);
        if self.deep && !plain {
            self.members(j, id, &fullkey);
        }
    }

    fn members(&mut self, j: &Json, parent: Value, path: &str) {
        match j {
            Json::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    self.visit(x, Value::Int(i as i64), parent.clone(), format!("{path}[{i}]"), path.to_string());
                }
            }
            Json::Object(o) => {
                for (k, x) in o {
                    let plain = k.starts_with(|c: char| c.is_ascii_alphabetic()) && k.bytes().all(|b| b.is_ascii_alphanumeric());
                    let full = if plain { format!("{path}.{k}") } else { format!("{path}.\"{k}\"") };
                    self.visit(x, Value::Text(k.clone()), parent.clone(), full, path.to_string());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(s: &str) -> Json {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn paths_and_changes() {
        let doc = j(r#"{"a":[1,2,{"b":3}],"c d":"x","e":null}"#);
        let get = |p: &str| extract(&doc, &[Value::from(p)]).unwrap();
        assert_eq!(get("$.a[2].b"), Value::Int(3));
        assert_eq!(get("$.a[#-2]"), Value::Int(2));
        assert_eq!(get("$.\"c d\""), Value::from("x"));
        assert_eq!(get("$.c d"), Value::from("x"));
        assert_eq!((get("$.e"), get("$.zz"), get("$.a[9]")), (Value::Null, Value::Null, Value::Null));
        assert!(extract(&doc, &[Value::from("a.b")]).is_err() && extract(&doc, &[Value::from("$.a[x]")]).is_err());
        let edit = |text: &str, how, pairs: &[Value]| {
            let mut d = j(text);
            change(&mut d, pairs, how).unwrap();
            d.to_string()
        };
        assert_eq!(edit(r#"{"z":1}"#, Change::Set, &[Value::from("$.b.c"), Value::Int(2)]), r#"{"z":1,"b":{"c":2}}"#);
        assert_eq!(edit("[1,2]", Change::Insert, &[Value::from("$[#]"), Value::Int(9)]), "[1,2,9]");
        assert_eq!(edit(r#"{"a":1}"#, Change::Insert, &[Value::from("$.a"), Value::Int(9)]), r#"{"a":1}"#);
        assert_eq!(edit(r#"{"a":1}"#, Change::Replace, &[Value::from("$.b"), Value::Int(9)]), r#"{"a":1}"#);
        let mut d = j(r#"{"b":1,"a":[1,2,3],"c":4}"#);
        remove(&mut d, &[Value::from("$.b"), Value::from("$.a[0]"), Value::from("$.q.r")]).unwrap();
        assert_eq!(d.to_string(), r#"{"a":[2,3],"c":4}"#);
        assert_eq!(patch(j(r#"{"a":1,"b":{"c":2}}"#), &j(r#"{"a":null,"b":{"d":3}}"#)).to_string(), r#"{"b":{"c":2,"d":3}}"#);
    }

    #[test]
    fn rows_of_a_document() {
        let rows = table(&Value::from(r#"{"a":[10,true],"b c":null}"#), None, true).unwrap();
        let full: Vec<String> = rows.iter().map(|r| format!("{:?}", r[6])).collect();
        assert_eq!(full, ["$", "$.a", "$.a[0]", "$.a[1]", "$.\"b c\""].map(|s| format!("{:?}", Value::from(s))));
        assert_eq!(rows[1][1], Value::from("[10,true]"));
        assert_eq!(table(&Value::from("[3,1,2]"), None, false).unwrap().len(), 3);
        assert_eq!(table(&Value::from(r#"{"a":[1]}"#), Some(&Value::from("$.a")), false).unwrap()[0][6], Value::from("$.a[0]"));
        assert_eq!(table(&Value::from("5"), None, false).unwrap().len(), 1);
    }
}
