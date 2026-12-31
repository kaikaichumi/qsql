//! Lexer, syntax tree and parser of the SQL dialect (see the module doc of `sql`).

mod statement;

use std::sync::Arc;

pub use statement::*;

use crate::error::{Error, Result};
use crate::value::{Type, Value};

// ---- lexer ----

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    /// An unquoted word: a keyword or a name (names are compared without regard to case).
    Ident(String),
    /// A "quoted", `quoted` or [quoted] name.
    Quoted(String),
    Str(String),
    /// `x'00ff'`
    Blob(Vec<u8>),
    Int(i64),
    Float(f64),
    Param(usize),
    Punct(&'static str),
}

const PUNCTS: [&str; 32] = [
    "->>", "->", "=>", "==", "<=", ">=", "!=", "<>", "<<", ">>", "||", "::", "(", ")", ",", ";", "*", "[", "]", "=", "<", ">", ".", "+", "-", "/", "%", ":", "&", "|", "~", "^",
];

pub fn bad(pos: usize, msg: impl Into<String>) -> Error {
    Error::Invalid(format!("sql: {} (at byte {pos})", msg.into()))
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

/// Whether a name goes on with this byte (a name may hold any character beyond ASCII).
fn word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

fn word_start(c: u8) -> bool {
    word_byte(c) && !c.is_ascii_digit()
}

/// The tokens of a text with their positions, where each ends, and the names of its parameters in the order
/// they first appear (empty when they are written `?`, `?1` or `$1`).
fn lex(src: &str) -> Result<(Vec<(usize, Tok)>, Vec<usize>, Vec<String>)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    // where each token ends
    let mut ends: Vec<usize> = Vec::new();
    let mut i = 0;
    // `?` parameters so far, whether a `$n` or `?n` was seen, and the names seen: a text uses
    // one of the three ways
    let (mut questions, mut numbered, mut names) = (0usize, false, Vec::<String>::new());
    const MIXED: &str = "write the parameters of one text in one way: as ?, as $1, $2, ... or as :name";
    while i < b.len() {
        if ends.len() < out.len() {
            ends.push(i);
        }
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            loop {
                if i + 1 >= b.len() {
                    return Err(bad(start, "unterminated comment"));
                }
                if b[i] == b'*' && b[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        let start = i;
        if (c == b'x' || c == b'X') && b.get(i + 1) == Some(&b'\'') {
            let digits = i + 2;
            let end = b[digits..].iter().position(|&d| d == b'\'').map(|n| digits + n).ok_or_else(|| bad(start, "unterminated x'...'"))?;
            let hex = b[digits..end].iter().map(|&d| (d as char).to_digit(16).map(|d| d as u8)).collect::<Option<Vec<u8>>>().filter(|h| h.len() % 2 == 0);
            let hex = hex.ok_or_else(|| bad(start, "x'...' holds pairs of hexadecimal digits"))?;
            out.push((start, Tok::Blob(hex.chunks(2).map(|d| d[0] << 4 | d[1]).collect())));
            i = end + 1;
            continue;
        }
        // [name]: a bracket with a word right behind it (a vector has numbers there)
        if c == b'[' && b.get(i + 1).is_some_and(|&n| word_start(n)) {
            let end = src[i..].find(']').map(|n| i + n).ok_or_else(|| bad(start, "unterminated [name]"))?;
            out.push((start, Tok::Quoted(src[i + 1..end].to_string())));
            i = end + 1;
            continue;
        }
        if c == b'\'' || c == b'"' || c == b'`' {
            let mut s = String::new();
            i += 1;
            loop {
                let Some(&ch) = b.get(i) else { return Err(bad(start, if c == b'\'' { "unterminated string" } else { "unterminated quoted name" })) };
                if ch == c {
                    if b.get(i + 1) == Some(&c) {
                        s.push(c as char);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let len = utf8_len(ch);
                s.push_str(b.get(i..i + len).and_then(|x| std::str::from_utf8(x).ok()).ok_or_else(|| bad(i, "bad UTF-8"))?);
                i += len;
            }
            if c != b'\'' && s.is_empty() {
                return Err(bad(start, "an empty quoted name"));
            }
            out.push((start, if c == b'\'' { Tok::Str(s) } else { Tok::Quoted(s) }));
            continue;
        }
        // :name, @name, $name
        if matches!(c, b':' | b'@' | b'$') && b.get(i + 1).is_some_and(|&n| word_start(n)) {
            if questions > 0 || numbered {
                return Err(bad(start, MIXED));
            }
            i += 1;
            while i < b.len() && word_byte(b[i]) {
                i += 1;
            }
            let name = &src[start + 1..i];
            let at = names.iter().position(|n| n == name).unwrap_or_else(|| {
                names.push(name.to_string());
                names.len() - 1
            });
            out.push((start, Tok::Param(at)));
            continue;
        }
        if c == b'?' {
            // the n-th `?` of the text is its n-th parameter (E13: what Python's and most
            // other drivers' users write)
            if !b.get(i + 1).is_some_and(u8::is_ascii_digit) {
                if numbered || !names.is_empty() {
                    return Err(bad(start, MIXED));
                }
                out.push((start, Tok::Param(questions)));
                questions += 1;
                i += 1;
                continue;
            }
        }
        if c == b'$' || c == b'?' {
            if questions > 0 || !names.is_empty() {
                return Err(bad(start, MIXED));
            }
            numbered = true;
            i += 1;
            let d = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if d == i {
                return Err(bad(start, "parameter needs a number, like $1"));
            }
            let n: usize = src[d..i].parse().map_err(|_| bad(start, "bad parameter number"))?;
            if n == 0 {
                return Err(bad(start, "parameters start at $1"));
            }
            out.push((start, Tok::Param(n - 1)));
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            // digits, with _ between them where the writer likes
            let digits = |i: &mut usize, hex: bool| {
                let is = |c: Option<&u8>| c.is_some_and(|c| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() });
                while is(b.get(*i)) || (*i > start && b.get(*i) == Some(&b'_') && is(b.get(*i - 1)) && is(b.get(*i + 1))) {
                    *i += 1;
                }
            };
            let token = if c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X')) && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit) {
                i += 2;
                digits(&mut i, true);
                let text = src[start + 2..i].replace('_', "");
                Tok::Int(u64::from_str_radix(&text, 16).map_err(|_| bad(start, "a hexadecimal number has at most 16 digits"))? as i64)
            } else {
                let mut float = false;
                digits(&mut i, false);
                if b.get(i) == Some(&b'.') {
                    float = true;
                    i += 1;
                    digits(&mut i, false);
                }
                if matches!(b.get(i), Some(b'e' | b'E')) {
                    let j = i + 1 + matches!(b.get(i + 1), Some(b'+' | b'-')) as usize;
                    if b.get(j).is_some_and(u8::is_ascii_digit) {
                        float = true;
                        i = j;
                        digits(&mut i, false);
                    }
                }
                let text = src[start..i].replace('_', "");
                match text.parse::<i64>() {
                    Ok(v) if !float => Tok::Int(v),
                    // (the float SQLite reads, which is the nearest one to the first 19 digits)
                    _ => Tok::Float(crate::value::atof(text.as_bytes()).0),
                }
            };
            // 12abc is a slip, not a 12 and the name abc
            if b.get(i).is_some_and(|&n| word_byte(n)) {
                return Err(bad(start, format!("a number followed by {:?}", src[i..].chars().next().unwrap_or(' '))));
            }
            out.push((start, token));
            continue;
        }
        if word_start(c) {
            while i < b.len() && word_byte(b[i]) {
                i += 1;
            }
            out.push((start, Tok::Ident(src[start..i].to_string())));
            continue;
        }
        let mut matched = false;
        for p in PUNCTS {
            if src[i..].starts_with(p) {
                out.push((start, Tok::Punct(p)));
                i += p.len();
                matched = true;
                break;
            }
        }
        if !matched {
            return Err(bad(start, format!("unexpected character {:?}", src[i..].chars().next().unwrap_or('?'))));
        }
    }
    if ends.len() < out.len() {
        ends.push(i);
    }
    Ok((out, ends, names))
}

// ---- syntax tree ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    BitAnd,
    BitOr,
    Shl,
    Shr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LikeKind {
    Like,
    /// `ILIKE`: case does not count.
    ILike,
    /// `*`, `?` and `[a-z]`.
    Glob,
}

/// One end of a window's frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Edge {
    Unbounded,
    Current,
    Preceding(Expr),
    Following(Expr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnit {
    Rows,
    Range,
    Groups,
}

/// The rows of the frame that are left out of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclude {
    Nothing,
    Current,
    Group,
    Ties,
}

/// `ROWS BETWEEN start AND end EXCLUDE ...`
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub unit: FrameUnit,
    pub start: Edge,
    pub end: Edge,
    pub exclude: Exclude,
}

/// What stands in the parentheses after OVER, or after `WINDOW name AS`.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct WindowSpec {
    /// A window of the WINDOW clause this one starts from.
    pub base: Option<String>,
    pub partition: Vec<Expr>,
    pub order: Vec<OrderItem>,
    pub frame: Option<Frame>,
}

