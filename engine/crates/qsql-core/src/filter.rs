//! Filters over document attributes and the tenant, written as JSON lists:
//! `["eq"|"ne"|"lt"|"le"|"gt"|"ge", field, value]`, `["in", field, [values]]`,
//! `["and", f, ...]`, `["or", f, ...]`, `["not", f]`. Unknown fields and type mismatches are
//! errors, never silently false.

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::Value;

use crate::bitmap::Bitmap;
use crate::error::{Error, Result};
use crate::model::{AttrType, AttrValue, Schema};

/// Field index into the schema's attributes; `TENANT` addresses the document's tenant.
pub const TENANT: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn test(self, ord: Ordering) -> bool {
        match self {
            CmpOp::Eq => ord == Ordering::Equal,
            CmpOp::Ne => ord != Ordering::Equal,
            CmpOp::Lt => ord == Ordering::Less,
            CmpOp::Le => ord != Ordering::Greater,
            CmpOp::Gt => ord == Ordering::Greater,
            CmpOp::Ge => ord != Ordering::Less,
        }
    }
}

/// Column-wise access to every slot's attributes, so a filter is evaluated over all slots at
/// once, a page of a column at a time (the columns are paged since E5.5). Text columns are
/// dictionary-encoded: per-slot ids plus the id -> value table. Values of dead slots are
/// arbitrary; callers intersect the result with the live slots. A filter whose value type
/// does not match its column (impossible after `Filter::parse`) falls back to `eval_rows`.
pub trait Columns {
    fn slots(&self) -> usize;
    /// Call `f` with (first slot, values) for every page of an int column; false if `field`
    /// is not one.
    fn int_pages(&self, field: usize, f: &mut dyn FnMut(usize, &[i64])) -> Result<bool>;
    /// The id -> value table of a text column.
    fn text_dict(&self, field: usize) -> Option<&[String]>;
    /// Like `int_pages` for the ids of a text column.
    fn text_pages(&self, field: usize, f: &mut dyn FnMut(usize, &[u32])) -> Result<bool>;
    fn eval_rows(&self, f: &Filter) -> Result<Bitmap>;
}

#[derive(Clone, Debug)]
pub enum Filter {
    Cmp(CmpOp, usize, AttrValue),
    In(usize, Vec<AttrValue>),
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(format!("filter: {}", msg.into()))
}

impl Filter {
    pub fn parse(json: &str, schema: &Schema) -> Result<Filter> {
        let v: Value = serde_json::from_str(json)?;
        Self::from_value(&v, schema)
    }

    fn from_value(v: &Value, schema: &Schema) -> Result<Filter> {
        let arr = v.as_array().ok_or_else(|| invalid(format!("expected a list, got {v}")))?;
        let op = arr.first().and_then(Value::as_str).ok_or_else(|| invalid("missing operator"))?;
        let arg = |i: usize| arr.get(i).ok_or_else(|| invalid(format!("{op} needs {} arguments", i)));
        match op {
            "and" | "or" => {
                let parts = arr[1..].iter().map(|x| Self::from_value(x, schema)).collect::<Result<Vec<_>>>()?;
                if parts.is_empty() {
                    return Err(invalid(format!("{op} needs at least one operand")));
                }
                Ok(if op == "and" { Filter::And(parts) } else { Filter::Or(parts) })
            }
            "not" => Ok(Filter::Not(Box::new(Self::from_value(arg(1)?, schema)?))),
            "in" => {
                let (field, kind) = field(arg(1)?, schema)?;
                let values = arg(2)?.as_array().ok_or_else(|| invalid("in needs a list of values"))?;
                Ok(Filter::In(field, values.iter().map(|x| value(x, kind)).collect::<Result<_>>()?))
            }
            "eq" | "ne" | "lt" | "le" | "gt" | "ge" => {
                let cmp = match op {
                    "eq" => CmpOp::Eq,
                    "ne" => CmpOp::Ne,
                    "lt" => CmpOp::Lt,
                    "le" => CmpOp::Le,
                    "gt" => CmpOp::Gt,
                    _ => CmpOp::Ge,
                };
                let (field, kind) = field(arg(1)?, schema)?;
                Ok(Filter::Cmp(cmp, field, value(arg(2)?, kind)?))
            }
            _ => Err(invalid(format!("unknown operator {op:?}"))),
        }
    }

    pub fn eval(&self, attrs: &[AttrValue], tenant: &str) -> bool {
        match self {
            Filter::Cmp(op, f, v) => op.test(compare(*f, attrs, tenant, v)),
            Filter::In(f, vs) => vs.iter().any(|v| compare(*f, attrs, tenant, v) == Ordering::Equal),
            Filter::And(ps) => ps.iter().all(|p| p.eval(attrs, tenant)),
            Filter::Or(ps) => ps.iter().any(|p| p.eval(attrs, tenant)),
            Filter::Not(p) => !p.eval(attrs, tenant),
        }
    }

