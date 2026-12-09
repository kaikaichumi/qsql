//! Lexer, syntax tree and parser of the SQL dialect (see the module doc of `sql`).

use crate::error::{Error, Result};
use crate::value::{Type, Value};

// ---- lexer ----

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    /// An unquoted word: a keyword or a name (names fold to lower case).
    Ident(String),
    /// A "quoted" name, kept as written.
    Quoted(String),
    Str(String),
    Int(i64),
    Float(f64),
    Param(usize),
    Punct(&'static str),
}

const PUNCTS: [&str; 23] = ["=>", "<=", ">=", "!=", "<>", "||", "::", "(", ")", ",", ";", "*", "[", "]", "=", "<", ">", ".", "+", "-", "/", "%", ":"];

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

fn lex(src: &str) -> Result<Vec<(usize, Tok)>> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // `?` parameters so far, and whether a `$n` was seen: a text uses one way or the other
    let (mut questions, mut numbered) = (0usize, false);
    while i < b.len() {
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
        if c == b'\'' || c == b'"' {
            let mut s = String::new();
            i += 1;
            loop {
                let Some(&ch) = b.get(i) else { return Err(bad(start, if c == b'"' { "unterminated quoted name" } else { "unterminated string" })) };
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
            if c == b'"' && s.is_empty() {
                return Err(bad(start, "an empty quoted name"));
            }
            out.push((start, if c == b'"' { Tok::Quoted(s) } else { Tok::Str(s) }));
            continue;
        }
        if c == b'?' {
            // the n-th `?` of the text is its n-th parameter (E13: what Python's and most
            // other drivers' users write)
            if numbered {
                return Err(bad(start, "write the parameters of one text as ? or as $1, $2, ..., not both"));
            }
            out.push((start, Tok::Param(questions)));
            questions += 1;
            i += 1;
            continue;
        }
        if c == b'$' {
            if questions > 0 {
                return Err(bad(start, "write the parameters of one text as ? or as $1, $2, ..., not both"));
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
        if c.is_ascii_digit() {
            let mut float = false;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < b.len() && b[i] == b'.' && b[i + 1].is_ascii_digit() {
                float = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    float = true;
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let text = &src[start..i];
            let as_float = || text.parse::<f64>().map_err(|_| bad(start, format!("bad number {text}")));
            if float {
                out.push((start, Tok::Float(as_float()?)));
            } else {
                match text.parse::<i64>() {
                    Ok(v) => out.push((start, Tok::Int(v))),
                    Err(_) => out.push((start, Tok::Float(as_float()?))),
                }
            }
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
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
    Ok(out)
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
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Lit(Value),
    Param(usize),
    /// `[table.]column`
    Col(Option<String>, String),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Bin(Op, Box<Expr>, Box<Expr>),
    /// `IS NULL` (false) or `IS NOT NULL` (true).
    IsNull(Box<Expr>, bool),
    /// The flag negates: `NOT IN`, `NOT LIKE`, ...
    InList(Box<Expr>, Vec<Expr>, bool),
    InQuery(Box<Expr>, Box<Query>, bool),
    Between(Box<Expr>, Box<Expr>, Box<Expr>, bool),
    Like { expr: Box<Expr>, pattern: Box<Expr>, negated: bool, fold: bool },
    Case(Option<Box<Expr>>, Vec<(Expr, Expr)>, Option<Box<Expr>>),
    Cast(Box<Expr>, Type),
    Func { name: String, args: Vec<Expr>, distinct: bool, star: bool },
    Exists(Box<Query>),
    Scalar(Box<Query>),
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
pub struct Query {
    pub with: Vec<(String, Query)>,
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
    /// The expression, its alias and its source text.
    Expr(Expr, Option<String>, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Inner,
    Left,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Table(String),
    Query(Box<Query>),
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
    pub at: usize,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<Item>,
    pub from: Vec<From>,
    pub filter: Option<Expr>,
    pub group: Vec<Expr>,
    pub having: Option<Expr>,
    /// `AS PRINCIPAL 'p'`: whose permissions a retrieval applies.
    pub principal: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: Type,
    pub not_null: bool,
    pub default: Option<Value>,
    pub primary: bool,
    pub unique: bool,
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

#[derive(Clone, Debug, PartialEq)]
pub enum OnConflict {
    /// `ON CONFLICT [(columns)] DO NOTHING` / `INSERT OR IGNORE`: the columns name the
    /// constraint (the primary key or a unique index) whose conflict is meant; none means any.
    Nothing(Option<Vec<String>>),
    /// `INSERT OR REPLACE`
    Replace,
    /// `ON CONFLICT [(columns)] DO UPDATE SET ... [WHERE ...]`
    Update(Option<Vec<String>>, Vec<(String, Expr)>, Option<Expr>),
}

/// What `ALTER RETRIEVAL INDEX` does.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterRetrieval {
    /// `REBUILD [(columns)] [clauses as in CREATE]`: a new generation with these settings;
    /// what is not given stays as it is in the generation that answers.
    Rebuild(RetrievalSpec),
    /// `SWITCH [FORCE]`: the new generation answers from now on.
    Switch { force: bool },
    /// `ROLLBACK`: the generation before answers again.
    Rollback,
    /// `DROP GENERATION n`.
    DropGeneration(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    Begin,
    Commit,
    Rollback,
    Checkpoint,
    Vacuum,
    Put { doc_id: String, version: i64, tenant: String, acl: Vec<String>, attrs: Vec<(String, Value)>, chunks: Vec<(u32, String, Expr)> },
    DeleteDoc(String),
    Grant(String, String),
    Revoke(String, String),
    Members(String, Vec<String>),
    /// The profile (None removes it) and the retrieval index it is for (None: the documents).
    FusionProfile(Option<String>, Option<String>),
    Query(Query),
    Explain(Query),
    WhyNot(String, Query),
    /// `WHY NOT ROW (key values) [CHUNK n] <select>`: a chunk of a table's row, by the row's key.
    WhyNotRow(Vec<Value>, u32, Query),
    Call(String, Vec<Value>),
    CreateTable { name: String, if_not_exists: bool, columns: Vec<ColumnSpec>, pk: Vec<String>, uniques: Vec<Vec<String>> },
    DropTable { name: String, if_exists: bool },
    CreateIndex { name: String, table: String, columns: Vec<String>, unique: bool, if_not_exists: bool },
    DropIndex { name: String, if_exists: bool },
    AddColumn { table: String, column: ColumnSpec },
    Insert { table: String, columns: Option<Vec<String>>, source: Query, on_conflict: Option<OnConflict>, returning: Vec<Item> },
    Update { table: String, alias: Option<String>, sets: Vec<(String, Expr)>, filter: Option<Expr>, returning: Vec<Item> },
    Delete { table: String, alias: Option<String>, filter: Option<Expr>, returning: Vec<Item> },
    CreateRetrieval(RetrievalSpec),
    DropRetrieval { name: String, if_exists: bool },
    /// `REFRESH RETRIEVAL INDEX name`: its failed chunks wait for an embedding again.
    RefreshRetrieval(String),
    /// `ALTER RETRIEVAL INDEX name ...` (E11): the index and what to do with its generations.
    AlterRetrieval(String, AlterRetrieval),
}

impl Stmt {
    /// Whether the statement writes or touches the write transaction.
    pub fn writes(&self) -> bool {
        !matches!(self, Stmt::Query(_) | Stmt::Explain(_) | Stmt::WhyNot(..) | Stmt::WhyNotRow(..) | Stmt::Call(..) | Stmt::Checkpoint | Stmt::Vacuum)
    }
}

/// Function-call statements: `SELECT name(args)` with nothing else.
pub const CALLS: [&str; 12] = ["status", "chunk_text", "fusion_profile", "scan", "acl_pairs", "analyzers", "analyze", "check", "tables", "retrieval_indexes", "embeddings", "embed_pending"];

/// Words that are never a bare name or alias.
const RESERVED: [&str; 62] = [
    "select", "from", "where", "group", "having", "order", "limit", "offset", "fetch", "union", "intersect", "except", "join", "inner", "left", "right", "full", "cross", "outer", "on", "as", "and", "or", "not", "in",
    "is", "null", "like", "ilike", "between", "case", "when", "then", "else", "end", "exists", "distinct", "all", "values", "set", "insert", "update", "delete", "create", "drop", "alter", "table", "into", "true", "false",
    "using", "returning", "with", "by", "asc", "desc", "primary", "unique", "default", "cast", "natural", "for",
];

// ---- parser ----

struct Parser<'a> {
    src: &'a str,
    toks: Vec<(usize, Tok)>,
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
            Some(Tok::Ident(s)) if !RESERVED.contains(&s.to_ascii_lowercase().as_str()) => Ok(s.to_ascii_lowercase()),
            Some(Tok::Ident(s)) => Err(bad(at, format!("{s} is a reserved word; write it in double quotes to use it as a name"))),
            _ => Err(bad(at, "expected a name")),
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

    fn ty(&mut self) -> Result<Type> {
        let at = self.at();
        let word = match self.next() {
            Some(Tok::Ident(s)) => s.to_ascii_lowercase(),
            _ => return Err(bad(at, "expected a type")),
        };
        let ty = match word.as_str() {
            "integer" | "int" | "bigint" | "smallint" => Type::Int,
            "real" | "float" => Type::Real,
            "double" => {
                self.take_kw("PRECISION");
                Type::Real
            }
            "text" | "varchar" | "char" | "string" => {
                if self.take_punct("(") {
                    self.int()?;
                    self.expect_punct(")")?;
                }
                Type::Text
            }
            "boolean" | "bool" => Type::Bool,
            "blob" | "bytea" => Type::Blob,
            "json" | "jsonb" => Type::Json,
            "vector" => {
                self.expect_punct("(")?;
                let n = self.int()?;
                self.expect_punct(")")?;
                if !(1..=65_536).contains(&n) {
                    return Err(bad(at, "a vector has 1 to 65536 dimensions"));
                }
                Type::Vector(n as u32)
            }
            _ => return Err(bad(at, format!("unknown type {word}; types: INTEGER, REAL, TEXT, BOOLEAN, BLOB, JSON, VECTOR(n)"))),
        };
        Ok(ty)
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
        if self.is_kw("NOT") && !self.kw_at(1, "IN") && !self.kw_at(1, "LIKE") && !self.kw_at(1, "ILIKE") && !self.kw_at(1, "BETWEEN") {
            self.pos += 1;
            return Ok(Expr::Not(Box::new(self.not_expr()?)));
        }
        self.cmp_expr()
    }

    fn subquery_ahead(&self) -> bool {
        self.is_punct("(") && (self.kw_at(1, "SELECT") || self.kw_at(1, "WITH") || self.kw_at(1, "VALUES"))
    }

    fn cmp_expr(&mut self) -> Result<Expr> {
        let mut left = self.concat_expr()?;
        loop {
            let at = self.at();
            let op = match self.peek() {
                Some(Tok::Punct("=")) => Some(Op::Eq),
                Some(Tok::Punct("!=")) | Some(Tok::Punct("<>")) => Some(Op::Ne),
                Some(Tok::Punct("<")) => Some(Op::Lt),
                Some(Tok::Punct("<=")) => Some(Op::Le),
                Some(Tok::Punct(">")) => Some(Op::Gt),
                Some(Tok::Punct(">=")) => Some(Op::Ge),
                _ => None,
            };
            if let Some(op) = op {
                self.pos += 1;
                let right = self.concat_expr()?;
                left = Expr::Bin(op, Box::new(left), Box::new(right));
                continue;
            }
            if self.take_kw("IS") {
                let negated = self.take_kw("NOT");
                self.expect_kw("NULL")?;
                left = Expr::IsNull(Box::new(left), negated);
                continue;
            }
            let negated = self.is_kw("NOT");
            if negated {
                self.pos += 1;
            }
            if self.take_kw("IN") {
                if self.subquery_ahead() {
                    self.pos += 1;
                    let q = self.query()?;
                    self.expect_punct(")")?;
                    left = Expr::InQuery(Box::new(left), Box::new(q), negated);
                } else {
                    self.expect_punct("(")?;
                    let mut list = Vec::new();
                    if !self.take_punct(")") {
                        loop {
                            list.push(self.expr()?);
                            if self.take_punct(")") {
                                break;
                            }
                            self.expect_punct(",")?;
                        }
                    }
                    left = Expr::InList(Box::new(left), list, negated);
                }
                continue;
            }
            if self.take_kw("BETWEEN") {
                let lo = self.concat_expr()?;
                self.expect_kw("AND")?;
                let hi = self.concat_expr()?;
                left = Expr::Between(Box::new(left), Box::new(lo), Box::new(hi), negated);
                continue;
            }
            let fold = self.is_kw("ILIKE");
            if self.take_kw("LIKE") || self.take_kw("ILIKE") {
                let pattern = self.concat_expr()?;
                left = Expr::Like { expr: Box::new(left), pattern: Box::new(pattern), negated, fold };
                continue;
            }
            if negated {
                return Err(bad(at, "expected IN, LIKE or BETWEEN after NOT"));
            }
            return Ok(left);
        }
    }

    fn concat_expr(&mut self) -> Result<Expr> {
        let mut left = self.add_expr()?;
        while self.take_punct("||") {
            let right = self.add_expr()?;
            left = Expr::Bin(Op::Concat, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn add_expr(&mut self) -> Result<Expr> {
        let mut left = self.mul_expr()?;
        loop {
            let op = if self.take_punct("+") {
                Op::Add
            } else if self.take_punct("-") {
                Op::Sub
            } else {
                return Ok(left);
            };
            let right = self.mul_expr()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn mul_expr(&mut self) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            let op = if self.take_punct("*") {
                Op::Mul
            } else if self.take_punct("/") {
                Op::Div
            } else if self.take_punct("%") {
                Op::Mod
            } else {
                return Ok(left);
            };
            let right = self.unary()?;
            left = Expr::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.take_punct("-") {
            return Ok(match self.unary()? {
                Expr::Lit(Value::Int(v)) => Expr::Lit(Value::Int(v.wrapping_neg())),
                Expr::Lit(Value::Float(v)) => Expr::Lit(Value::Float(-v)),
                e => Expr::Neg(Box::new(e)),
            });
        }
        if self.take_punct("+") {
            return self.unary();
        }
        let mut e = self.primary()?;
        while self.take_punct("::") {
            e = Expr::Cast(Box::new(e), self.ty()?);
        }
        Ok(e)
    }

    fn primary(&mut self) -> Result<Expr> {
        let at = self.at();
        if self.subquery_ahead() {
            self.pos += 1;
            let q = self.query()?;
            self.expect_punct(")")?;
            return Ok(Expr::Scalar(Box::new(q)));
        }
        if self.take_punct("(") {
            let e = self.expr()?;
            self.expect_punct(")")?;
            return Ok(e);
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
            Some(Tok::Param(n)) => {
                self.pos += 1;
                Ok(Expr::Param(n))
            }
            Some(Tok::Ident(word)) if matches!(self.peek_at(1), Some(Tok::Punct("("))) && !RESERVED.contains(&word.to_ascii_lowercase().as_str()) => {
                self.pos += 2;
                let name = word.to_ascii_lowercase();
                if self.take_punct("*") {
                    self.expect_punct(")")?;
                    return Ok(Expr::Func { name, args: Vec::new(), distinct: false, star: true });
                }
                let distinct = self.take_kw("DISTINCT");
                let mut args = Vec::new();
                if !self.take_punct(")") {
                    loop {
                        args.push(self.expr()?);
                        if self.take_punct(")") {
                            break;
                        }
                        self.expect_punct(",")?;
                    }
                }
                Ok(Expr::Func { name, args, distinct, star: false })
            }
            Some(Tok::Ident(_)) | Some(Tok::Quoted(_)) => {
                let first = self.name()?;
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
        let mut with = Vec::new();
        if self.take_kw("WITH") {
            if self.is_kw("RECURSIVE") {
                return Err(bad(self.at(), "recursive queries are not supported"));
            }
            loop {
                let name = self.name()?;
                self.expect_kw("AS")?;
                self.expect_punct("(")?;
                let q = self.query()?;
                self.expect_punct(")")?;
                with.push((name, q));
                if !self.take_punct(",") {
                    break;
                }
            }
        }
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
                    q.order.push(OrderItem { expr, desc, nulls_first });
                    if !self.take_punct(",") {
                        break;
                    }
                }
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
                q.limit = Some(self.concat_expr()?);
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
                q.limit = Some(self.concat_expr()?);
            } else if self.is_kw("OFFSET") {
                if seen_offset {
                    return Err(bad(at, "OFFSET given twice"));
                }
                seen_offset = true;
                self.pos += 1;
                q.offset = Some(self.concat_expr()?);
                if !self.take_kw("ROWS") {
                    self.take_kw("ROW");
                }
            } else {
                return Ok(q);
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
                let alias = if self.take_kw("AS") {
                    Some(self.name()?)
                } else if self.is_name() {
                    Some(self.name()?)
                } else {
                    None
                };
                items.push(Item::Expr(e, alias, text));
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
            s.from.push(self.from_item(Join::Inner)?);
            loop {
                let at = self.at();
                if self.take_punct(",") {
                    s.from.push(self.from_item(Join::Inner)?);
                    continue;
                }
                let join = if self.take_kw("JOIN") {
                    Join::Inner
                } else if self.is_kw("INNER") {
                    self.pos += 1;
                    self.expect_kw("JOIN")?;
                    Join::Inner
                } else if self.is_kw("LEFT") {
                    self.pos += 1;
                    self.take_kw("OUTER");
                    self.expect_kw("JOIN")?;
                    Join::Left
                } else if self.is_kw("CROSS") {
                    self.pos += 1;
                    self.expect_kw("JOIN")?;
                    s.from.push(self.from_item(Join::Inner)?);
                    continue;
                } else if self.is_kw("RIGHT") || self.is_kw("FULL") || self.is_kw("NATURAL") {
                    return Err(bad(at, "RIGHT, FULL and NATURAL joins are not supported; write a LEFT JOIN or an inner join with ON"));
                } else {
                    break;
                };
                let mut item = self.from_item(join)?;
                if self.take_kw("ON") {
                    item.on = Some(self.expr()?);
                } else if self.is_kw("USING") {
                    return Err(bad(self.at(), "USING is not supported; write the join condition with ON"));
                } else if join == Join::Left {
                    return Err(bad(self.at(), "a LEFT JOIN needs ON"));
                }
                s.from.push(item);
            }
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

    fn alias(&mut self) -> Result<Option<String>> {
        if self.is_kw("AS") && self.kw_at(1, "PRINCIPAL") && matches!(self.peek_at(2), Some(Tok::Str(_))) {
            return Ok(None);
        }
        if self.take_kw("AS") {
            return Ok(Some(self.name()?));
        }
        if self.is_name() {
            return Ok(Some(self.name()?));
        }
        Ok(None)
    }

    fn from_item(&mut self, join: Join) -> Result<From> {
        let at = self.at();
        if self.subquery_ahead() {
            self.pos += 1;
            let q = self.query()?;
            self.expect_punct(")")?;
            let alias = self.alias()?;
            if alias.is_none() {
                return Err(bad(self.at(), "a subquery in FROM needs an alias"));
            }
            return Ok(From { source: Source::Query(Box::new(q)), alias, join, on: None, at });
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
            return Ok(From { source: Source::Retrieve(args, at), alias: self.alias()?, join, on: None, at });
        }
        let name = self.name().map_err(|_| bad(at, "expected a table name, a subquery or retrieve(...)"))?;
        Ok(From { source: Source::Table(name), alias: self.alias()?, join, on: None, at })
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

    // ---- statements ----

    fn column_spec(&mut self) -> Result<ColumnSpec> {
        let name = self.name()?;
        let ty = self.ty()?;
        let mut c = ColumnSpec { name, ty, not_null: false, default: None, primary: false, unique: false };
        loop {
            let at = self.at();
            if self.take_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                c.primary = true;
            } else if self.is_kw("NOT") && self.kw_at(1, "NULL") {
                self.pos += 2;
                c.not_null = true;
            } else if self.take_kw("NULL") {
            } else if self.take_kw("UNIQUE") {
                c.unique = true;
            } else if self.take_kw("DEFAULT") {
                c.default = Some(self.literal()?);
            } else if self.is_kw("REFERENCES") || self.is_kw("CHECK") || self.is_kw("AUTOINCREMENT") || self.is_kw("GENERATED") || self.is_kw("COLLATE") {
                return Err(bad(at, "REFERENCES, CHECK, AUTOINCREMENT, GENERATED and COLLATE are not supported (an INTEGER PRIMARY KEY numbers new rows by itself)"));
            } else {
                return Ok(c);
            }
        }
    }

    fn returning(&mut self) -> Result<Vec<Item>> {
        if self.take_kw("RETURNING") {
            self.items()
        } else {
            Ok(Vec::new())
        }
    }

    fn sets(&mut self) -> Result<Vec<(String, Expr)>> {
        let mut sets = Vec::new();
        loop {
            let c = self.name()?;
            self.expect_punct("=")?;
            sets.push((c, self.expr()?));
            if !self.take_punct(",") {
                return Ok(sets);
            }
        }
    }

    fn count(&mut self, what: &str) -> Result<u32> {
        let at = self.at();
        match self.next() {
            Some(Tok::Int(v)) if (0..=u32::MAX as i64).contains(&v) => Ok(v as u32),
            _ => Err(bad(at, format!("expected {what} (a whole number)"))),
        }
    }

    /// After `CREATE RETRIEVAL INDEX`.
    fn create_retrieval(&mut self) -> Result<Stmt> {
        let mut r = RetrievalSpec { if_not_exists: self.if_not_exists()?, ..RetrievalSpec::default() };
        r.name = self.name()?;
        self.expect_kw("ON")?;
        r.table = self.name()?;
        r.columns = self.name_list()?;
        self.retrieval_clauses(&mut r)?;
        Ok(Stmt::CreateRetrieval(r))
    }

    /// The clauses after the columns of a retrieval index, in any order.
    fn retrieval_clauses(&mut self, r: &mut RetrievalSpec) -> Result<()> {
        loop {
            let at = self.at();
            let twice = |given: bool, what: &str| if given { Err(bad(at, format!("{what} given twice"))) } else { Ok(()) };
            if self.take_kw("CHUNK") {
                twice(r.chunk.is_some(), "CHUNK")?;
                if self.take_kw("WHOLE") {
                    // the text as one chunk (the default; said to undo an earlier CHUNK size)
                    r.chunk = Some((0, 0));
                    continue;
                }
                let size = self.count("the chunk size in characters")?;
                let overlap = if self.take_kw("OVERLAP") { self.count("the overlap in characters")? } else { 0 };
                if size == 0 || overlap * 2 > size {
                    return Err(bad(at, "CHUNK needs a positive size and an overlap of at most half of it"));
                }
                r.chunk = Some((size, overlap));
            } else if self.take_kw("VECTOR") {
                twice(r.vector.is_some() || r.embed, "the source of the vectors")?;
                r.vector = Some(self.name()?);
                if self.take_kw("MODEL") {
                    r.model = Some(self.string()?);
                }
            } else if self.take_kw("EMBED") {
                twice(r.vector.is_some() || r.embed, "the source of the vectors")?;
                self.expect_kw("WITH")?;
                r.embed = true;
                r.model = Some(self.string()?);
                loop {
                    if self.take_kw("DIMENSION") {
                        r.dimension = Some(self.count("the dimension")?);
                    } else if self.take_kw("ASYNC") {
                        r.asynchronous = true;
                    } else {
                        break;
                    }
                }
            } else if self.take_kw("FILTER") {
                twice(!r.filters.is_empty(), "FILTER")?;
                r.filters = self.name_list()?;
            } else if self.take_kw("TENANT") {
                twice(r.tenant.is_some(), "TENANT")?;
                r.tenant = Some(self.name()?);
            } else if self.take_kw("ACL") {
                twice(r.acl.is_some(), "ACL")?;
                r.acl = Some(self.name()?);
            } else if self.take_kw("ANALYZER") {
                twice(r.analyzer.is_some(), "ANALYZER")?;
                r.analyzer = Some(self.string()?);
            } else {
                return Ok(());
            }
        }
    }

    fn statement(&mut self) -> Result<Stmt> {
        let at = self.at();
        if self.take_kw("BEGIN") {
            self.take_kw("TRANSACTION");
            return Ok(Stmt::Begin);
        }
        if self.take_kw("COMMIT") {
            return Ok(Stmt::Commit);
        }
        if self.take_kw("ROLLBACK") {
            return Ok(Stmt::Rollback);
        }
        if self.take_kw("CHECKPOINT") {
            return Ok(Stmt::Checkpoint);
        }
        if self.take_kw("VACUUM") {
            return Ok(Stmt::Vacuum);
        }
        if self.take_kw("PUT") {
            return self.put_document(at);
        }
        if self.take_kw("DELETE") {
            if self.take_kw("DOCUMENT") {
                return Ok(Stmt::DeleteDoc(self.string()?));
            }
            self.expect_kw("FROM")?;
            let table = self.name()?;
            let alias = self.alias()?;
            let filter = if self.take_kw("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Stmt::Delete { table, alias, filter, returning: self.returning()? });
        }
        if self.take_kw("GRANT") || self.is_kw("REVOKE") {
            let grant = !self.take_kw("REVOKE");
            let group = self.string()?;
            self.expect_kw("ON")?;
            self.expect_kw("DOCUMENT")?;
            let doc = self.string()?;
            return Ok(if grant { Stmt::Grant(doc, group) } else { Stmt::Revoke(doc, group) });
        }
        if self.take_kw("SET") {
            if self.take_kw("MEMBERSHIP") {
                let principal = self.string()?;
                self.expect_kw("GROUPS")?;
                return Ok(Stmt::Members(principal, self.string_list()?));
            }
            if self.take_kw("FUSION") {
                self.expect_kw("PROFILE")?;
                let profile = if self.take_kw("NONE") { None } else { Some(self.string()?) };
                let index = if self.take_kw("ON") { Some(self.name()?) } else { None };
                return Ok(Stmt::FusionProfile(profile, index));
            }
            return Err(bad(self.at(), "SET MEMBERSHIP or SET FUSION PROFILE"));
        }
        if self.take_kw("EXPLAIN") {
            return Ok(Stmt::Explain(self.query()?));
        }
        if self.take_kw("WHY") {
            self.expect_kw("NOT")?;
            if self.take_kw("ROW") {
                self.expect_punct("(")?;
                let mut key = Vec::new();
                loop {
                    key.push(self.literal()?);
                    if self.take_punct(")") {
                        break;
                    }
                    self.expect_punct(",")?;
                }
                let ordinal = if self.take_kw("CHUNK") { self.count("the chunk's ordinal")? } else { 0 };
                return Ok(Stmt::WhyNotRow(key, ordinal, self.query()?));
            }
            let chunk = self.string()?;
            return Ok(Stmt::WhyNot(chunk, self.query()?));
        }
        if self.take_kw("REFRESH") {
            self.expect_kw("RETRIEVAL")?;
            self.expect_kw("INDEX")?;
            return Ok(Stmt::RefreshRetrieval(self.name()?));
        }
        if self.is_kw("CREATE") && self.kw_at(1, "RETRIEVAL") {
            self.pos += 2;
            self.expect_kw("INDEX")?;
            return self.create_retrieval();
        }
        if self.take_kw("CREATE") {
            let unique = self.take_kw("UNIQUE");
            if self.take_kw("INDEX") {
                let if_not_exists = self.if_not_exists()?;
                let name = self.name()?;
                self.expect_kw("ON")?;
                let table = self.name()?;
                let columns = self.name_list()?;
                return Ok(Stmt::CreateIndex { name, table, columns, unique, if_not_exists });
            }
            if unique {
                return Err(bad(self.at(), "expected INDEX"));
            }
            self.expect_kw("TABLE")?;
            let if_not_exists = self.if_not_exists()?;
            let name = self.name()?;
            self.expect_punct("(")?;
            let (mut columns, mut pk, mut uniques) = (Vec::new(), Vec::new(), Vec::new());
            loop {
                let at = self.at();
                if self.is_kw("PRIMARY") {
                    self.pos += 1;
                    self.expect_kw("KEY")?;
                    if !pk.is_empty() {
                        return Err(bad(at, "PRIMARY KEY given twice"));
                    }
                    pk = self.name_list()?;
                } else if self.is_kw("UNIQUE") {
                    self.pos += 1;
                    uniques.push(self.name_list()?);
                } else if self.is_kw("FOREIGN") || self.is_kw("CHECK") || self.is_kw("CONSTRAINT") {
                    return Err(bad(at, "FOREIGN KEY, CHECK and named constraints are not supported"));
                } else {
                    columns.push(self.column_spec()?);
                }
                if self.take_punct(")") {
                    break;
                }
                self.expect_punct(",")?;
            }
            return Ok(Stmt::CreateTable { name, if_not_exists, columns, pk, uniques });
        }
        if self.is_kw("DROP") && self.kw_at(1, "RETRIEVAL") {
            self.pos += 2;
            self.expect_kw("INDEX")?;
            let if_exists = if self.take_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            return Ok(Stmt::DropRetrieval { name: self.name()?, if_exists });
        }
        if self.take_kw("DROP") {
            let index = self.take_kw("INDEX");
            if !index {
                self.expect_kw("TABLE")?;
            }
            let if_exists = if self.take_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.name()?;
            return Ok(if index { Stmt::DropIndex { name, if_exists } } else { Stmt::DropTable { name, if_exists } });
        }
        if self.is_kw("ALTER") && self.kw_at(1, "RETRIEVAL") {
            self.pos += 2;
            self.expect_kw("INDEX")?;
            let name = self.name()?;
            let at = self.at();
            let action = if self.take_kw("REBUILD") {
                let mut r = RetrievalSpec { name: name.clone(), ..RetrievalSpec::default() };
                if self.is_punct("(") {
                    r.columns = self.name_list()?;
                }
                self.retrieval_clauses(&mut r)?;
                AlterRetrieval::Rebuild(r)
            } else if self.take_kw("SWITCH") {
                AlterRetrieval::Switch { force: self.take_kw("FORCE") }
            } else if self.take_kw("ROLLBACK") {
                AlterRetrieval::Rollback
            } else if self.take_kw("DROP") {
                self.expect_kw("GENERATION")?;
                AlterRetrieval::DropGeneration(self.count("the generation's number")?)
            } else {
                return Err(bad(at, "ALTER RETRIEVAL INDEX supports REBUILD ..., SWITCH [FORCE], ROLLBACK and DROP GENERATION n"));
            };
            return Ok(Stmt::AlterRetrieval(name, action));
        }
        if self.take_kw("ALTER") {
            self.expect_kw("TABLE")?;
            let table = self.name()?;
            if !self.take_kw("ADD") {
                return Err(bad(self.at(), "ALTER TABLE supports ADD COLUMN"));
            }
            self.take_kw("COLUMN");
            let column = self.column_spec()?;
            return Ok(Stmt::AddColumn { table, column });
        }
        if self.take_kw("INSERT") {
            let mut on_conflict = None;
            if self.take_kw("OR") {
                on_conflict = Some(if self.take_kw("REPLACE") {
                    OnConflict::Replace
                } else if self.take_kw("IGNORE") {
                    OnConflict::Nothing(None)
                } else {
                    return Err(bad(self.at(), "INSERT OR REPLACE or INSERT OR IGNORE"));
                });
            }
            self.expect_kw("INTO")?;
            let table = self.name()?;
            let columns = if self.is_punct("(") && !self.subquery_ahead() { Some(self.name_list()?) } else { None };
            let source = if self.take_kw("DEFAULT") {
                self.expect_kw("VALUES")?;
                Query { with: Vec::new(), body: Body::Values(vec![Vec::new()]), order: Vec::new(), limit: None, offset: None, approx: None }
            } else {
                self.query()?
            };
            if self.take_kw("ON") {
                self.expect_kw("CONFLICT")?;
                let target = if self.is_punct("(") { Some(self.name_list()?) } else { None };
                self.expect_kw("DO")?;
                on_conflict = Some(if self.take_kw("NOTHING") {
                    OnConflict::Nothing(target)
                } else {
                    self.expect_kw("UPDATE")?;
                    self.expect_kw("SET")?;
                    let sets = self.sets()?;
                    let filter = if self.take_kw("WHERE") { Some(self.expr()?) } else { None };
                    OnConflict::Update(target, sets, filter)
                });
            }
            return Ok(Stmt::Insert { table, columns, source, on_conflict, returning: self.returning()? });
        }
        if self.take_kw("UPDATE") {
            let table = self.name()?;
            let alias = if self.is_kw("SET") { None } else { self.alias()? };
            self.expect_kw("SET")?;
            let sets = self.sets()?;
            let filter = if self.take_kw("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Stmt::Update { table, alias, sets, filter, returning: self.returning()? });
        }
        if self.is_kw("SELECT") || self.is_kw("WITH") || self.is_kw("VALUES") {
            // a function-call statement: SELECT name(literals) and nothing else
            if let (Some(Tok::Ident(name)), Some(Tok::Punct("("))) = (self.peek_at(1), self.peek_at(2)) {
                let name = name.to_ascii_lowercase();
                if self.is_kw("SELECT") && CALLS.contains(&name.as_str()) {
                    let save = self.pos;
                    self.pos += 3;
                    let mut args = Vec::new();
                    let mut ok = true;
                    if !self.take_punct(")") {
                        loop {
                            match self.literal() {
                                Ok(v) => args.push(v),
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                            if self.take_punct(")") {
                                break;
                            }
                            if !self.take_punct(",") {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok && (self.peek().is_none() || self.is_punct(";")) {
                        return Ok(Stmt::Call(name, args));
                    }
                    self.pos = save;
                }
            }
            return Ok(Stmt::Query(self.query()?));
        }
        Err(bad(
            at,
            "expected a statement (SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, EXPLAIN, WHY NOT, PUT DOCUMENT, DELETE DOCUMENT, GRANT, REVOKE, SET, BEGIN, COMMIT, ROLLBACK, CHECKPOINT, VACUUM)",
        ))
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.take_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn put_document(&mut self, at: usize) -> Result<Stmt> {
        self.expect_kw("DOCUMENT")?;
        let doc_id = self.string()?;
        self.expect_kw("VERSION")?;
        let version = self.int()?;
        self.expect_kw("TENANT")?;
        let tenant = self.string()?;
        let (mut acl, mut attrs, mut chunks) = (Vec::new(), Vec::new(), Vec::new());
        loop {
            if self.take_kw("ACL") {
                acl = self.string_list()?;
            } else if self.take_kw("ATTRS") {
                self.expect_punct("(")?;
                if !self.take_punct(")") {
                    loop {
                        let at = self.at();
                        let name = match self.next() {
                            Some(Tok::Ident(s)) => s,
                            Some(Tok::Quoted(s)) => s,
                            _ => return Err(bad(at, "expected an attribute name")),
                        };
                        self.expect_punct("=>")?;
                        attrs.push((name, self.literal()?));
                        if self.take_punct(")") {
                            break;
                        }
                        self.expect_punct(",")?;
                    }
                }
            } else if self.take_kw("CHUNKS") {
                self.expect_punct("(")?;
                if !self.take_punct(")") {
                    loop {
                        self.expect_punct("(")?;
                        let ordinal = self.int()?;
                        if ordinal < 0 {
                            return Err(bad(self.at(), "chunk ordinal must not be negative"));
                        }
                        self.expect_punct(",")?;
                        let text = self.string()?;
                        self.expect_punct(",")?;
                        let vat = self.at();
                        let vector = self.primary()?;
                        if !matches!(vector, Expr::Param(_) | Expr::Lit(Value::Vector(_))) {
                            return Err(bad(vat, "expected a vector: $n or [x, y, ...]"));
                        }
                        self.expect_punct(")")?;
                        chunks.push((ordinal as u32, text, vector));
                        if self.take_punct(")") {
                            break;
                        }
                        self.expect_punct(",")?;
                    }
                }
            } else {
                break;
            }
        }
        if chunks.is_empty() {
            return Err(bad(at, "PUT DOCUMENT needs CHUNKS"));
        }
        Ok(Stmt::Put { doc_id, version, tenant, acl, attrs, chunks })
    }
}

pub fn parse(src: &str) -> Result<Vec<Stmt>> {
    let toks = lex(src)?;
    let mut p = Parser { src, toks, pos: 0 };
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
    Ok(out)
}