/// The name `+x` is a function by: none that can be written.
pub const PLUS: &str = "+";

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// `RAISE(IGNORE)`, `RAISE(ABORT, message)`: in a trigger.
    Raise(OnFail, Option<Box<Expr>>),
    Lit(Value),
    Param(usize),
    /// `[table.]column`
    Col(Option<String>, String),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Bin(Op, Box<Expr>, Box<Expr>),
    /// `IS NULL` (false) or `IS NOT NULL` (true).
    IsNull(Box<Expr>, bool),
    /// `a IS b`, `a IS NOT b` (true): equal, with NULL equal to NULL; never unknown.
    Is(Box<Expr>, Box<Expr>, bool),
    /// `(a, b)`: stands only where rows are compared.
    Row(Vec<Expr>),
    /// The collation's name as written: a program's, or BINARY, NOCASE, RTRIM.
    Collate(Box<Expr>, String),
    /// The flag negates: `NOT IN`, `NOT LIKE`, ...
    InList(Box<Expr>, Vec<Expr>, bool),
    InQuery(Box<Expr>, Box<Query>, bool),
    Between(Box<Expr>, Box<Expr>, Box<Expr>, bool),
    Like { expr: Box<Expr>, pattern: Box<Expr>, escape: Option<Box<Expr>>, negated: bool, kind: LikeKind },
    Case(Option<Box<Expr>>, Vec<(Expr, Expr)>, Option<Box<Expr>>),
    Cast(Box<Expr>, Type),
    /// `order` and `filter` belong to aggregates: `group_concat(x ORDER BY y) FILTER (WHERE z)`.
    Func { name: String, args: Vec<Expr>, distinct: bool, star: bool, order: Vec<OrderItem>, filter: Option<Box<Expr>> },
    /// A function (a `Func`) over a window.
    Window(Box<Expr>, Box<WindowSpec>),
    Exists(Box<Query>),
    Scalar(Box<Query>),
    /// The value of one column of the single row a subquery returns: `SET (a, b) = (SELECT ...)`.
    ScalarOf(Box<Query>, usize),
}

