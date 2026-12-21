//! The machine's time zone, asked of the operating system: how far local time is ahead of UTC
//! at a given moment (daylight saving time counted).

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
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn SystemTimeToTzSpecificLocalTime(zone: *const u8, utc: *const SystemTime, local: *mut SystemTime) -> i32;
    }
    let c = super::date::to_civil(unix * 1000 + super::date::EPOCH);
    let utc = SystemTime { year: u16::try_from(c.y).ok()?, month: c.m as u16, day_of_week: 0, day: c.d as u16, hour: c.h as u16, minute: c.min as u16, second: (c.ms / 1000) as u16, ms: 0 };
    let mut local = SystemTime::default();
    // SAFETY: the zone may be null (the machine's own); the other two live through the call.
    if unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0 {
        return None;
    }
    let l = super::date::from_civil(local.year as i64, local.month as i64, local.day as i64, ((local.hour as i64 * 60 + local.minute as i64) * 60 + local.second as i64) * 1000);
    Some((l - super::date::EPOCH) / 1000 - unix)
}

#[cfg(not(any(unix, windows)))]
fn offset(_: i64) -> Option<i64> {
    None
}
