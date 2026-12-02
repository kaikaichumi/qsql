//! Where does the memory of an open database go? Opens a file (optionally under a budget)
//! and prints the live Rust heap (a counting allocator) and the process working set at each
//! step: Windows only for the working set.
//!
//!   cargo run --release -p qsql-core --example mem_probe -- <path> [budget_mb]

use qsql_core::*;

#[cfg(windows)]
fn working_set_mb() -> f64 {
    #[repr(C)]
    struct Pmc {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(h: *mut std::ffi::c_void, p: *mut Pmc, cb: u32) -> i32;
    }
    let mut pmc = Pmc { cb: std::mem::size_of::<Pmc>() as u32, page_fault_count: 0, peak_working_set_size: 0, working_set_size: 0, quota_peak_paged_pool_usage: 0, quota_paged_pool_usage: 0, quota_peak_non_paged_pool_usage: 0, quota_non_paged_pool_usage: 0, pagefile_usage: 0, peak_pagefile_usage: 0 };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    pmc.working_set_size as f64 / (1 << 20) as f64
}

#[cfg(not(windows))]
fn working_set_mb() -> f64 {
    0.0
}

fn report(stage: &str) {
    println!("{stage:<28} live heap {:7.1} MB, working set {:7.1} MB", qsql_core::alloc::live_bytes() as f64 / (1 << 20) as f64, working_set_mb());
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = &args[0];
    let budget: Option<usize> = args.get(1).and_then(|s| s.parse::<usize>().ok()).filter(|&b| b > 0).map(|m| m << 20);
    report("start");
    let n = qsql_core::Analyzer::by_name("zh_tw").unwrap().analyze("測試一下分析器的詞典 test").len();
    report(&format!("after analyzer ({n} terms)"));
    {
        let io: std::sync::Arc<dyn qsql_core::store::io::Io> = std::sync::Arc::new(qsql_core::store::io::FileIo::open(std::path::Path::new(path)).unwrap());
        let store = qsql_core::store::Store::open(io, 64).unwrap();
        let snap = store.read_blob(store.snapshot()).unwrap();
        println!("snapshot blob: {:.1} MB", snap.len() as f64 / (1 << 20) as f64);
        report("store open + snapshot read");
    }
    report("store closed");
    let db = Database::open_with(path, Options { memory_budget: budget, checkpoint_bytes: None, io: None, ..Options::default() }).unwrap();
    report("after open");
    let st = db.status();
    println!("engine: resident {:.1} MB measured, {:.1} MB estimated, pool {} pages", st.storage.resident_bytes as f64 / (1 << 20) as f64, st.storage.estimated_resident_bytes as f64 / (1 << 20) as f64, st.storage.pool_pages);
    let v = vec![0.01f32; st.dim];
    for _ in 0..3 {
        let q = Query { channel: Channel::Dense, k: 10, principal: None, text: None, vector: Some(v.clone()), filter: None, approx: None, fusion: None, window: None };
        db.search(&q).unwrap();
    }
    report("after 3 exact searches");
    let st = db.status();
    println!("engine: resident {:.1} MB measured, {:.1} MB estimated, pool {} pages", st.storage.resident_bytes as f64 / (1 << 20) as f64, st.storage.estimated_resident_bytes as f64 / (1 << 20) as f64, st.storage.pool_pages);
    drop(db);
    report("after close");
}
