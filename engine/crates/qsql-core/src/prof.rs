//! Where a write's time goes: named spans summed over a run. Compiled in with the `prof`
//! feature only; without it a span is nothing at all. The example `write_profile` prints them
//! (`cargo run --release -p qsql-core --features prof --example write_profile`).

/// The spans. A span nested in another is counted in both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum P {
    Derive,
    RowDoc,
    Analyze,
    LogEncode,
    WalAppend,
    Apply,
    TableApply,
    DropDoc,
    DocMeta,
    SlotColumns,
    Postings,
    TermIds,
    Merge,
    FreshChunk,
    AnnInsert,
    Finish,
    Checkpoint,
    CpChunks,
    CpTerms,
    CpTermRows,
    CpDict,
    CpDocs,
    CpColumns,
    CpTables,
    CpFinish,
    QueryTerms,
    LexSearch,
}

pub const NAMES: &[(P, &str)] = &[
    (P::Derive, "derive (rows -> documents)"),
    (P::RowDoc, "  row -> text, chunks"),
    (P::Analyze, "  analyze (normalize, tokenize, count)"),
    (P::LogEncode, "encode the log frame"),
    (P::WalAppend, "append and sync the log"),
    (P::Apply, "apply"),
    (P::TableApply, "  table rows"),
    (P::DropDoc, "  drop the old document"),
    (P::DocMeta, "  document row, ACL"),
    (P::SlotColumns, "  slot, columns, vector"),
    (P::Postings, "  postings"),
    (P::TermIds, "    term ids"),
    (P::Merge, "    merges"),
    (P::FreshChunk, "  chunk kept for the checkpoint"),
    (P::AnnInsert, "  vector index"),
    (P::Finish, "  upkeep after the commit"),
    (P::Checkpoint, "checkpoint"),
    (P::CpChunks, "  chunk blobs"),
    (P::CpTerms, "  posting runs"),
    (P::CpTermRows, "  term rows"),
    (P::CpDict, "  term dictionary"),
    (P::CpDocs, "  documents"),
    (P::CpColumns, "  slots, columns, vectors, vector index"),
    (P::CpTables, "  tables"),
    (P::CpFinish, "  directory, superblock, syncs"),
    (P::QueryTerms, "text query: the runs of its terms"),
    (P::LexSearch, "text query: the search over them"),
];

#[cfg(feature = "prof")]
mod imp {
    use super::P;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Instant;

    const N: usize = 32;
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    static NANOS: [AtomicU64; N] = [ZERO; N];
    static CALLS: [AtomicU64; N] = [ZERO; N];

    pub struct Span(P, Instant);

    #[inline]
    pub fn span(p: P) -> Span {
        Span(p, Instant::now())
    }

    impl Drop for Span {
        #[inline]
        fn drop(&mut self) {
            NANOS[self.0 as usize].fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
            CALLS[self.0 as usize].fetch_add(1, Relaxed);
        }
    }

    /// (seconds, calls) of a span since the last reset.
    pub fn read(p: P) -> (f64, u64) {
        (NANOS[p as usize].load(Relaxed) as f64 / 1e9, CALLS[p as usize].load(Relaxed))
    }

    pub fn reset() {
        for i in 0..N {
            NANOS[i].store(0, Relaxed);
            CALLS[i].store(0, Relaxed);
        }
    }
}

#[cfg(not(feature = "prof"))]
mod imp {
    use super::P;

    pub struct Span;

    #[inline(always)]
    pub fn span(_p: P) -> Span {
        Span
    }

    pub fn read(_p: P) -> (f64, u64) {
        (0.0, 0)
    }

    pub fn reset() {}
}

pub use imp::{read, reset, span, Span};

/// The spans with any time in them, one per line, per `rows` rows.
pub fn report(rows: usize) -> String {
    let mut out = String::new();
    for &(p, name) in NAMES {
        let (s, calls) = read(p);
        if calls > 0 {
            out.push_str(&format!("{name:<44} {:>8.1} µs/row {:>9.2} s {calls:>10} calls\n", s * 1e6 / rows.max(1) as f64, s));
        }
    }
    out
}
