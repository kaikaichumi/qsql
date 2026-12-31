//! Qsql engine core, milestone E13.
//!
//! Documents, their chunks, the derived lexical index (BM25 with per-tenant statistics), the
//! vectors and the approximate vector index are written in one transaction to one file. Every
//! search applies visibility, ACL and filters before choosing the top k, and answers exactly
//! unless approximation is requested; an approximate answer reports how it was computed and its
//! estimated recall. Text analysis defaults to Traditional Chinese (Taiwan).

pub mod alloc;
pub mod ann;
pub mod bitmap;
mod calibration;
pub mod db;
mod delta;
mod dict;
pub mod dst;
pub mod error;
mod fair;
mod fp;
pub mod filter;
mod fusion;
mod hash;
mod int8;
mod lexical;
pub mod machine;
pub mod model;
pub mod retrieval;
mod state;
mod termrows;
pub mod sql;
pub mod store;
mod paged;
pub mod prof;
pub mod table;
pub mod text;
pub mod value;
pub mod vectors;

pub use db::{acting_as, Core, Database, EmbedProgress, LogFrames, Options, RetrievalStatus, Status, StorageStatus, WhyNot, FORMAT};
pub use retrieval::{EmbedError, Embedder, HttpEmbedder, HttpOptions, Trust};
pub use error::{Error, Result};
pub use machine::{default_memory_budget, parse_memory_budget};
pub use filter::Filter;
pub use model::{AttrType, AttrValue, Channel, ChannelDetail, ChunkInput, Details, DocumentInput, Fusion, FusionProfile, Hit, Plan, Query, Schema, SearchOutcome, StatsScope};
pub use sql::Rows;
pub use value::{Type, Value};
pub use text::{Analyzer, TermCounts, ANALYZERS};
