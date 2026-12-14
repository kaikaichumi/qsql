//! What the engine asks of the machine it runs on: how much memory there is, and from that
//! the memory budget of a database whose opener named none.

/// The most a database takes by default.
const MOST: u64 = 1 << 30;
/// The least: below this a budget buys little more than the smallest page pool.
const LEAST: u64 = 32 << 20;

/// The memory budget of a database whose opener names none, at the surfaces people use (the
/// Python package's `connect`, `qsql-server`): a gibibyte, or a quarter of the machine's
/// memory where that is less. (`Options::default()` of this crate still has no budget.)
///
/// Without a budget a database keeps what it has read, in the page pool and once more in
/// the structures decoded from it: a file of 1.6 GiB took the process 1.8 to 1.9 GiB. With a
/// budget the file fits into, the same queries take what they took, to within a few
/// hundredths of a millisecond, in a third less memory; with a file larger than the budget
/// they are slower and the memory stays where it was put. So the bound is the default, and
/// who has the memory to spare says so.
pub fn default_memory_budget() -> usize {
    budget_for(physical_memory())
}

fn budget_for(memory: Option<u64>) -> usize {
    memory.map_or(MOST, |m| (m / 4).clamp(LEAST, MOST)) as usize
}

/// The memory this process can count on: the machine's, or its container's where that is
/// less. None where the system does not say.
pub fn physical_memory() -> Option<u64> {
    let machine = machine_memory()?;
    Some(container_limit().map_or(machine, |limit| limit.min(machine)))
}

/// A memory budget as a person writes it: a number of bytes (`268435456`), a number with a
/// unit (`512M`, `2G`, `1.5GiB`, `800 MB`; K, M and G are powers of 1024 however they are
/// spelled), or `unlimited` for none. `Ok(None)` is no budget.
pub fn parse_memory_budget(text: &str) -> std::result::Result<Option<usize>, String> {
    let wrong = || format!("a memory budget is a number of bytes, a size such as 512M or 2G, or \"unlimited\"; got {text:?}");
    let t = text.trim();
    if t.eq_ignore_ascii_case("unlimited") {
        return Ok(None);
    }
    let digits = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (number, unit) = t.split_at(digits);
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        _ => return Err(wrong()),
    };
    let bytes = if let Ok(whole) = number.parse::<u64>() {
        whole.checked_mul(1 << shift)
    } else {
        // a fraction only makes sense of a unit
        let f = number.parse::<f64>().ok().filter(|f| f.is_finite() && shift > 0).ok_or_else(wrong)?;
        let b = f * (1u64 << shift) as f64;
        (b < u64::MAX as f64).then_some(b as u64)
    };
    bytes.and_then(|b| usize::try_from(b).ok()).map(Some).ok_or_else(wrong)
}

#[cfg(windows)]
fn machine_memory() -> Option<u64> {
    // MEMORYSTATUSEX
    #[repr(C)]
    struct Status {
        length: u32,
        load: u32,
        total_physical: u64,
        rest: [u64; 6],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(status: *mut Status) -> i32;
    }
    let mut status = Status { length: std::mem::size_of::<Status>() as u32, load: 0, total_physical: 0, rest: [0; 6] };
    // SAFETY: the structure is the one the call fills, with its length set as the call requires
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    (ok && status.total_physical > 0).then_some(status.total_physical)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn machine_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib: u64 = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    kib.checked_mul(1024).filter(|b| *b > 0)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn machine_memory() -> Option<u64> {
    use std::ffi::{c_char, c_int, c_void};
    extern "C" {
        fn sysctlbyname(name: *const c_char, old: *mut c_void, old_len: *mut usize, new: *mut c_void, new_len: usize) -> c_int;
    }
    let mut bytes: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `hw.memsize` is a 64-bit integer, and the buffer and its length are that
    let ok = unsafe { sysctlbyname(c"hw.memsize".as_ptr(), (&mut bytes as *mut u64).cast(), &mut len, std::ptr::null_mut(), 0) } == 0;
    (ok && len == std::mem::size_of::<u64>() && bytes > 0).then_some(bytes)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios")))]
fn machine_memory() -> Option<u64> {
    None
}

/// The memory limit of the control group this process runs in (a container's `--memory`):
/// version 2, then version 1. `max`, and the huge number version 1 writes for "none", are no
/// limit: the caller takes the smaller of this and the machine's memory.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn container_limit() -> Option<u64> {
    ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok()?.trim().parse::<u64>().ok())
        .filter(|limit| *limit > 0)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn container_limit() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_budget_is_a_quarter_of_the_memory_and_a_gibibyte_at_most() {
        assert_eq!(budget_for(Some(32 << 30)), 1 << 30);
        assert_eq!(budget_for(Some(4 << 30)), 1 << 30);
        assert_eq!(budget_for(Some(2 << 30)), 512 << 20);
        assert_eq!(budget_for(Some(512 << 20)), 128 << 20);
        assert_eq!(budget_for(Some(64 << 20)), 32 << 20);
        assert_eq!(budget_for(None), 1 << 30);
        // this machine says how much it has, and the budget follows from that
        let memory = physical_memory().expect("the memory of the machine the tests run on");
        assert!(memory >= 256 << 20, "{memory}");
        assert_eq!(default_memory_budget(), budget_for(Some(memory)));
    }

    #[test]
    fn a_budget_is_read_as_people_write_it() {
        for (text, bytes) in [
            ("268435456", 268_435_456usize),
            ("0", 0),
            ("64K", 64 << 10),
            ("512M", 512 << 20),
            ("512MB", 512 << 20),
            ("512 MiB", 512 << 20),
            (" 2g ", 2 << 30),
            ("2GiB", 2 << 30),
            ("1.5G", 3 << 29),
            ("0.5m", 512 << 10),
            ("100b", 100),
        ] {
            assert_eq!(parse_memory_budget(text), Ok(Some(bytes)), "{text}");
        }
        for text in ["unlimited", "Unlimited", " UNLIMITED "] {
            assert_eq!(parse_memory_budget(text), Ok(None), "{text}");
        }
        for text in ["", "M", "-1", "1.5", "2T", "two", "1G2", "1e3", "none", "99999999999999999999G", "1.5.2G"] {
            let e = parse_memory_budget(text).expect_err(text);
            assert!(e.contains("unlimited") && e.contains(&format!("{text:?}")), "{e}");
        }
    }
}
