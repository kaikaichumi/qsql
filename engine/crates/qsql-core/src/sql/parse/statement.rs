//! The statements that are not queries: what they say, and how they are read.

use super::*;

/// What becomes of a statement whose row breaks a constraint: `INSERT OR ...`, `UPDATE OR ...`
/// and `... ON CONFLICT ...` behind a constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OnFail {
    /// The statement fails and changes nothing.
    Abort,
    /// The statement fails; the rows before this one stay changed.
    Fail,
    /// The transaction is taken back.
    Rollback,
    /// The row is left out.
    Ignore,
    /// The rows in the way are deleted.
    Replace,
}

/// `ON CONFLICT [(columns) [WHERE ...]] DO NOTHING | DO UPDATE SET ... [WHERE ...]`
#[derive(Clone, Debug, PartialEq)]
pub struct Upsert {
    /// The columns (or expressions) of the primary key or unique index that is meant; none
    /// means any.
    pub target: Option<Vec<Expr>>,
    /// The condition of the partial index that is meant.
    pub index_filter: Option<Expr>,
    /// None: nothing is done. Else what is set in the row in the way, and when.
    pub update: Option<(Sets, Option<Expr>)>,
}

pub type Sets = Vec<(String, Expr)>;

/// `DEFAULT value` or `DEFAULT (expression)`.
#[derive(Clone, Debug, PartialEq)]
pub struct DefaultSpec {
    pub text: String,
    /// A plain literal's value.
    pub value: Option<Value>,
}

/// What happens to the rows that refer to a row that goes or changes its key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Action {
    /// Nothing, and the statement fails if some are left without their row at its end.
    #[default]
    None,
    /// The statement fails at once.
    Restrict,
    SetNull,
    SetDefault,
    Cascade,
}

/// `REFERENCES table [(columns)] ...`
#[derive(Clone, Debug, PartialEq)]
pub struct ReferenceSpec {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub table: String,
    /// Empty: the table's primary key.
    pub parent: Vec<String>,
    pub on_delete: Action,
    pub on_update: Action,
    pub deferred: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: Type,
    /// The type as it is written; None for a column without one.
    pub declared: Option<String>,
    pub not_null: bool,
    pub null_fails: Option<OnFail>,
    pub default: Option<DefaultSpec>,
    pub nocase: bool,
    /// A collation other than BINARY and NOCASE it was declared with, refused when the
    /// statement runs (`user::refuse_declared`), where it is known whether a program has it.
    pub collation: Option<String>,
    /// `GENERATED ALWAYS AS (expression)`, and whether it is STORED.
    pub generated: Option<(String, bool)>,
}

/// `[CONSTRAINT name] CHECK (expression)`
#[derive(Clone, Debug, PartialEq)]
pub struct CheckSpec {
    pub name: Option<String>,
    pub text: String,
}

/// A key: the columns, and what is said of them.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct KeySpec {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub fails: Option<OnFail>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct TableSpec {
    pub name: String,
    pub if_not_exists: bool,
    pub temp: bool,
    pub columns: Vec<ColumnSpec>,
    pub pk: KeySpec,
    /// How many UNIQUEs stand before it.
    pub pk_after: usize,
    pub autoincrement: bool,
    pub uniques: Vec<KeySpec>,
    pub checks: Vec<CheckSpec>,
    pub references: Vec<ReferenceSpec>,
    pub strict: bool,
    pub without_rowid: bool,
    /// `CREATE TABLE name AS query`
    pub query: Option<Query>,
    pub sql: String,
}

