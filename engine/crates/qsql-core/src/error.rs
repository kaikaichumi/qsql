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
    #[error("no active write transaction")]
    NoTransaction,
    #[error("a write transaction is already active")]
    TransactionActive,
    /// Another thread (or session) held the write transaction for longer than this one was
    /// willing to wait.
    #[error("the database is busy: {0}")]
    Busy(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("corrupt record {0}: {1}")]
    Corrupt(String, String),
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