impl Expr {
    /// The expressions this one is made of (queries inside it are not entered).
    pub fn each<'e>(&'e self, f: &mut dyn FnMut(&'e Expr)) {
        let sorted = |order: &'e [OrderItem], f: &mut dyn FnMut(&'e Expr)| order.iter().for_each(|o| f(&o.expr));
        match self {
            Expr::Raise(_, m) => m.iter().for_each(|e| f(e)),
            Expr::Lit(_) | Expr::Param(_) | Expr::Col(..) | Expr::Exists(_) | Expr::Scalar(_) | Expr::ScalarOf(..) => {}
            Expr::Neg(x) | Expr::Not(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) | Expr::Collate(x, _) | Expr::InQuery(x, _, _) => f(x),
            Expr::Bin(_, a, b) | Expr::Is(a, b, _) => {
                f(a);
                f(b);
            }
            Expr::Row(list) => list.iter().for_each(f),
            Expr::InList(x, list, _) => {
                f(x);
                list.iter().for_each(f);
            }
            Expr::Between(x, lo, hi, _) => {
                f(x);
                f(lo);
                f(hi);
            }
            Expr::Like { expr, pattern, escape, .. } => {
                f(expr);
                f(pattern);
                escape.iter().for_each(|e| f(e));
            }
            Expr::Case(op, whens, otherwise) => {
                op.iter().for_each(|e| f(e));
                whens.iter().for_each(|(w, t)| {
                    f(w);
                    f(t);
                });
                otherwise.iter().for_each(|e| f(e));
            }
            Expr::Func { args, order, filter, .. } => {
                args.iter().for_each(&mut *f);
                sorted(order, f);
                filter.iter().for_each(|e| f(e));
            }
            Expr::Window(func, spec) => {
                // (the function itself is no call of its own)
                func.each(f);
                spec.partition.iter().for_each(&mut *f);
                sorted(&spec.order, f);
            }
        }
    }

    pub fn func(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Func { name: name.to_string(), args, distinct: false, star: false, order: Vec::new(), filter: None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOp {
    Union,
    Except,
    Intersect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cte {
    pub name: String,
    /// `name (a, b) AS ...`
    pub columns: Option<Vec<String>>,
    pub query: Arc<Query>,
    /// Declared after WITH RECURSIVE (or not: it is recursive when it reads itself).
    pub recursive: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub with: Vec<Cte>,
    pub body: Body,
    pub order: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// `FETCH APPROX [(recall)]`: the target recall of an approximate retrieval.
    pub approx: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Select(Box<Select>),
    Set(SetOp, bool, Box<Body>, Box<Body>),
    Values(Vec<Vec<Expr>>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// `*` or `alias.*`
    Star(Option<String>),
    /// The expression, its alias, and what its column is called: the alias as it was
    /// written, or the expression's source text.
    Expr(Expr, Option<String>, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Table(String),
    Query(Arc<Query>),
    /// A function that returns rows: `json_each(...)`, `generate_series(...)`.
    Func(String, Vec<Expr>),
    /// `retrieve([index,] name => value, ...)`; the position is for error messages. A
    /// retrieval index named first becomes the argument `index`.
    Retrieve(Vec<(String, Expr)>, usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct From {
    pub source: Source,
    pub alias: Option<String>,
    pub join: Join,
    pub on: Option<Expr>,
    /// `USING (a, b)`: these columns are equal and become one.
    pub using: Vec<String>,
    /// `NATURAL`: USING with every column both sides have.
    pub natural: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<Item>,
    pub from: Vec<From>,
    pub filter: Option<Expr>,
    pub group: Vec<Expr>,
    pub having: Option<Expr>,
    /// `WINDOW name AS (...)`
    pub windows: Vec<(String, WindowSpec)>,
    /// `AS PRINCIPAL 'p'`: whose permissions a retrieval applies.
    pub principal: Option<String>,
}

/// `CREATE RETRIEVAL INDEX name ON table (text columns) [options]`.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RetrievalSpec {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub if_not_exists: bool,
    /// `CHUNK size [OVERLAP n]`, in characters.
    pub chunk: Option<(u32, u32)>,
    /// `VECTOR column`: the row brings its vector.
    pub vector: Option<String>,
    /// `EMBED WITH 'model'`: the engine asks the registered model (or, after `VECTOR column
    /// MODEL 'model'`, only records where the vectors come from).
    pub model: Option<String>,
    pub embed: bool,
    pub dimension: Option<u32>,
    pub asynchronous: bool,
    pub filters: Vec<String>,
    pub tenant: Option<String>,
    pub acl: Option<String>,
    pub analyzer: Option<String>,
}

/// Function-call statements: `SELECT name(args)` with nothing else.
pub const CALLS: [&str; 12] = ["status", "chunk_text", "fusion_profile", "scan", "acl_pairs", "analyzers", "analyze", "check", "tables", "retrieval_indexes", "embeddings", "embed_pending"];

/// Words that are never a bare name or alias.
const RESERVED: [&str; 62] = [
    "select", "from", "where", "group", "having", "order", "limit", "offset", "fetch", "union", "intersect", "except", "join", "inner", "left", "right", "full", "cross", "outer", "on", "as", "and", "or", "not", "in",
    "is", "null", "like", "ilike", "between", "case", "when", "then", "else", "end", "exists", "distinct", "all", "values", "set", "insert", "update", "delete", "create", "drop", "alter", "table", "into", "true", "false",
    "using", "returning", "with", "by", "asc", "desc", "primary", "unique", "default", "cast", "natural", "for",
];

/// Reserved words that are names all the same where nothing but a name (or an expression) can
/// stand, as in SQLite: a column called `desc` or `offset`.
const SOFT: [&str; 19] = ["asc", "by", "cast", "cross", "desc", "end", "fetch", "for", "full", "ilike", "inner", "left", "like", "natural", "offset", "outer", "right", "with", "all"];

pub fn is_reserved(name: &str) -> bool {
    RESERVED.contains(&name.to_ascii_lowercase().as_str())
}

/// The tokens of a text with where they stand in it: for a change of a name in it.
pub struct Tokens {
    toks: Vec<(usize, Tok)>,
    ends: Vec<usize>,
}

impl Tokens {
    pub fn len(&self) -> usize {
        self.toks.len()
    }

    pub fn get(&self, i: usize) -> Option<&Tok> {
        self.toks.get(i).map(|t| &t.1)
    }

    pub fn start(&self, i: usize) -> usize {
        self.toks[i].0
    }

    pub fn end(&self, i: usize) -> usize {
        self.ends[i]
    }
}

/// How many parameters a text takes, and their names when they have names.
pub fn parameters(text: &str) -> Result<(usize, Vec<String>)> {
    let (toks, _, names) = lex(text)?;
    let count = toks.iter().map(|(_, t)| if let Tok::Param(n) = t { n + 1 } else { 0 }).max().unwrap_or(0);
    Ok((count, names))
}

pub fn tokens(text: &str) -> Result<Tokens> {
    let (toks, ends, _) = lex(text)?;
    Ok(Tokens { toks, ends })
}

/// A text that is one expression.
pub fn expression(text: &str) -> Result<Expr> {
    let (toks, ends, names) = lex(text)?;
    let mut p = Parser { src: text, toks, ends, pos: 0 };
    let e = p.expr()?;
    if p.peek().is_some() || !names.is_empty() {
        return Err(bad(p.at(), "expected one expression without parameters"));
    }
    Ok(e)
}

// ---- parser ----

struct Parser<'a> {
    src: &'a str,
    toks: Vec<(usize, Tok)>,
    ends: Vec<usize>,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|t| &t.1)
    }

    fn peek_at(&self, n: usize) -> Option<&Tok> {
        self.toks.get(self.pos + n).map(|t| &t.1)
    }

    fn at(&self) -> usize {
        self.toks.get(self.pos).map_or(self.src.len(), |t| t.0)
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).map(|t| t.1.clone());
        self.pos += 1;
        t
    }

    fn kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.kw_at(0, kw)
    }

    fn take_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.take_kw(kw) {
            Ok(())
        } else {
            Err(bad(self.at(), format!("expected {kw}")))
        }
    }

    fn is_punct(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Tok::Punct(q)) if *q == p)
    }

    fn take_punct(&mut self, p: &str) -> bool {
        if self.is_punct(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, p: &str) -> Result<()> {
        if self.take_punct(p) {
            Ok(())
        } else {
            Err(bad(self.at(), format!("expected {p:?}")))
        }
    }

    fn string(&mut self) -> Result<String> {
        let at = self.at();
        match self.next() {
            Some(Tok::Str(s)) => Ok(s),
            _ => Err(bad(at, "expected a string literal")),
        }
    }

    /// A table, column, index or alias name: a quoted name as written, a bare one folded to
    /// lower case.
    fn name(&mut self) -> Result<String> {
        let at = self.at();
        match self.next() {
            Some(Tok::Quoted(s)) => Ok(s),
            Some(Tok::Ident(s)) if !is_reserved(&s) || SOFT.contains(&s.to_ascii_lowercase().as_str()) => Ok(s.to_ascii_lowercase()),
            Some(Tok::Ident(s)) => Err(bad(at, format!("{s} is a reserved word; write it in double quotes to use it as a name"))),
            _ => Err(bad(at, "expected a name")),
        }
    }

    /// The same where a name is given to something: kept as it is written.
    fn declared(&mut self) -> Result<String> {
        let written = match self.peek() {
            Some(Tok::Ident(s)) => Some(s.clone()),
            _ => None,
        };
        let name = self.name()?;
        Ok(written.unwrap_or(name))
    }

    fn declared_list(&mut self) -> Result<Vec<String>> {
        self.expect_punct("(")?;
        let mut out = Vec::new();
        loop {
            out.push(self.declared()?);
            if self.take_punct(")") {
                return Ok(out);
            }
            self.expect_punct(",")?;
        }
    }

    fn is_name(&self) -> bool {
        match self.peek() {
            Some(Tok::Quoted(_)) => true,
            Some(Tok::Ident(s)) => !RESERVED.contains(&s.to_ascii_lowercase().as_str()),
            _ => false,
        }
    }

    fn int(&mut self) -> Result<i64> {
        let at = self.at();
        let neg = self.take_punct("-");
        match self.next() {
            Some(Tok::Int(v)) => Ok(if neg { -v } else { v }),
            _ => Err(bad(at, "expected an integer")),
        }
    }

    fn number(&mut self) -> Result<f64> {
        let at = self.at();
        let neg = self.take_punct("-");
        let v = match self.next() {
            Some(Tok::Int(v)) => v as f64,
            Some(Tok::Float(v)) => v,
            _ => return Err(bad(at, "expected a number")),
        };
        Ok(if neg { -v } else { v })
    }

    /// A literal value: a number (with sign), a string, TRUE, FALSE or NULL.
    fn literal(&mut self) -> Result<Value> {
        let at = self.at();
        if self.take_kw("TRUE") {
            return Ok(Value::Bool(true));
        }
        if self.take_kw("FALSE") {
            return Ok(Value::Bool(false));
        }
        if self.take_kw("NULL") {
            return Ok(Value::Null);
        }
        let neg = self.take_punct("-");
        match self.next() {
            Some(Tok::Int(v)) => Ok(Value::Int(if neg { -v } else { v })),
            Some(Tok::Float(v)) => Ok(Value::Float(if neg { -v } else { v })),
            Some(Tok::Str(s)) if !neg => Ok(Value::Text(s)),
            _ => Err(bad(at, "expected a literal: a number, a string, TRUE, FALSE or NULL")),
        }
    }

    fn name_list(&mut self) -> Result<Vec<String>> {
        self.expect_punct("(")?;
        let mut out = Vec::new();
        loop {
            out.push(self.name()?);
            if self.take_punct(")") {
                return Ok(out);
            }
            self.expect_punct(",")?;
        }
    }

    fn string_list(&mut self) -> Result<Vec<String>> {
        self.expect_punct("(")?;
        let mut out = Vec::new();
        if self.take_punct(")") {
            return Ok(out);
        }
        loop {
            out.push(self.string()?);
            if self.take_punct(")") {
                return Ok(out);
            }
            self.expect_punct(",")?;
        }
    }

    // ---- expressions ----

    fn expr(&mut self) -> Result<Expr> {
        let mut left = self.and_expr()?;
        while self.take_kw("OR") {
            let right = self.and_expr()?;
            left = Expr::Bin(Op::Or, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let mut left = self.not_expr()?;
        while self.take_kw("AND") {
            let right = self.not_expr()?;
            left = Expr::Bin(Op::And, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.take_kw("NOT") {
            return Ok(Expr::Not(Box::new(self.not_expr()?)));
        }
        self.equal_expr()
    }

    fn subquery_ahead(&self) -> bool {
        self.is_punct("(") && (self.kw_at(1, "SELECT") || self.kw_at(1, "WITH") || self.kw_at(1, "VALUES"))
    }

    /// `=`, `IS`, `IN`, `LIKE`, `BETWEEN` and their like, from left to right. `<` and the
    /// other comparisons bind more tightly, then the bit operators, `+`, `*`, and `||` (the
    /// order of SQLite).
    fn equal_expr(&mut self) -> Result<Expr> {
        let mut left = self.cmp_expr()?;
        loop {
            let at = self.at();
            let op = match self.peek() {
                Some(Tok::Punct("=" | "==")) => Some(Op::Eq),
                Some(Tok::Punct("!=" | "<>")) => Some(Op::Ne),
                _ => None,
            };
            if let Some(op) = op {
                self.pos += 1;
                let right = self.cmp_expr()?;
                left = compare_rows(op, left, right, at)?;
                continue;
            }
            if self.take_kw("ISNULL") {
                left = Expr::IsNull(Box::new(left), false);
                continue;
            }
            if self.take_kw("NOTNULL") {
                left = Expr::IsNull(Box::new(left), true);
                continue;
            }
            if self.take_kw("IS") {
                let mut negated = self.take_kw("NOT");
                if self.is_kw("DISTINCT") && self.kw_at(1, "FROM") {
                    self.pos += 2;
                    negated = !negated;
                }
                let right = self.cmp_expr()?;
                left = match right {
                    Expr::Lit(Value::Null) => Expr::IsNull(Box::new(left), negated),
                    // IS TRUE asks whether the value counts as true, not whether it is 1
                    Expr::Lit(Value::Bool(b)) => {
                        let holds = if b { left } else { Expr::Not(Box::new(left)) };
                        Expr::Is(Box::new(Expr::Not(Box::new(Expr::Not(Box::new(holds))))), Box::new(Expr::Lit(Value::Bool(true))), negated)
                    }
                    right => Expr::Is(Box::new(left), Box::new(right), negated),
                };
                continue;
            }
            let negated = self.take_kw("NOT");
            if negated && self.take_kw("NULL") {
                left = Expr::IsNull(Box::new(left), true);
                continue;
            }
            if self.take_kw("IN") {
                if self.subquery_ahead() {
                    self.pos += 1;
                    let q = self.query()?;
                    self.expect_punct(")")?;
                    left = Expr::InQuery(Box::new(left), Box::new(q), negated);
                } else if self.is_punct("(") {
                    let list = self.expr_list()?;
                    if matches!(left, Expr::Row(_)) {
                        // (a, b) IN ((1, 2), (3, 4))
                        let mut any = Expr::Lit(Value::Bool(false));
                        for item in list {
                            any = Expr::Bin(Op::Or, Box::new(any), Box::new(compare_rows(Op::Eq, left.clone(), item, at)?));
                        }
                        left = if negated { Expr::Not(Box::new(any)) } else { any };
                    } else {
                        left = Expr::InList(Box::new(left), list, negated);
                    }
                } else {
                    // x IN t: the table's only column
                    let from = From { source: Source::Table(self.table_name()?), alias: None, join: Join::Inner, on: None, using: Vec::new(), natural: false };
                    let select = Select { items: vec![Item::Star(None)], from: vec![from], ..Select::default() };
                    left = Expr::InQuery(Box::new(left), Box::new(Query::of(Body::Select(Box::new(select)))), negated);
                }
                continue;
            }
            if self.take_kw("BETWEEN") {
                let lo = self.cmp_expr()?;
                self.expect_kw("AND")?;
                let hi = self.cmp_expr()?;
                left = if matches!(left, Expr::Row(_)) {
                    let both = Expr::Bin(Op::And, Box::new(compare_rows(Op::Ge, left.clone(), lo, at)?), Box::new(compare_rows(Op::Le, left, hi, at)?));
                    if negated { Expr::Not(Box::new(both)) } else { both }
                } else {
                    Expr::Between(Box::new(left), Box::new(lo), Box::new(hi), negated)
                };
                continue;
            }
            let kind = if self.take_kw("LIKE") {
                Some(LikeKind::Like)
            } else if self.take_kw("ILIKE") {
                Some(LikeKind::ILike)
            } else if self.take_kw("GLOB") {
                Some(LikeKind::Glob)
            } else {
                None
            };
            if let Some(kind) = kind {
                let pattern = self.cmp_expr()?;
                let escape = if kind != LikeKind::Glob && self.take_kw("ESCAPE") { Some(Box::new(self.cmp_expr()?)) } else { None };
                left = Expr::Like { expr: Box::new(left), pattern: Box::new(pattern), escape, negated, kind };
                continue;
            }
            if negated {
                return Err(bad(at, "expected IN, LIKE, GLOB, BETWEEN or NULL after NOT"));
            }
            return Ok(left);
        }
    }

    fn cmp_expr(&mut self) -> Result<Expr> {
        let mut left = self.bit_expr()?;
        loop {
            let at = self.at();
            let op = match self.peek() {
                Some(Tok::Punct("<")) => Op::Lt,
                Some(Tok::Punct("<=")) => Op::Le,
                Some(Tok::Punct(">")) => Op::Gt,
                Some(Tok::Punct(">=")) => Op::Ge,
                _ => return Ok(left),
            };
            self.pos += 1;
            let right = self.bit_expr()?;
            left = compare_rows(op, left, right, at)?;
        }
    }

    fn bit_expr(&mut self) -> Result<Expr> {
        let mut left = self.add_expr()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Punct("&")) => Op::BitAnd,
                Some(Tok::Punct("|")) => Op::BitOr,
                Some(Tok::Punct("<<")) => Op::Shl,
                Some(Tok::Punct(">>")) => Op::Shr,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::Bin(op, Box::new(left), Box::new(self.add_expr()?));
        }
    }

    fn add_expr(&mut self) -> Result<Expr> {
        let mut left = self.mul_expr()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Punct("+")) => Op::Add,
                Some(Tok::Punct("-")) => Op::Sub,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::Bin(op, Box::new(left), Box::new(self.mul_expr()?));
        }
    }

    fn mul_expr(&mut self) -> Result<Expr> {
        let mut left = self.concat_expr()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Punct("*")) => Op::Mul,
                Some(Tok::Punct("/")) => Op::Div,
                Some(Tok::Punct("%")) => Op::Mod,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::Bin(op, Box::new(left), Box::new(self.concat_expr()?));
        }
    }

    fn concat_expr(&mut self) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            if self.take_punct("||") {
                left = Expr::Bin(Op::Concat, Box::new(left), Box::new(self.unary()?));
            } else if self.take_punct("->") {
                left = Expr::func("json_arrow", vec![left, self.unary()?]);
            } else if self.take_punct("->>") {
                left = Expr::func("json_arrow_text", vec![left, self.unary()?]);
            } else {
                return Ok(left);
            }
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.take_punct("-") {
            // -9223372036854775808 is the least integer, although 9223372036854775808 alone is
            // too big for one (as in SQLite)
            if let (Some(Tok::Float(_)), Some((start, _)), Some(&end)) = (self.peek(), self.toks.get(self.pos), self.ends.get(self.pos)) {
                if &self.src[*start..end] == "9223372036854775808" {
                    self.pos += 1;
                    return Ok(Expr::Lit(Value::Int(i64::MIN)));
                }
            }
            return Ok(match self.unary()? {
                // (of the least integer a REAL, as SQLite computes it)
                Expr::Lit(Value::Int(v)) => Expr::Lit(v.checked_neg().map_or(Value::Float(-(v as f64)), Value::Int)),
                Expr::Lit(Value::Float(v)) => Expr::Lit(Value::Float(-v)),
                e => Expr::Neg(Box::new(e)),
            });
        }
        if self.take_punct("+") {
            // `+x` is x without the affinity of a column (as in SQLite, where it also keeps an
            // index from serving a condition); a column's collation stays
            return Ok(match self.unary()? {
                e @ Expr::Lit(_) => e,
                e => Expr::func(PLUS, vec![e]),
            });
        }
        if self.take_punct("~") {
            return Ok(Expr::func("bit_not", vec![self.unary()?]));
        }
        let mut e = self.primary()?;
        loop {
            if self.take_punct("::") {
                e = Expr::Cast(Box::new(e), self.ty()?);
            } else if self.take_kw("COLLATE") {
                // (what it names is known where the statement is bound: programs register theirs)
                e = Expr::Collate(Box::new(e), self.declared()?);
            } else {
                return Ok(e);
            }
        }
    }

    /// `(a, b, ...)`, or `()`.
    fn expr_list(&mut self) -> Result<Vec<Expr>> {
        self.expect_punct("(")?;
        let mut list = Vec::new();
        if self.take_punct(")") {
            return Ok(list);
        }
        loop {
            list.push(self.expr()?);
            if self.take_punct(")") {
                return Ok(list);
            }
            self.expect_punct(",")?;
        }
    }

    fn order_items(&mut self) -> Result<Vec<OrderItem>> {
        let mut out = Vec::new();
        loop {
            let expr = self.expr()?;
            let desc = if self.take_kw("DESC") {
                true
            } else {
                self.take_kw("ASC");
                false
            };
            let nulls_first = if self.take_kw("NULLS") {
                if self.take_kw("FIRST") {
                    Some(true)
                } else {
                    self.expect_kw("LAST")?;
                    Some(false)
                }
            } else {
                None
            };
            out.push(OrderItem { expr, desc, nulls_first });
            if !self.take_punct(",") {
                return Ok(out);
            }
        }
    }

    /// What follows a function's closing parenthesis: FILTER and OVER.
    fn after_call(&mut self, mut f: Expr) -> Result<Expr> {
        if self.is_kw("FILTER") && matches!(self.peek_at(1), Some(Tok::Punct("("))) {
            self.pos += 2;
            self.expect_kw("WHERE")?;
            let cond = self.expr()?;
            self.expect_punct(")")?;
            if let Expr::Func { filter, .. } = &mut f {
                *filter = Some(Box::new(cond));
            }
        }
        if self.is_kw("OVER") {
            if matches!(self.peek_at(1), Some(Tok::Punct("("))) {
                self.pos += 1;
                let spec = self.window_spec()?;
                return Ok(Expr::Window(Box::new(f), Box::new(spec)));
            }
            let named = matches!(self.peek_at(1), Some(Tok::Quoted(_))) || matches!(self.peek_at(1), Some(Tok::Ident(w)) if !RESERVED.contains(&w.to_ascii_lowercase().as_str()));
            if named {
                self.pos += 1;
                let base = Some(self.name()?);
                return Ok(Expr::Window(Box::new(f), Box::new(WindowSpec { base, ..WindowSpec::default() })));
            }
        }
        Ok(f)
    }

    /// `([name] [PARTITION BY ...] [ORDER BY ...] [ROWS | RANGE | GROUPS ...])`
    fn window_spec(&mut self) -> Result<WindowSpec> {
        self.expect_punct("(")?;
        let mut w = WindowSpec::default();
        if self.is_name() && !["PARTITION", "ROWS", "RANGE", "GROUPS"].iter().any(|k| self.is_kw(k)) {
            w.base = Some(self.name()?);
        }
        if self.take_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                w.partition.push(self.expr()?);
                if !self.take_punct(",") {
                    break;
                }
            }
        }
        if self.take_kw("ORDER") {
            self.expect_kw("BY")?;
            w.order = self.order_items()?;
        }
        let unit = if self.take_kw("ROWS") {
            Some(FrameUnit::Rows)
        } else if self.take_kw("RANGE") {
            Some(FrameUnit::Range)
        } else if self.take_kw("GROUPS") {
            Some(FrameUnit::Groups)
        } else {
            None
        };
        if let Some(unit) = unit {
            let at = self.at();
            let (start, end) = if self.take_kw("BETWEEN") {
                let start = self.edge(true)?;
                self.expect_kw("AND")?;
                (start, self.edge(false)?)
            } else {
                (self.edge(true)?, Edge::Current)
            };
            let backwards = match (&start, &end) {
                (Edge::Following(_), Edge::Current | Edge::Preceding(_)) | (Edge::Current, Edge::Preceding(_)) => true,
                _ => false,
            };
            if backwards {
                return Err(bad(at, "the frame ends before it starts"));
            }
            let exclude = if self.take_kw("EXCLUDE") {
                if self.take_kw("NO") {
                    self.expect_kw("OTHERS")?;
                    Exclude::Nothing
                } else if self.take_kw("CURRENT") {
                    self.expect_kw("ROW")?;
                    Exclude::Current
                } else if self.take_kw("GROUP") {
                    Exclude::Group
                } else {
                    self.expect_kw("TIES")?;
                    Exclude::Ties
                }
            } else {
                Exclude::Nothing
            };
            w.frame = Some(Frame { unit, start, end, exclude });
        }
        self.expect_punct(")")?;
        Ok(w)
    }

    fn edge(&mut self, start: bool) -> Result<Edge> {
        let at = self.at();
        if self.take_kw("UNBOUNDED") {
            return match (self.take_kw("PRECEDING"), start) {
                (true, true) => Ok(Edge::Unbounded),
                (false, false) if self.take_kw("FOLLOWING") => Ok(Edge::Unbounded),
                _ => Err(bad(at, "a frame starts at UNBOUNDED PRECEDING and ends at UNBOUNDED FOLLOWING")),
            };
        }
        if self.take_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(Edge::Current);
        }
        let e = self.cmp_expr()?;
        if self.take_kw("PRECEDING") {
            return Ok(Edge::Preceding(e));
        }
        self.expect_kw("FOLLOWING")?;
        Ok(Edge::Following(e))
    }

    fn primary(&mut self) -> Result<Expr> {
        let at = self.at();
        if self.subquery_ahead() {
            self.pos += 1;
            let q = self.query()?;
            self.expect_punct(")")?;
            return Ok(Expr::Scalar(Box::new(q)));
        }
        if self.is_punct("(") {
            let mut list = self.expr_list()?;
            return match list.len() {
                0 => Err(bad(at, "expected an expression")),
                1 => Ok(list.remove(0)),
                _ => Ok(Expr::Row(list)),
            };
        }
        if self.take_punct("[") {
            let mut v = Vec::new();
            if !self.take_punct("]") {
                loop {
                    v.push(self.number()? as f32);
                    if self.take_punct("]") {
                        break;
                    }
                    self.expect_punct(",")?;
                }
            }
            return Ok(Expr::Lit(Value::Vector(v)));
        }
        if self.take_kw("EXISTS") {
            if !self.subquery_ahead() {
                return Err(bad(self.at(), "EXISTS needs a subquery in parentheses"));
            }
            self.pos += 1;
            let q = self.query()?;
            self.expect_punct(")")?;
            return Ok(Expr::Exists(Box::new(q)));
        }
        if self.take_kw("CASE") {
            let operand = if self.is_kw("WHEN") { None } else { Some(Box::new(self.expr()?)) };
            let mut whens = Vec::new();
            while self.take_kw("WHEN") {
                let w = self.expr()?;
                self.expect_kw("THEN")?;
                whens.push((w, self.expr()?));
            }
            if whens.is_empty() {
                return Err(bad(self.at(), "CASE needs at least one WHEN"));
            }
            let otherwise = if self.take_kw("ELSE") { Some(Box::new(self.expr()?)) } else { None };
            self.expect_kw("END")?;
            return Ok(Expr::Case(operand, whens, otherwise));
        }
        if self.is_kw("RAISE") && matches!(self.peek_at(1), Some(Tok::Punct("("))) {
            self.pos += 2;
            let kind = self.fail_word()?;
            let message = if kind == OnFail::Ignore {
                None
            } else {
                self.expect_punct(",")?;
                Some(Box::new(self.expr()?))
            };
            self.expect_punct(")")?;
            return Ok(Expr::Raise(kind, message));
        }
        if self.take_kw("CAST") {
            self.expect_punct("(")?;
            let e = self.expr()?;
            self.expect_kw("AS")?;
            let ty = self.ty()?;
            self.expect_punct(")")?;
            return Ok(Expr::Cast(Box::new(e), ty));
        }
        if self.take_kw("TRUE") {
            return Ok(Expr::Lit(Value::Bool(true)));
        }
        if self.take_kw("FALSE") {
            return Ok(Expr::Lit(Value::Bool(false)));
        }
        if self.take_kw("NULL") {
            return Ok(Expr::Lit(Value::Null));
        }
        match self.peek().cloned() {
            Some(Tok::Int(v)) => {
                self.pos += 1;
                Ok(Expr::Lit(Value::Int(v)))
            }
            Some(Tok::Float(v)) => {
                self.pos += 1;
                Ok(Expr::Lit(Value::Float(v)))
            }
            Some(Tok::Str(s)) => {
                self.pos += 1;
                Ok(Expr::Lit(Value::Text(s)))
            }
            Some(Tok::Blob(b)) => {
                self.pos += 1;
                Ok(Expr::Lit(Value::Blob(b)))
            }
            Some(Tok::Param(n)) => {
                self.pos += 1;
                Ok(Expr::Param(n))
            }
            Some(Tok::Ident(word)) if matches!(self.peek_at(1), Some(Tok::Punct("("))) && (["replace", "like"].contains(&word.to_ascii_lowercase().as_str()) || !RESERVED.contains(&word.to_ascii_lowercase().as_str())) => {
                self.pos += 2;
                let name = word.to_ascii_lowercase();
                if self.take_punct("*") {
                    self.expect_punct(")")?;
                    return self.after_call(Expr::Func { name, args: Vec::new(), distinct: false, star: true, order: Vec::new(), filter: None });
                }
                let distinct = self.take_kw("DISTINCT");
                let (mut args, mut order) = (Vec::new(), Vec::new());
                if !self.take_punct(")") {
                    loop {
                        args.push(self.expr()?);
                        if self.take_kw("ORDER") {
                            self.expect_kw("BY")?;
                            order = self.order_items()?;
                            self.expect_punct(")")?;
                            break;
                        }
                        if self.take_punct(")") {
                            break;
                        }
                        self.expect_punct(",")?;
                    }
                }
                self.after_call(Expr::Func { name, args, distinct, star: false, order, filter: None })
            }
            Some(Tok::Ident(word)) if ["current_timestamp", "current_date", "current_time"].contains(&word.to_ascii_lowercase().as_str()) => {
                self.pos += 1;
                Ok(Expr::func(&word.to_ascii_lowercase(), Vec::new()))
            }
            Some(Tok::Ident(_)) | Some(Tok::Quoted(_)) => {
                let mut first = self.name()?;
                // schema.table.column: the schemas are main and temp
                if self.is_punct(".") && matches!(self.peek_at(2), Some(Tok::Punct("."))) && (first.eq_ignore_ascii_case("main") || first.eq_ignore_ascii_case("temp")) {
                    self.pos += 1;
                    first = self.name()?;
                }
                if self.is_punct(".") && !matches!(self.peek_at(1), Some(Tok::Punct("*"))) {
                    self.pos += 1;
                    let second = self.name()?;
                    return Ok(Expr::Col(Some(first), second));
                }
                Ok(Expr::Col(None, first))
            }
            _ => Err(bad(at, "expected an expression")),
        }
    }

    // ---- queries ----

    fn query(&mut self) -> Result<Query> {
        let with = self.with()?;
        let body = self.body()?;
        let mut q = Query { with, body, order: Vec::new(), limit: None, offset: None, approx: None };
        let (mut seen_order, mut seen_limit, mut seen_offset) = (false, false, false);
        loop {
            let at = self.at();
            if self.is_kw("ORDER") {
                if seen_order {
                    return Err(bad(at, "ORDER BY given twice"));
                }
                seen_order = true;
                self.pos += 1;
                self.expect_kw("BY")?;
                q.order = self.order_items()?;
            } else if self.is_kw("FETCH") {
                if seen_limit {
                    return Err(bad(at, "FETCH given twice"));
                }
                seen_limit = true;
                self.pos += 1;
                if self.take_kw("APPROX") {
                    q.approx = Some(0.95);
                    if self.take_punct("(") {
                        q.approx = Some(self.number()?);
                        self.expect_punct(")")?;
                    }
                }
                if !self.take_kw("FIRST") && !self.take_kw("NEXT") {
                    return Err(bad(self.at(), "expected FIRST"));
                }
                q.limit = Some(self.bit_expr()?);
                if !self.take_kw("ROWS") && !self.take_kw("ROW") {
                    return Err(bad(self.at(), "expected ROWS ONLY"));
                }
                self.expect_kw("ONLY")?;
            } else if self.is_kw("LIMIT") {
                if seen_limit {
                    return Err(bad(at, "FETCH given twice"));
                }
                seen_limit = true;
                self.pos += 1;
                q.limit = Some(self.bit_expr()?);
                // LIMIT offset, count
                if !seen_offset && self.take_punct(",") {
                    seen_offset = true;
                    q.offset = q.limit.replace(self.bit_expr()?);
                }
            } else if self.is_kw("OFFSET") {
                if seen_offset {
                    return Err(bad(at, "OFFSET given twice"));
                }
                seen_offset = true;
                self.pos += 1;
                q.offset = Some(self.bit_expr()?);
                if !self.take_kw("ROWS") {
                    self.take_kw("ROW");
                }
            } else {
                return Ok(q);
            }
        }
    }

    /// `WITH [RECURSIVE] name [(columns)] AS [NOT MATERIALIZED | MATERIALIZED] (query), ...`,
    /// or nothing.
    fn with(&mut self) -> Result<Vec<Cte>> {
        let mut with = Vec::new();
        if !self.take_kw("WITH") {
            return Ok(with);
        }
        let recursive = self.is_kw("RECURSIVE") && !self.kw_at(1, "AS") && !matches!(self.peek_at(1), Some(Tok::Punct(_)));
        if recursive {
            self.pos += 1;
        }
        loop {
            let name = self.declared()?;
            let columns = if self.is_punct("(") { Some(self.declared_list()?) } else { None };
            self.expect_kw("AS")?;
            if self.take_kw("NOT") {
                self.expect_kw("MATERIALIZED")?;
            } else {
                self.take_kw("MATERIALIZED");
            }
            self.expect_punct("(")?;
            let query = self.query()?;
            self.expect_punct(")")?;
            with.push(Cte { name, columns, query: Arc::new(query), recursive });
            if !self.take_punct(",") {
                return Ok(with);
            }
        }
    }

    fn body(&mut self) -> Result<Body> {
        let mut left = self.body_term()?;
        loop {
            let op = if self.take_kw("UNION") {
                SetOp::Union
            } else if self.take_kw("EXCEPT") {
                SetOp::Except
            } else if self.take_kw("INTERSECT") {
                SetOp::Intersect
            } else {
                return Ok(left);
            };
            let all = self.take_kw("ALL");
            if !all {
                self.take_kw("DISTINCT");
            }
            let right = self.body_term()?;
            left = Body::Set(op, all, Box::new(left), Box::new(right));
        }
    }

    fn body_term(&mut self) -> Result<Body> {
        if self.take_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect_punct("(")?;
                let mut row = Vec::new();
                loop {
                    row.push(self.expr()?);
                    if self.take_punct(")") {
                        break;
                    }
                    self.expect_punct(",")?;
                }
                if rows.first().is_some_and(|r: &Vec<Expr>| r.len() != row.len()) {
                    return Err(bad(self.at(), "every VALUES row needs the same number of values"));
                }
                rows.push(row);
                if !self.take_punct(",") {
                    return Ok(Body::Values(rows));
                }
            }
        }
        Ok(Body::Select(Box::new(self.select()?)))
    }

    fn items(&mut self) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        loop {
            if self.take_punct("*") {
                items.push(Item::Star(None));
            } else if self.is_name() && matches!(self.peek_at(1), Some(Tok::Punct("."))) && matches!(self.peek_at(2), Some(Tok::Punct("*"))) {
                let t = self.name()?;
                self.pos += 2;
                items.push(Item::Star(Some(t)));
            } else {
                let start = self.at();
                let e = self.expr()?;
                let text = self.src[start..self.at()].trim().to_string();
                // (an alias may also be written as a string)
                let alias = match self.peek() {
                    Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("AS") => {
                        self.pos += 1;
                        Some(if matches!(self.peek(), Some(Tok::Str(_))) { self.string()? } else { self.declared()? })
                    }
                    _ if self.is_name() => Some(self.declared()?),
                    _ => None,
                };
                let shown = alias.clone().unwrap_or(text);
                items.push(Item::Expr(e, alias, shown));
            }
            if !self.take_punct(",") {
                return Ok(items);
            }
        }
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_kw("SELECT")?;
        let distinct = self.take_kw("DISTINCT");
        if !distinct {
            self.take_kw("ALL");
        }
        let mut s = Select { distinct, items: self.items()?, ..Select::default() };
        if self.take_kw("FROM") {
            s.from = self.from_items()?;
        }
        let (mut seen_where, mut seen_group, mut seen_having, mut seen_as) = (false, false, false, false);
        loop {
            let at = self.at();
            if self.is_kw("WHERE") {
                if seen_where {
                    return Err(bad(at, "WHERE given twice"));
                }
                seen_where = true;
                self.pos += 1;
                s.filter = Some(self.expr()?);
            } else if self.is_kw("GROUP") {
                if seen_group {
                    return Err(bad(at, "GROUP BY given twice"));
                }
                seen_group = true;
                self.pos += 1;
                self.expect_kw("BY")?;
                loop {
                    s.group.push(self.expr()?);
                    if !self.take_punct(",") {
                        break;
                    }
                }
            } else if self.is_kw("HAVING") {
                if seen_having {
                    return Err(bad(at, "HAVING given twice"));
                }
                seen_having = true;
                self.pos += 1;
                s.having = Some(self.expr()?);
            } else if self.window_ahead() {
                if !s.windows.is_empty() {
                    return Err(bad(at, "WINDOW given twice"));
                }
                self.pos += 1;
                loop {
                    let name = self.name()?;
                    self.expect_kw("AS")?;
                    s.windows.push((name, self.window_spec()?));
                    if !self.take_punct(",") {
                        break;
                    }
                }
            } else if self.is_kw("AS") && self.kw_at(1, "PRINCIPAL") {
                if seen_as {
                    return Err(bad(at, "AS PRINCIPAL given twice"));
                }
                seen_as = true;
                self.pos += 2;
                s.principal = Some(self.string()?);
            } else {
                return Ok(s);
            }
        }
    }

    /// The items behind FROM, with the joins between them.
    fn from_items(&mut self) -> Result<Vec<From>> {
        let mut from = Vec::new();
        from.push(self.from_item(Join::Inner)?);
        loop {
            let at = self.at();
            if self.take_punct(",") {
                from.push(self.from_item(Join::Inner)?);
                continue;
            }
            let natural = self.take_kw("NATURAL");
            let mut cross = false;
            let join = if self.take_kw("INNER") {
                Join::Inner
            } else if self.take_kw("CROSS") {
                cross = true;
                Join::Inner
            } else if ["LEFT", "RIGHT", "FULL"].iter().any(|k| self.is_kw(k)) {
                let kind = if self.take_kw("LEFT") {
                    Join::Left
                } else if self.take_kw("RIGHT") {
                    Join::Right
                } else {
                    self.pos += 1;
                    Join::Full
                };
                self.take_kw("OUTER");
                kind
            } else if natural || self.is_kw("JOIN") {
                Join::Inner
            } else {
                return Ok(from);
            };
            self.expect_kw("JOIN")?;
            let mut item = self.from_item(join)?;
            item.natural = natural;
            if natural && (self.is_kw("ON") || self.is_kw("USING")) {
                return Err(bad(self.at(), "a NATURAL JOIN has no ON and no USING"));
            }
            if self.take_kw("ON") {
                item.on = Some(self.expr()?);
            } else if self.take_kw("USING") {
                item.using = self.name_list()?;
            } else if join != Join::Inner && !natural {
                return Err(bad(self.at(), "a LEFT, RIGHT or FULL JOIN needs ON or USING"));
            }
            if cross && join != Join::Inner {
                return Err(bad(at, "a CROSS JOIN is an inner join"));
            }
            from.push(item);
        }
    }

    /// `WINDOW name AS (`: a clause, not an alias called window.
    fn window_ahead(&self) -> bool {
        self.is_kw("WINDOW") && matches!(self.peek_at(1), Some(Tok::Ident(_) | Tok::Quoted(_))) && self.kw_at(2, "AS") && matches!(self.peek_at(3), Some(Tok::Punct("(")))
    }

    fn alias(&mut self) -> Result<Option<String>> {
        if self.is_kw("AS") && self.kw_at(1, "PRINCIPAL") && matches!(self.peek_at(2), Some(Tok::Str(_))) {
            return Ok(None);
        }
        if self.take_kw("AS") {
            return Ok(Some(self.declared()?));
        }
        if self.is_name() && !self.window_ahead() && !(self.is_kw("INDEXED") && self.kw_at(1, "BY")) {
            return Ok(Some(self.declared()?));
        }
        Ok(None)
    }

    /// A table's name as a reference: `[main.]name` or `temp.name`. (No two tables, views or
    /// triggers have one name, a temporary one and one of the file neither: the name says
    /// which it is.)
    fn table_name(&mut self) -> Result<String> {
        let (temp, name) = self.schema_name()?;
        Ok(match name.to_ascii_lowercase().as_str() {
            "sqlite_master" | "sqlite_schema" if temp == Some(true) => "sqlite_temp_master".to_string(),
            _ => name,
        })
    }

    /// A name with the schema it was written in: temp (true), main (false) or none.
    pub(super) fn schema_name(&mut self) -> Result<(Option<bool>, String)> {
        let at = self.at();
        let name = self.name()?;
        if !self.is_punct(".") {
            return Ok((None, name));
        }
        let temp = name.eq_ignore_ascii_case("temp");
        if !name.eq_ignore_ascii_case("main") && !temp {
            return Err(bad(at, format!("unknown schema {name}; the tables of the file are in main, the temporary ones in temp")));
        }
        self.pos += 1;
        Ok((Some(temp), self.name()?))
    }

    /// `INDEXED BY name` and `NOT INDEXED` after a table: accepted, the path is chosen here.
    fn index_hint(&mut self) -> Result<()> {
        if self.is_kw("INDEXED") && self.kw_at(1, "BY") {
            self.pos += 2;
            self.name()?;
        } else if self.is_kw("NOT") && self.kw_at(1, "INDEXED") {
            self.pos += 2;
        }
        Ok(())
    }

    fn from_item(&mut self, join: Join) -> Result<From> {
        let at = self.at();
        let item = |source, alias| From { source, alias, join, on: None, using: Vec::new(), natural: false };
        if self.subquery_ahead() {
            self.pos += 1;
            let q = self.query()?;
            self.expect_punct(")")?;
            let alias = self.alias()?;
            return Ok(item(Source::Query(Arc::new(q)), alias));
        }
        if self.is_kw("retrieve") && matches!(self.peek_at(1), Some(Tok::Punct("("))) {
            self.pos += 2;
            let mut args = Vec::new();
            // a retrieval index over a table, named first
            if matches!(self.peek_at(0), Some(Tok::Ident(_))) && !matches!(self.peek_at(1), Some(Tok::Punct("=>"))) {
                args.push(("index".to_string(), Expr::Lit(Value::Text(self.name()?))));
                if !self.is_punct(")") {
                    self.expect_punct(",")?;
                }
            }
            if !self.take_punct(")") {
                loop {
                    let at = self.at();
                    let name = match self.next() {
                        Some(Tok::Ident(s)) => s.to_ascii_lowercase(),
                        _ => return Err(bad(at, "expected a retrieve argument: mode, text, vector, fusion, window, model")),
                    };
                    self.expect_punct("=>")?;
                    let value = if name == "fusion" { Expr::Lit(Value::Text(self.fusion()?)) } else { self.expr()? };
                    args.push((name, value));
                    if self.take_punct(")") {
                        break;
                    }
                    self.expect_punct(",")?;
                }
            }
            let alias = self.alias()?;
            return Ok(item(Source::Retrieve(args, at), alias));
        }
        if let (Some(Tok::Ident(f)), Some(Tok::Punct("("))) = (self.peek().cloned(), self.peek_at(1)) {
            if !RESERVED.contains(&f.to_ascii_lowercase().as_str()) {
                self.pos += 1;
                let args = self.expr_list()?;
                let alias = self.alias()?;
                return Ok(item(Source::Func(f.to_ascii_lowercase(), args), alias));
            }
        }
        if !self.is_name() {
            return Err(bad(at, "expected a table name, a subquery or retrieve(...)"));
        }
        let name = self.table_name()?;
        let alias = self.alias()?;
        self.index_hint()?;
        Ok(item(Source::Table(name), alias))
    }

    fn fusion(&mut self) -> Result<String> {
        let at = self.at();
        match self.next() {
            Some(Tok::Str(s)) => Ok(s),
            Some(Tok::Ident(name)) => {
                let name = name.to_ascii_lowercase();
                if self.take_punct("(") {
                    let v = self.number()?;
                    self.expect_punct(")")?;
                    Ok(format!("{name}:{v}"))
                } else {
                    Ok(name)
                }
            }
            _ => Err(bad(at, "expected a fusion: rrf, rrf(k), linear, linear(weight), calibrated")),
        }
    }

}

