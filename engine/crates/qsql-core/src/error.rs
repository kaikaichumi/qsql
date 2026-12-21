use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("unknown analyzer {0:?}; available: zh_tw, cjk_bigram")]
    UnknownAnalyzer(String),
    #[error("schema error: {0}")]
    Schema(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    /// A row breaks what its table declares: a key or UNIQUE, NOT NULL, a CHECK, a FOREIGN
    /// KEY; or a trigger said so. The texts are those of SQLite.
    #[error("{0}")]
    Constraint(String),
    #[error("no active write transaction")]
    NoTransaction,
    #[error("a write transaction is already active")]
    TransactionActive,
    /// Another thread (or session) held the write transaction for longer than this one was
    /// willing to wait.
    #[error("the database is busy: {0}")]
    Busy(String),
    /// The statement was stopped on request (`sql::Session::interrupt`, or its watch).
    #[error("interrupted")]
    Interrupted,
    #[error("storage error: {0}")]
    Storage(String),
    #[error("corrupt record {0}: {1}")]
    Corrupt(String, String),
}

/// How the message of a COMMIT ends when a model the commit needs failed: nothing was
/// written and the transaction is kept, to be committed again or taken back.
pub(crate) const STILL_OPEN: &str = "the transaction is still open (COMMIT again or ROLLBACK)";

impl Error {
    /// What it says, without the words for its kind where the caller says them anew.
    pub fn said(&self) -> String {
        match self {
            Error::Invalid(m) => m.clone(),
            e => e.to_string(),
        }
    }

    /// This error, for a caller that took the transaction back after a commit left it open:
    /// the message ends with `now` where it said the transaction is still open. Any other
    /// error is returned as it is.
    pub fn after_rollback(self, now: &str) -> Error {
        match self {
            Error::Invalid(m) if m.ends_with(STILL_OPEN) => Error::Invalid(format!("{}{now}", &m[..m.len() - STILL_OPEN.len()])),
            e => e,
        }
    }
}

macro_rules! storage_errors {
    ($($t:ty),*) => {$(
        impl From<$t> for Error {
            fn from(e: $t) -> Self {
                Error::Storage(e.to_string())
            }
        }
    )*};
}

storage_errors!(std::io::Error);

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Invalid(e.to_string())
    }
}