    /// The slots that pass, computed column by column; equal to `eval` on every slot.
    pub fn bitmap<C: Columns + ?Sized>(&self, c: &C) -> Result<Bitmap> {
        let n = c.slots();
        match self {
            Filter::Cmp(op, f, AttrValue::Int(v)) => {
                let mut b = Bitmap::new(n);
                let found = c.int_pages(*f, &mut |base, vals| set_where(&mut b, base, vals.len(), |i| op.test(vals[i].cmp(v))))?;
                if found {
                    Ok(b)
                } else {
                    c.eval_rows(self)
                }
            }
            Filter::Cmp(op, f, AttrValue::Text(v)) => match c.text_dict(*f) {
                Some(dict) => {
                    let pass: Vec<bool> = dict.iter().map(|s| op.test(s.as_str().cmp(v.as_str()))).collect();
                    text_bitmap(c, n, *f, &pass)
                }
                None => c.eval_rows(self),
            },
            Filter::In(f, vs) => {
                let ints: Option<HashSet<i64>> = vs.iter().map(|v| if let AttrValue::Int(i) = v { Some(*i) } else { None }).collect();
                let texts: Option<HashSet<&str>> = vs.iter().map(|v| if let AttrValue::Text(s) = v { Some(s.as_str()) } else { None }).collect();
                if let Some(set) = ints {
                    let mut b = Bitmap::new(n);
                    if c.int_pages(*f, &mut |base, vals| set_where(&mut b, base, vals.len(), |i| set.contains(&vals[i])))? {
                        return Ok(b);
                    }
                }
                match (c.text_dict(*f), texts) {
                    (Some(dict), Some(set)) => {
                        let pass: Vec<bool> = dict.iter().map(|s| set.contains(s.as_str())).collect();
                        text_bitmap(c, n, *f, &pass)
                    }
                    _ => c.eval_rows(self),
                }
            }
            Filter::And(ps) => {
                let mut b = ps[0].bitmap(c)?;
                for p in &ps[1..] {
                    b.and(&p.bitmap(c)?);
                }
                Ok(b)
            }
            Filter::Or(ps) => {
                let mut b = ps[0].bitmap(c)?;
                for p in &ps[1..] {
                    b.or(&p.bitmap(c)?);
                }
                Ok(b)
            }
            Filter::Not(p) => {
                let mut b = p.bitmap(c)?;
                b.not();
                Ok(b)
            }
        }
    }

    /// The first top-level conjunct this row fails, for explaining an exclusion.
    pub fn first_failure(&self, attrs: &[AttrValue], tenant: &str, schema: &Schema) -> Option<String> {
        match self {
            Filter::And(ps) => ps.iter().find_map(|p| p.first_failure(attrs, tenant, schema)),
            _ if self.eval(attrs, tenant) => None,
            _ => Some(self.describe(schema)),
        }
    }

    pub fn describe(&self, schema: &Schema) -> String {
        let name = |f: usize| if f == TENANT { "tenant".to_string() } else { schema.attrs[f].0.clone() };
        let val = |v: &AttrValue| match v {
            AttrValue::Int(i) => i.to_string(),
            AttrValue::Text(s) => format!("{s:?}"),
        };
        match self {
            Filter::Cmp(op, f, v) => {
                let sym = match op {
                    CmpOp::Eq => "=",
                    CmpOp::Ne => "<>",
                    CmpOp::Lt => "<",
                    CmpOp::Le => "<=",
                    CmpOp::Gt => ">",
                    CmpOp::Ge => ">=",
                };
                format!("{} {sym} {}", name(*f), val(v))
            }
            Filter::In(f, vs) => format!("{} IN ({})", name(*f), vs.iter().map(val).collect::<Vec<_>>().join(", ")),
            Filter::And(ps) => ps.iter().map(|p| p.describe(schema)).collect::<Vec<_>>().join(" AND "),
            Filter::Or(ps) => format!("({})", ps.iter().map(|p| p.describe(schema)).collect::<Vec<_>>().join(" OR ")),
            Filter::Not(p) => format!("NOT ({})", p.describe(schema)),
        }
    }
}

fn field(v: &Value, schema: &Schema) -> Result<(usize, AttrType)> {
    let name = v.as_str().ok_or_else(|| invalid("field name must be a string"))?;
    if name == "tenant" {
        return Ok((TENANT, AttrType::Text));
    }
    let i = schema.attr_index(name).ok_or_else(|| invalid(format!("unknown field {name:?}")))?;
    Ok((i, schema.attrs[i].1))
}

fn value(v: &Value, kind: AttrType) -> Result<AttrValue> {
    match kind {
        AttrType::Int => v.as_i64().map(AttrValue::Int).ok_or_else(|| invalid(format!("expected an integer, got {v}"))),
        AttrType::Text => v.as_str().map(|s| AttrValue::Text(s.to_string())).ok_or_else(|| invalid(format!("expected a string, got {v}"))),
    }
}

/// Set the bits of the slots `base..base + len` (clipped to the bitmap) for which `pass`
/// holds, `pass` taking the index within the page.
fn set_where(b: &mut Bitmap, base: usize, len: usize, pass: impl Fn(usize) -> bool) {
    let end = (base + len).min(b.len());
    for i in base..end {
        if pass(i - base) {
            b.set(i);
        }
    }
}

/// `pass` is indexed by dictionary id.
fn text_bitmap<C: Columns + ?Sized>(c: &C, n: usize, field: usize, pass: &[bool]) -> Result<Bitmap> {
    let mut b = Bitmap::new(n);
    c.text_pages(field, &mut |base, ids| set_where(&mut b, base, ids.len(), |i| pass.get(ids[i] as usize).copied().unwrap_or(false)))?;
    Ok(b)
}

fn compare(field: usize, attrs: &[AttrValue], tenant: &str, v: &AttrValue) -> Ordering {
    match (field, v) {
        (TENANT, AttrValue::Text(s)) => tenant.cmp(s.as_str()),
        (TENANT, AttrValue::Int(_)) => Ordering::Less, // rejected at parse time
        (f, v) => attrs[f].cmp(v),
    }
}