impl Query {
    pub fn of(body: Body) -> Query {
        Query { with: Vec::new(), body, order: Vec::new(), limit: None, offset: None, approx: None }
    }
}

/// A comparison where either side may be a row `(a, b)`: rows are compared column by column,
/// from the left.
fn compare_rows(op: Op, left: Expr, right: Expr, at: usize) -> Result<Expr> {
    let bin = |op, a: &Expr, b: &Expr| Expr::Bin(op, Box::new(a.clone()), Box::new(b.clone()));
    let (l, r) = match (left, right) {
        (Expr::Row(l), Expr::Row(r)) if l.len() == r.len() => (l, r),
        (Expr::Row(l), Expr::Row(r)) => return Err(bad(at, format!("a row of {} values is compared with one of {}", l.len(), r.len()))),
        (Expr::Row(l), Expr::Scalar(q)) => {
            let n = l.len();
            (l, (0..n).map(|i| Expr::ScalarOf(q.clone(), i)).collect())
        }
        (Expr::Row(_), _) | (_, Expr::Row(_)) => return Err(bad(at, "a row (a, b) is compared with a row")),
        (l, r) => return Ok(Expr::Bin(op, Box::new(l), Box::new(r))),
    };
    let all = |a: Expr, b: Expr| Expr::Bin(Op::And, Box::new(a), Box::new(b));
    let equal = || l.iter().zip(&r).map(|(a, b)| bin(Op::Eq, a, b)).reduce(all).expect("a row has values");
    Ok(match op {
        Op::Eq => equal(),
        Op::Ne => Expr::Not(Box::new(equal())),
        _ => {
            // (a, b) < (x, y): a < x, or a = x and b < y. The first columns alone are also said
            // to be at most equal, which an index on them can use.
            let strict = match op {
                Op::Lt | Op::Le => Op::Lt,
                _ => Op::Gt,
            };
            let mut out = bin(op, l.last().expect("a row has values"), r.last().expect("a row has values"));
            for (a, b) in l.iter().zip(&r).rev().skip(1) {
                out = Expr::Bin(Op::Or, Box::new(bin(strict, a, b)), Box::new(all(bin(Op::Eq, a, b), out)));
            }
            all(bin(if strict == Op::Lt { Op::Le } else { Op::Ge }, &l[0], &r[0]), out)
        }
    })
}

/// The statements of a text, and the names of its parameters in order (empty when they are
/// written by number).
pub fn parse(src: &str) -> Result<(Vec<Stmt>, Vec<String>)> {
    let (toks, ends, names) = lex(src)?;
    let mut p = Parser { src, toks, ends, pos: 0 };
    let mut out = Vec::new();
    loop {
        while p.take_punct(";") {}
        if p.peek().is_none() {
            break;
        }
        out.push(p.statement()?);
        if p.peek().is_some() && !p.is_punct(";") {
            return Err(bad(p.at(), "expected ';' or the end of the input"));
        }
    }
    Ok((out, names))
}
