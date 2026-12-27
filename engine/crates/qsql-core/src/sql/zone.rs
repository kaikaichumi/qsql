//! The machine's time zone, asked of the C library as SQLite asks it: how far local time is
//! ahead of UTC at a given moment (daylight saving time counted).

/// Milliseconds local time is ahead of UTC at `unix_ms`; 0 when the system does not say.
pub fn offset_ms(unix_ms: i64) -> i64 {
    offset(unix_ms.div_euclid(1000)).unwrap_or(0) * 1000
}

#[cfg(unix)]
fn offset(unix: i64) -> Option<i64> {
    use std::ffi::{c_char, c_int, c_long};
    // the fields every Unix here has, in this order, with room to spare behind them
    #[repr(C)]
    struct Tm {
        fields: [c_int; 9],
        gmtoff: c_long,
        zone: *const c_char,
        spare: [u64; 4],
    }
    extern "C" {
        fn tzset();
        fn localtime_r(time: *const c_long, out: *mut Tm) -> *mut Tm;
    }
    let time = c_long::try_from(unix).ok()?;
    let mut tm = Tm { fields: [0; 9], gmtoff: 0, zone: std::ptr::null(), spare: [0; 4] };
    // SAFETY: both pointers are to values that live through the call, and `Tm` is at least as
    // large as the system's `struct tm`.
    let done = unsafe {
        tzset();
        !localtime_r(&time, &mut tm).is_null()
    };
    done.then_some(tm.gmtoff as i64)
}

#[cfg(windows)]
fn offset(unix: i64) -> Option<i64> {
    use std::ffi::c_int;
    // `struct tm` of the C runtime
    #[repr(C)]
    #[derive(Default)]
    struct Tm {
        sec: c_int,
        min: c_int,
        hour: c_int,
        mday: c_int,
        mon: c_int,
        year: c_int,
        rest: [c_int; 3],
    }
    extern "C" {
        // (what `localtime_s` is there, the function SQLite calls: it reads the `TZ` variable
        // of the environment once, and goes by the system's time zone without one)
        fn _localtime64_s(out: *mut Tm, time: *const i64) -> c_int;
    }
    let mut tm = Tm::default();
    // SAFETY: both pointers are to values that live through the call.
    if unsafe { _localtime64_s(&mut tm, &unix) } != 0 {
        return None;
    }
    let time = ((tm.hour as i64 * 60 + tm.min as i64) * 60 + tm.sec as i64) * 1000;
    let l = super::date::from_civil(tm.year as i64 + 1900, tm.mon as i64 + 1, tm.mday as i64, time);
    Some((l - super::date::EPOCH) / 1000 - unix)
}

#[cfg(not(any(unix, windows)))]
fn offset(_: i64) -> Option<i64> {
    None
}