/// One part of an index: a column or an expression.
#[derive(Clone, Debug, PartialEq)]
pub struct PartSpec {
    pub expr: Expr,
    pub text: String,
    pub desc: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexSpec {
    pub name: String,
    pub table: String,
    pub parts: Vec<PartSpec>,
    pub filter: Option<String>,
    pub unique: bool,
    pub if_not_exists: bool,
    pub sql: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewSpec {
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub query: Arc<Query>,
    pub if_not_exists: bool,
    pub temp: bool,
    pub sql: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    Before,
    After,
    Instead,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Insert,
    Delete,
    /// Of these columns; none means any.
    Update(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct TriggerSpec {
    pub name: String,
    pub table: String,
    pub timing: Timing,
    pub event: Event,
    pub when: Option<Expr>,
    pub body: Vec<Stmt>,
    pub if_not_exists: bool,
    pub temp: bool,
    /// An INSERT, UPDATE or DELETE of the body names its table with a schema, which only a
    /// trigger of the temporary schema may (SQLite since 3.53; before, none might).
    pub qualified: bool,
    pub sql: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterTable {
    /// The column, what it says of the table, and how it was written.
    Add(Box<ColumnSpec>, Vec<CheckSpec>, Vec<ReferenceSpec>, String),
    RenameTo(String),
    /// From, to, and whether the new name was written in quotes.
    RenameColumn(String, String, bool),
    Drop(String),
}

/// What a `DROP` takes away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Table,
    Index,
    View,
    Trigger,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Insert {
    pub with: Vec<Cte>,
    pub or: Option<OnFail>,
    pub table: String,
    pub alias: Option<String>,
    pub columns: Option<Vec<String>>,
    /// None: `DEFAULT VALUES`.
    pub source: Option<Query>,
    pub upserts: Vec<Upsert>,
    pub returning: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub with: Vec<Cte>,
    pub or: Option<OnFail>,
    pub table: String,
    pub alias: Option<String>,
    pub sets: Sets,
    /// `FROM ...`: what is joined to the table.
    pub from: Vec<From>,
    pub filter: Option<Expr>,
    pub returning: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Delete {
    pub with: Vec<Cte>,
    pub table: String,
    pub alias: Option<String>,
    pub filter: Option<Expr>,
    pub returning: Vec<Item>,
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
    Savepoint(String),
    Release(String),
    RollbackTo(String),
    Checkpoint,
    Vacuum,
    /// `ANALYZE` and `REINDEX`: there is nothing to do, the engine keeps what they make.
    Nothing,
    Pragma(String, Option<Value>),
    Put { doc_id: String, version: i64, tenant: String, acl: Vec<String>, attrs: Vec<(String, Value)>, chunks: Vec<(u32, String, Expr)> },
    DeleteDoc(String),
    Grant(String, String),
    Revoke(String, String),
    Members(String, Vec<String>),
    /// The profile (None removes it) and the retrieval index it is for (None: the documents).
    FusionProfile(Option<String>, Option<String>),
    Query(Query),
    Explain(Query),
    /// `EXPLAIN` of a statement that writes, which is not run.
    ExplainWrite(Box<Stmt>),
    WhyNot(String, Query),
    /// `WHY NOT ROW (key values) [CHUNK n] <select>`: a chunk of a table's row, by the row's key.
    WhyNotRow(Vec<Value>, u32, Query),
    Call(String, Vec<Value>),
    CreateTable(Box<TableSpec>),
    CreateIndex(Box<IndexSpec>),
    CreateView(Box<ViewSpec>),
    CreateTrigger(Box<TriggerSpec>),
    /// `temp`: the schema it was written in, temp (true) or main (false).
    Drop { kind: Kind, name: String, if_exists: bool, temp: Option<bool> },
    AlterTable(String, AlterTable, Option<bool>),
    Insert(Box<Insert>),
    Update(Box<Update>),
    Delete(Box<Delete>),
    CreateRetrieval(RetrievalSpec),
    DropRetrieval { name: String, if_exists: bool },
    /// `REFRESH RETRIEVAL INDEX name`: its failed chunks wait for an embedding again.
    RefreshRetrieval(String),
    /// `ALTER RETRIEVAL INDEX name ...` (E11): the index and what to do with its generations.
    AlterRetrieval(String, AlterRetrieval),
}

/// The settings a PRAGMA changes in the file. Any other one only says something, or sets
/// something of the running program.
pub const STORED_SETTINGS: [&str; 2] = ["user_version", "application_id"];

impl Stmt {
    /// Whether the statement writes or touches the write transaction.
    pub fn writes(&self) -> bool {
        match self {
            Stmt::Pragma(name, value) => value.is_some() && STORED_SETTINGS.contains(&name.as_str()),
            Stmt::Query(_) | Stmt::Explain(_) | Stmt::ExplainWrite(_) | Stmt::WhyNot(..) | Stmt::WhyNotRow(..) | Stmt::Call(..) | Stmt::Checkpoint | Stmt::Vacuum | Stmt::Nothing => false,
            _ => true,
        }
    }
}

/// Words that end the name of a type in a column's declaration.
const AFTER_TYPE: [&str; 6] = ["constraint", "check", "collate", "references", "generated", "autoincrement"];

const STATEMENTS: &str = "expected a statement (SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, PRAGMA, EXPLAIN, WHY NOT, PUT DOCUMENT, DELETE DOCUMENT, GRANT, REVOKE, SET, BEGIN, COMMIT, ROLLBACK, SAVEPOINT, CHECKPOINT, VACUUM)";

impl Parser<'_> {
    /// The text of the tokens from `from` up to the next one.
    fn text_from(&self, from: usize) -> String {
        match (self.toks.get(from), self.pos.checked_sub(1).and_then(|p| self.ends.get(p))) {
            (Some((start, _)), Some(end)) if start < end => self.src[*start..*end].to_string(),
            _ => String::new(),
        }
    }

    /// `(expression)`, and its text without the parentheses.
    fn expr_text(&mut self) -> Result<(Expr, String)> {
        self.expect_punct("(")?;
        let from = self.pos;
        let e = self.expr()?;
        let text = self.text_from(from);
        self.expect_punct(")")?;
        Ok((e, text))
    }

    /// The type of a column or a CAST, and how it is written: words, and `(n)` or `(n, m)`.
    pub(super) fn type_name(&mut self) -> Result<(Type, String)> {
        let (at, from) = (self.at(), self.pos);
        let mut words: Vec<String> = Vec::new();
        loop {
            match self.peek() {
                Some(Tok::Ident(w)) => {
                    let w = w.to_ascii_lowercase();
                    if RESERVED.contains(&w.as_str()) || AFTER_TYPE.contains(&w.as_str()) {
                        break;
                    }
                    words.push(w);
                }
                Some(Tok::Quoted(w)) if words.is_empty() => words.push(w.to_ascii_lowercase()),
                _ => break,
            }
            self.pos += 1;
        }
        if words.is_empty() {
            return Err(bad(at, "expected a type"));
        }
        let mut sizes = Vec::new();
        if self.take_punct("(") {
            loop {
                sizes.push(self.number()?);
                if self.take_punct(")") {
                    break;
                }
                self.expect_punct(",")?;
            }
        }
        let name = words.join(" ");
        let has = |part: &str| name.contains(part);
        // the names Qsql and PostgreSQL have, then SQLite's rules for what a name contains
        let ty = match name.as_str() {
            "boolean" | "bool" => Type::Bool,
            "string" => Type::Text,
            "bytea" => Type::Blob,
            "json" | "jsonb" => Type::Json,
            "any" => Type::Any,
            "vector" => {
                let n = sizes.first().copied().unwrap_or(0.0);
                if sizes.len() != 1 || n.fract() != 0.0 || !(1.0..=65_536.0).contains(&n) {
                    return Err(bad(at, "VECTOR(n): a vector has 1 to 65536 dimensions"));
                }
                Type::Vector(n as u32)
            }
            _ if has("int") && !has("point") && !has("interval") => Type::Int,
            _ if has("char") || has("clob") || has("text") => Type::Text,
            _ if has("blob") => Type::Blob,
            _ if has("real") || has("floa") || has("doub") => Type::Real,
            _ if has("numeric") || has("decimal") || has("number") || has("money") || name == "dec" => Type::Numeric,
            _ => Type::Any,
        };
        Ok((ty, self.text_from(from)))
    }

    /// The type of a CAST. Another name is read as SQLite reads it, by what it contains, and
    /// is NUMERIC if that is nothing (DATE, ANY, or no name at all).
    pub(super) fn ty(&mut self) -> Result<Type> {
        if self.is_punct(")") {
            return Ok(Type::Numeric);
        }
        let (ty, name) = self.type_name()?;
        if ty != Type::Any {
            return Ok(ty);
        }
        let has = |part: &str| name.to_ascii_lowercase().contains(part);
        Ok(match () {
            _ if has("int") => Type::Int,
            _ if has("char") || has("clob") || has("text") => Type::Text,
            _ if has("blob") => Type::Blob,
            _ if has("real") || has("floa") || has("doub") => Type::Real,
            _ => Type::Numeric,
        })
    }

    /// `ON CONFLICT IGNORE` and its like behind a constraint.
    fn on_fail(&mut self) -> Result<Option<OnFail>> {
        if self.is_kw("ON") && self.kw_at(1, "CONFLICT") {
            self.pos += 2;
            return self.fail_word().map(Some);
        }
        Ok(None)
    }

    pub(super) fn fail_word(&mut self) -> Result<OnFail> {
        for (word, what) in [("ABORT", OnFail::Abort), ("FAIL", OnFail::Fail), ("ROLLBACK", OnFail::Rollback), ("IGNORE", OnFail::Ignore), ("REPLACE", OnFail::Replace)] {
            if self.take_kw(word) {
                return Ok(what);
            }
        }
        Err(bad(self.at(), "expected ABORT, FAIL, ROLLBACK, IGNORE or REPLACE"))
    }

    fn or_fail(&mut self) -> Result<Option<OnFail>> {
        if self.take_kw("OR") {
            return self.fail_word().map(Some);
        }
        Ok(None)
    }

    /// The collation's name behind COLLATE: whether the case of A to Z does not count, or the
    /// name of another one.
    fn collation_name(&mut self) -> Result<std::result::Result<bool, String>> {
        let name = self.declared()?;
        Ok(match name.to_ascii_lowercase().as_str() {
            "binary" => Ok(false),
            "nocase" => Ok(true),
            _ => Err(name),
        })
    }

    fn default_value(&mut self) -> Result<DefaultSpec> {
        let from = self.pos;
        if self.is_punct("(") {
            let (e, _) = self.expr_text()?;
            let value = if let Expr::Lit(v) = e { Some(v) } else { None };
            return Ok(DefaultSpec { text: self.text_from(from), value });
        }
        if let Some(Tok::Ident(w)) = self.peek() {
            if ["current_timestamp", "current_date", "current_time"].contains(&w.to_ascii_lowercase().as_str()) {
                self.pos += 1;
                return Ok(DefaultSpec { text: self.text_from(from), value: None });
            }
        }
        self.take_punct("+");
        let value = match self.peek().cloned() {
            Some(Tok::Blob(b)) => {
                self.pos += 1;
                Value::Blob(b)
            }
            // (a name is taken as a text, as SQLite takes it)
            Some(Tok::Ident(w)) if self.pos == from && !["true", "false", "null"].iter().any(|k| w.eq_ignore_ascii_case(k)) && !super::is_reserved(&w) && !AFTER_TYPE.contains(&w.to_ascii_lowercase().as_str()) => {
                self.pos += 1;
                Value::Text(w)
            }
            Some(Tok::Quoted(w)) if self.pos == from => {
                self.pos += 1;
                Value::Text(w)
            }
            _ => self.literal()?,
        };
        Ok(DefaultSpec { text: self.text_from(from), value: Some(value) })
    }

    /// After REFERENCES.
    fn references(&mut self, name: Option<String>, columns: Vec<String>) -> Result<ReferenceSpec> {
        let table = self.declared()?;
        let parent = if self.is_punct("(") { self.name_list()? } else { Vec::new() };
        let mut r = ReferenceSpec { name, columns, table, parent, on_delete: Action::None, on_update: Action::None, deferred: false };
        loop {
            if self.is_kw("ON") && (self.kw_at(1, "DELETE") || self.kw_at(1, "UPDATE")) {
                let delete = self.kw_at(1, "DELETE");
                self.pos += 2;
                let action = if self.take_kw("CASCADE") {
                    Action::Cascade
                } else if self.take_kw("RESTRICT") {
                    Action::Restrict
                } else if self.take_kw("NO") {
                    self.expect_kw("ACTION")?;
                    Action::None
                } else {
                    self.expect_kw("SET")?;
                    if self.take_kw("NULL") {
                        Action::SetNull
                    } else {
                        self.expect_kw("DEFAULT")?;
                        Action::SetDefault
                    }
                };
                *(if delete { &mut r.on_delete } else { &mut r.on_update }) = action;
            } else if self.take_kw("MATCH") {
                // (SQLite reads it and goes by MATCH SIMPLE, and so does this)
                self.pos += 1;
            } else if self.is_kw("DEFERRABLE") || (self.is_kw("NOT") && self.kw_at(1, "DEFERRABLE")) {
                let not = self.take_kw("NOT");
                self.pos += 1;
                if self.take_kw("INITIALLY") {
                    let deferred = self.take_kw("DEFERRED");
                    if !deferred {
                        self.expect_kw("IMMEDIATE")?;
                    }
                    r.deferred = deferred && !not;
                }
            } else {
                return Ok(r);
            }
        }
    }

    /// One column of CREATE TABLE or ALTER TABLE ADD; what it says of the table goes into `t`.
    fn column_spec(&mut self, t: &mut TableSpec) -> Result<ColumnSpec> {
        let name = self.declared()?;
        let typed = match self.peek() {
            Some(Tok::Ident(w)) => {
                let w = w.to_ascii_lowercase();
                !RESERVED.contains(&w.as_str()) && !AFTER_TYPE.contains(&w.as_str())
            }
            Some(Tok::Quoted(_)) => true,
            _ => false,
        };
        let (ty, declared) = if typed { self.type_name().map(|(t, n)| (t, Some(n)))? } else { (Type::Any, None) };
        let mut c = ColumnSpec { name: name.clone(), ty, declared, not_null: false, null_fails: None, default: None, nocase: false, collation: None, generated: None };
        let mut constraint = None;
        loop {
            let at = self.at();
            if self.take_kw("CONSTRAINT") {
                constraint = Some(self.declared()?);
                continue;
            }
            if self.take_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                if !t.pk.columns.is_empty() {
                    return Err(bad(at, "PRIMARY KEY given twice"));
                }
                if !self.take_kw("ASC") {
                    self.take_kw("DESC");
                }
                t.pk = KeySpec { name: constraint.take(), columns: vec![name.clone()], fails: self.on_fail()? };
                t.pk_after = t.uniques.len();
                t.autoincrement |= self.take_kw("AUTOINCREMENT");
            } else if self.is_kw("NOT") && self.kw_at(1, "NULL") {
                self.pos += 2;
                c.not_null = true;
                c.null_fails = self.on_fail()?;
            } else if self.take_kw("NULL") {
                self.on_fail()?;
            } else if self.take_kw("UNIQUE") {
                let key = KeySpec { name: constraint.take(), columns: vec![name.clone()], fails: self.on_fail()? };
                t.uniques.push(key);
            } else if self.take_kw("CHECK") {
                let (_, text) = self.expr_text()?;
                t.checks.push(CheckSpec { name: constraint.take(), text });
            } else if self.take_kw("DEFAULT") {
                c.default = Some(self.default_value()?);
            } else if self.take_kw("COLLATE") {
                match self.collation_name()? {
                    Ok(nocase) => (c.nocase, c.collation) = (nocase, None),
                    Err(other) => (c.nocase, c.collation) = (false, Some(other)),
                }
            } else if self.take_kw("REFERENCES") {
                let r = self.references(constraint.take(), vec![name.clone()])?;
                t.references.push(r);
            } else if self.is_kw("GENERATED") || self.is_kw("AS") {
                if self.take_kw("GENERATED") {
                    self.expect_kw("ALWAYS")?;
                }
                self.expect_kw("AS")?;
                let (_, text) = self.expr_text()?;
                let stored = self.take_kw("STORED");
                if !stored {
                    self.take_kw("VIRTUAL");
                }
                c.generated = Some((text, stored));
            } else {
                return Ok(c);
            }
            constraint = None;
        }
    }

    /// The columns of a key: `(a [COLLATE ...] [ASC | DESC], ...)`.
    fn key_spec(&mut self, t: &mut TableSpec, primary: bool) -> Result<KeySpec> {
        self.expect_punct("(")?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.name()?);
            let at = self.at();
            if self.take_kw("COLLATE") {
                // (a key compares by the collations of its columns)
                if let Err(other) = self.collation_name()? {
                    return Err(bad(at, format!("COLLATE {other} in a key: a key compares by the collations of its columns, which can be declared BINARY or NOCASE")));
                }
            }
            if !self.take_kw("ASC") {
                self.take_kw("DESC");
            }
            if primary {
                t.autoincrement |= self.take_kw("AUTOINCREMENT");
            }
            if self.take_punct(")") {
                break;
            }
            self.expect_punct(",")?;
        }
        Ok(KeySpec { name: None, columns, fails: self.on_fail()? })
    }

    /// One constraint of the table, when there is one here.
    fn table_constraint(&mut self, t: &mut TableSpec) -> Result<bool> {
        let at = self.at();
        let name = if self.take_kw("CONSTRAINT") { Some(self.declared()?) } else { None };
        if self.is_kw("PRIMARY") && self.kw_at(1, "KEY") {
            self.pos += 2;
            if !t.pk.columns.is_empty() {
                return Err(bad(at, "PRIMARY KEY given twice"));
            }
            t.pk = KeySpec { name, ..self.key_spec(t, true)? };
            t.pk_after = t.uniques.len();
        } else if self.take_kw("UNIQUE") {
            let key = self.key_spec(t, false)?;
            t.uniques.push(KeySpec { name, ..key });
        } else if self.is_kw("CHECK") && matches!(self.peek_at(1), Some(Tok::Punct("("))) {
            self.pos += 1;
            let (_, text) = self.expr_text()?;
            self.on_fail()?;
            t.checks.push(CheckSpec { name, text });
        } else if self.is_kw("FOREIGN") && self.kw_at(1, "KEY") {
            self.pos += 2;
            let columns = self.name_list()?;
            self.expect_kw("REFERENCES")?;
            let r = self.references(name, columns)?;
            t.references.push(r);
        } else if name.is_some() {
            return Err(bad(self.at(), "expected PRIMARY KEY, UNIQUE, CHECK or FOREIGN KEY"));
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// After `CREATE [TEMP] TABLE`.
    fn create_table(&mut self, temp: bool) -> Result<Stmt> {
        let mut t = TableSpec { if_not_exists: self.if_not_exists()?, temp, ..TableSpec::default() };
        let (name, in_temp, from) = self.new_name()?;
        t.name = name;
        t.temp |= in_temp;
        if self.take_kw("AS") {
            t.query = Some(self.query()?);
            return Ok(Stmt::CreateTable(Box::new(t)));
        }
        self.expect_punct("(")?;
        loop {
            let constraint = self.table_constraint(&mut t)?;
            if !constraint {
                let c = self.column_spec(&mut t)?;
                t.columns.push(c);
            }
            if self.take_punct(")") {
                break;
            }
            // (constraints of the table may follow each other without a comma)
            if !self.take_punct(",") && !(constraint && ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"].iter().any(|k| self.is_kw(k))) {
                return Err(bad(self.at(), "expected \",\" or \")\""));
            }
        }
        loop {
            if self.take_kw("WITHOUT") {
                self.expect_kw("ROWID")?;
                t.without_rowid = true;
            } else if self.take_kw("STRICT") {
                t.strict = true;
            } else {
                break;
            }
            if !self.take_punct(",") {
                break;
            }
        }
        t.sql = format!("CREATE TABLE {}", self.text_from(from));
        Ok(Stmt::CreateTable(Box::new(t)))
    }

    /// The name of something that is made: `[main.]name` or `temp.name`, as it is written;
    /// whether it said temp, and where the name begins (the text SQLite keeps begins there).
    fn new_name(&mut self) -> Result<(String, bool, usize)> {
        let (at, from) = (self.at(), self.pos);
        let name = self.declared()?;
        if !self.take_punct(".") {
            return Ok((name, false, from));
        }
        let temp = name.eq_ignore_ascii_case("temp");
        if !name.eq_ignore_ascii_case("main") && !temp {
            return Err(bad(at, format!("unknown schema {name}; the tables of the file are in main")));
        }
        let from = self.pos;
        Ok((self.declared()?, temp, from))
    }

    /// After `CREATE [UNIQUE] INDEX`.
    fn create_index(&mut self, unique: bool) -> Result<Stmt> {
        let if_not_exists = self.if_not_exists()?;
        let (name, _, from) = self.new_name()?;
        self.expect_kw("ON")?;
        let table = self.name()?;
        let parts = self.parts()?;
        let filter = if self.take_kw("WHERE") {
            let from = self.pos;
            self.expr()?;
            Some(self.text_from(from))
        } else {
            None
        };
        let sql = format!("CREATE{} INDEX {}", if unique { " UNIQUE" } else { "" }, self.text_from(from));
        Ok(Stmt::CreateIndex(Box::new(IndexSpec { name, table, parts, filter, unique, if_not_exists, sql })))
    }

    /// `(expression [COLLATE ...] [ASC | DESC], ...)`
    fn parts(&mut self) -> Result<Vec<PartSpec>> {
        self.expect_punct("(")?;
        let mut parts = Vec::new();
        loop {
            let from = self.pos;
            let expr = self.expr()?;
            let text = self.text_from(from);
            let desc = !self.take_kw("ASC") && self.take_kw("DESC");
            parts.push(PartSpec { expr, text, desc });
            if self.take_punct(")") {
                return Ok(parts);
            }
            self.expect_punct(",")?;
        }
    }

    /// After `CREATE [TEMP] TRIGGER`.
    fn create_trigger(&mut self, temp: bool) -> Result<Stmt> {
        let if_not_exists = self.if_not_exists()?;
        let (name, in_temp, from) = self.new_name()?;
        let temp = temp || in_temp;
        let timing = if self.take_kw("AFTER") {
            Timing::After
        } else if self.take_kw("INSTEAD") {
            self.expect_kw("OF")?;
            Timing::Instead
        } else {
            // (what says neither runs before)
            self.take_kw("BEFORE");
            Timing::Before
        };
        let event = if self.take_kw("INSERT") {
            Event::Insert
        } else if self.take_kw("DELETE") {
            Event::Delete
        } else {
            self.expect_kw("UPDATE")?;
            let mut columns = Vec::new();
            if self.take_kw("OF") {
                loop {
                    columns.push(self.name()?);
                    if !self.take_punct(",") {
                        break;
                    }
                }
            }
            Event::Update(columns)
        };
        self.expect_kw("ON")?;
        let table = self.table_name()?;
        if self.take_kw("FOR") {
            self.expect_kw("EACH")?;
            self.expect_kw("ROW")?;
        }
        let when = if self.take_kw("WHEN") { Some(self.expr()?) } else { None };
        self.expect_kw("BEGIN")?;
        let mut body = Vec::new();
        let mut qualified = false;
        while !self.take_kw("END") {
            let at = self.at();
            // (the table a statement of a trigger writes is the one of the trigger's schema,
            // unless that is the temporary one: what makes the trigger knows which it is)
            let target = match self.peek() {
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("INSERT") || w.eq_ignore_ascii_case("REPLACE") => (1..8).find(|&i| self.kw_at(i, "INTO")).map(|i| i + 2),
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("UPDATE") => Some(if self.kw_at(1, "OR") { 4 } else { 2 }),
                Some(Tok::Ident(w)) if w.eq_ignore_ascii_case("DELETE") => Some(3),
                _ => None,
            };
            qualified |= target.is_some_and(|i| matches!(self.peek_at(i), Some(Tok::Punct("."))));
            let s = self.statement()?;
            if !matches!(s, Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Query(_)) {
                return Err(bad(at, "a trigger runs INSERT, UPDATE, DELETE and SELECT"));
            }
            body.push(s);
            self.expect_punct(";")?;
        }
        if body.is_empty() {
            return Err(bad(self.at(), "a trigger needs a statement between BEGIN and END"));
        }
        let sql = format!("CREATE TRIGGER {}", self.text_from(from));
        Ok(Stmt::CreateTrigger(Box::new(TriggerSpec { name, table, timing, event, when, body, if_not_exists, temp, qualified, sql })))
    }

    fn create(&mut self) -> Result<Stmt> {
        if self.take_kw("RETRIEVAL") {
            self.expect_kw("INDEX")?;
            return self.create_retrieval();
        }
        let unique = self.take_kw("UNIQUE");
        if unique || self.is_kw("INDEX") {
            self.expect_kw("INDEX")?;
            return self.create_index(unique);
        }
        let temp = self.take_kw("TEMP") || self.take_kw("TEMPORARY");
        if self.take_kw("VIEW") {
            let if_not_exists = self.if_not_exists()?;
            let (name, in_temp, from) = self.new_name()?;
            let columns = if self.is_punct("(") { Some(self.declared_list()?) } else { None };
            self.expect_kw("AS")?;
            let query = Arc::new(self.query()?);
            let sql = format!("CREATE VIEW {}", self.text_from(from));
            return Ok(Stmt::CreateView(Box::new(ViewSpec { name, columns, query, if_not_exists, temp: temp || in_temp, sql })));
        }
        if self.take_kw("TRIGGER") {
            return self.create_trigger(temp);
        }
        if self.take_kw("VIRTUAL") {
            return Err(bad(self.at(), "virtual tables are extensions of SQLite; for full text and vectors use CREATE RETRIEVAL INDEX"));
        }
        if !self.take_kw("TABLE") {
            return Err(bad(self.at(), "expected TABLE, INDEX, VIEW, TRIGGER or RETRIEVAL INDEX"));
        }
        self.create_table(temp)
    }

    fn if_exists(&mut self) -> Result<bool> {
        if self.take_kw("IF") {
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.take_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn drop(&mut self) -> Result<Stmt> {
        if self.take_kw("RETRIEVAL") {
            self.expect_kw("INDEX")?;
            let if_exists = self.if_exists()?;
            return Ok(Stmt::DropRetrieval { name: self.name()?, if_exists });
        }
        for (word, kind) in [("TABLE", Kind::Table), ("INDEX", Kind::Index), ("VIEW", Kind::View), ("TRIGGER", Kind::Trigger)] {
            if self.take_kw(word) {
                let if_exists = self.if_exists()?;
                let (temp, name) = self.schema_name()?;
                return Ok(Stmt::Drop { kind, name, if_exists, temp });
            }
        }
        Err(bad(self.at(), "expected TABLE, INDEX, VIEW, TRIGGER or RETRIEVAL INDEX"))
    }

    fn alter(&mut self) -> Result<Stmt> {
        if self.take_kw("RETRIEVAL") {
            self.expect_kw("INDEX")?;
            return self.alter_retrieval();
        }
        self.expect_kw("TABLE")?;
        let (temp, table) = self.schema_name()?;
        let action = if self.take_kw("ADD") {
            self.take_kw("COLUMN");
            let (at, from) = (self.at(), self.pos);
            let mut t = TableSpec::default();
            let c = self.column_spec(&mut t)?;
            if !t.pk.columns.is_empty() || !t.uniques.is_empty() {
                return Err(bad(at, "a column that is added cannot be a PRIMARY KEY or UNIQUE; add it, then CREATE UNIQUE INDEX"));
            }
            AlterTable::Add(Box::new(c), t.checks, t.references, self.text_from(from))
        } else if self.take_kw("DROP") {
            self.take_kw("COLUMN");
            AlterTable::Drop(self.name()?)
        } else if self.take_kw("RENAME") {
            if self.take_kw("TO") {
                AlterTable::RenameTo(self.declared()?)
            } else {
                self.take_kw("COLUMN");
                let from = self.name()?;
                self.expect_kw("TO")?;
                let quoted = matches!(self.peek(), Some(Tok::Quoted(_)));
                AlterTable::RenameColumn(from, self.declared()?, quoted)
            }
        } else {
            return Err(bad(self.at(), "ALTER TABLE supports ADD COLUMN, DROP COLUMN, RENAME COLUMN and RENAME TO"));
        };
        Ok(Stmt::AlterTable(table, action, temp))
    }

    fn alter_retrieval(&mut self) -> Result<Stmt> {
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
        Ok(Stmt::AlterRetrieval(name, action))
    }

    fn returning(&mut self) -> Result<Vec<Item>> {
        if self.take_kw("RETURNING") {
            self.items()
        } else {
            Ok(Vec::new())
        }
    }

    /// `a = 1, (b, c) = (2, 3), (d, e) = (SELECT ...)`
    fn sets(&mut self) -> Result<Sets> {
        let mut sets = Vec::new();
        loop {
            let at = self.at();
            if self.is_punct("(") {
                let columns = self.name_list()?;
                self.expect_punct("=")?;
                match self.expr()? {
                    Expr::Row(values) if values.len() == columns.len() => sets.extend(columns.into_iter().zip(values)),
                    Expr::Row(values) => return Err(bad(at, format!("{} columns are set to {} values", columns.len(), values.len()))),
                    Expr::Scalar(q) if columns.len() > 1 => sets.extend(columns.into_iter().enumerate().map(|(i, c)| (c, Expr::ScalarOf(q.clone(), i)))),
                    value if columns.len() == 1 => sets.extend(columns.into_iter().map(|c| (c, value.clone()))),
                    _ => return Err(bad(at, "(a, b) = needs a row of values or a subquery")),
                }
            } else {
                let c = self.name()?;
                self.expect_punct("=")?;
                sets.push((c, self.expr()?));
            }
            if !self.take_punct(",") {
                return Ok(sets);
            }
        }
    }

    fn filter(&mut self) -> Result<Option<Expr>> {
        if self.take_kw("WHERE") {
            return self.expr().map(Some);
        }
        Ok(None)
    }

    /// After INSERT or REPLACE.
    fn insert(&mut self, with: Vec<Cte>, or: Option<OnFail>) -> Result<Stmt> {
        self.expect_kw("INTO")?;
        let table = self.table_name()?;
        let alias = if self.take_kw("AS") { Some(self.declared()?) } else { None };
        let columns = if self.is_punct("(") && !self.subquery_ahead() { Some(self.name_list()?) } else { None };
        let source = if self.take_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            None
        } else {
            Some(self.query()?)
        };
        let mut upserts = Vec::new();
        while self.take_kw("ON") {
            self.expect_kw("CONFLICT")?;
            let (mut target, mut index_filter) = (None, None);
            if self.is_punct("(") {
                target = Some(self.parts()?.into_iter().map(|p| p.expr).collect());
                index_filter = self.filter()?;
            }
            self.expect_kw("DO")?;
            let update = if self.take_kw("NOTHING") {
                None
            } else {
                self.expect_kw("UPDATE")?;
                self.expect_kw("SET")?;
                let sets = self.sets()?;
                Some((sets, self.filter()?))
            };
            upserts.push(Upsert { target, index_filter, update });
        }
        Ok(Stmt::Insert(Box::new(Insert { with, or, table, alias, columns, source, upserts, returning: self.returning()? })))
    }

    fn update(&mut self, with: Vec<Cte>) -> Result<Stmt> {
        let or = self.or_fail()?;
        let table = self.table_name()?;
        let alias = if self.is_kw("SET") { None } else { self.alias()? };
        self.index_hint()?;
        self.expect_kw("SET")?;
        let sets = self.sets()?;
        let from = if self.take_kw("FROM") { self.from_items()? } else { Vec::new() };
        let filter = self.filter()?;
        Ok(Stmt::Update(Box::new(Update { with, or, table, alias, sets, from, filter, returning: self.returning()? })))
    }

    fn delete(&mut self, with: Vec<Cte>) -> Result<Stmt> {
        self.expect_kw("FROM")?;
        let table = self.table_name()?;
        let alias = self.alias()?;
        self.index_hint()?;
        let filter = self.filter()?;
        Ok(Stmt::Delete(Box::new(Delete { with, table, alias, filter, returning: self.returning()? })))
    }

    /// `PRAGMA [main.]name`, `PRAGMA name = value` and `PRAGMA name(value)`.
    fn pragma(&mut self) -> Result<Stmt> {
        let mut name = self.name()?;
        if self.take_punct(".") {
            name = self.name()?;
        }
        let parens = self.is_punct("(");
        if !parens && !self.is_punct("=") {
            return Ok(Stmt::Pragma(name.to_ascii_lowercase(), None));
        }
        self.pos += 1;
        self.take_punct("+");
        // (a word is a text: ON, WAL, a table's name)
        let value = match self.peek().cloned() {
            Some(Tok::Ident(w) | Tok::Quoted(w)) => {
                self.pos += 1;
                Value::Text(w)
            }
            _ => self.literal()?,
        };
        if parens {
            self.expect_punct(")")?;
        }
        Ok(Stmt::Pragma(name.to_ascii_lowercase(), Some(value)))
    }

    pub(super) fn statement(&mut self) -> Result<Stmt> {
        let at = self.at();
        let Some(Tok::Ident(word)) = self.peek().cloned() else { return Err(bad(at, STATEMENTS)) };
        let word = word.to_ascii_uppercase();
        if matches!(word.as_str(), "SELECT" | "VALUES") {
            return self.call_or_query();
        }
        if word == "WITH" {
            // the queries of WITH, then the statement that reads them
            let from = self.pos;
            let with = self.with()?;
            if self.take_kw("INSERT") {
                let or = self.or_fail()?;
                return self.insert(with, or);
            }
            if self.take_kw("REPLACE") {
                return self.insert(with, Some(OnFail::Replace));
            }
            if self.take_kw("UPDATE") {
                return self.update(with);
            }
            if self.take_kw("DELETE") {
                return self.delete(with);
            }
            self.pos = from;
            return Ok(Stmt::Query(self.query()?));
        }
        self.pos += 1;
        Ok(match word.as_str() {
            "BEGIN" => {
                // (every writer waits for its turn here, whichever it says)
                let _ = self.take_kw("DEFERRED") || self.take_kw("IMMEDIATE") || self.take_kw("EXCLUSIVE");
                self.take_kw("TRANSACTION");
                Stmt::Begin
            }
            "COMMIT" | "END" => {
                self.take_kw("TRANSACTION");
                Stmt::Commit
            }
            "ROLLBACK" => {
                self.take_kw("TRANSACTION");
                if self.take_kw("TO") {
                    self.take_kw("SAVEPOINT");
                    Stmt::RollbackTo(self.name()?)
                } else {
                    Stmt::Rollback
                }
            }
            "SAVEPOINT" => Stmt::Savepoint(self.name()?),
            "RELEASE" => {
                self.take_kw("SAVEPOINT");
                Stmt::Release(self.name()?)
            }
            "CHECKPOINT" => Stmt::Checkpoint,
            "VACUUM" => {
                if self.is_kw("INTO") {
                    return Err(bad(at, "VACUUM INTO is not supported; copy the file with backup()"));
                }
                if self.is_name() {
                    self.name()?;
                }
                Stmt::Vacuum
            }
            "ANALYZE" | "REINDEX" => {
                if self.is_name() {
                    self.table_name()?;
                }
                Stmt::Nothing
            }
            "PRAGMA" => self.pragma()?,
            "ATTACH" | "DETACH" => return Err(bad(at, "ATTACH is not supported: a statement reads one file. Open the other file beside it and copy between the two connections")),
            "PUT" => self.put_document(at)?,
            "DELETE" => {
                if self.take_kw("DOCUMENT") {
                    return Ok(Stmt::DeleteDoc(self.string()?));
                }
                self.delete(Vec::new())?
            }
            "GRANT" | "REVOKE" => {
                let group = self.string()?;
                self.expect_kw("ON")?;
                self.expect_kw("DOCUMENT")?;
                let doc = self.string()?;
                if word == "GRANT" {
                    Stmt::Grant(doc, group)
                } else {
                    Stmt::Revoke(doc, group)
                }
            }
            "SET" => {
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
            "EXPLAIN" => {
                if self.take_kw("QUERY") {
                    self.expect_kw("PLAN")?;
                }
                if self.is_kw("SELECT") || self.is_kw("VALUES") {
                    return Ok(Stmt::Explain(self.query()?));
                }
                match self.statement()? {
                    Stmt::Query(q) => Stmt::Explain(q),
                    s @ (Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)) => Stmt::ExplainWrite(Box::new(s)),
                    _ => return Err(bad(at, "EXPLAIN takes a SELECT, INSERT, UPDATE or DELETE")),
                }
            }
            "WHY" => {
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
                Stmt::WhyNot(chunk, self.query()?)
            }
            "REFRESH" => {
                self.expect_kw("RETRIEVAL")?;
                self.expect_kw("INDEX")?;
                Stmt::RefreshRetrieval(self.name()?)
            }
            "CREATE" => self.create()?,
            "DROP" => self.drop()?,
            "ALTER" => self.alter()?,
            "INSERT" => {
                let or = self.or_fail()?;
                self.insert(Vec::new(), or)?
            }
            "REPLACE" => self.insert(Vec::new(), Some(OnFail::Replace))?,
            "UPDATE" => self.update(Vec::new())?,
            _ => return Err(bad(at, STATEMENTS)),
        })
    }

    /// A query; or a function-call statement, `SELECT name(literals)` and nothing else.
    fn call_or_query(&mut self) -> Result<Stmt> {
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
        Ok(Stmt::Query(self.query()?))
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
