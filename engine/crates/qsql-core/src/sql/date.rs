//! Dates and times as SQLite has them: values are texts (`2024-02-29 12:30:00`), Julian day
//! numbers or Unix timestamps, and `date()`, `time()`, `datetime()`, `julianday()`,
//! `unixepoch()` and `strftime()` read any of them, change them by modifiers (`'+1 month'`,
//! `'start of month'`) and write them.
//!
//! Inside, a time is a whole number of milliseconds since the start of the Julian calendar's
//! day 0 (noon), which is what SQLite computes with, so the results agree to the millisecond.

use crate::value::Value;

/// Milliseconds of a day.
const DAY: i64 = 86_400_000;
/// 1970-01-01 00:00:00 in Julian milliseconds.
pub const EPOCH: i64 = 210_866_760_000_000;
/// 9999-12-31 23:59:59.999: nothing later is a date.
const LAST: i64 = 464_269_060_799_999;
/// 2038-01-18: the machine is asked about no later moment.
const ASKED_UNTIL: i64 = 213_014_145_600_000;

/// A date and a time as they were written, while no modifier has computed them anew: the
/// modifiers that count in months and years, and `start of` and `end of`, go on from them (the
/// 31st of February and a month is the 31st of March), and the seconds are written cut as they
/// stand rather than rounded. What is written in the end is a date there is: SQLite up to 3.53
/// wrote the 30th of February and the hour 24 back as they were, and since 3.55 it does not.
#[derive(Clone, Copy)]
struct Given {
    /// None with a time of day alone: one of 2000-01-01 to `start of` and `end of`.
    date: Option<(i64, i64, i64)>,
    /// The hour, the minute and the seconds with their fraction; None when a time zone
    /// moved it.
    time: Option<(i64, i64, f64)>,
}

/// A time while modifiers are applied.
#[derive(Clone, Copy)]
struct Time {
    /// Julian milliseconds.
    jd: i64,
    /// Given as a bare number: what it counts is not settled until a modifier says so.
    raw: Option<f64>,
    /// `subsec` was asked for.
    subsec: bool,
    /// Whether the time is known to be one in UTC, or the machine's.
    utc: bool,
    local: bool,
    /// By how many days the date ran over the end of its month as it was written or as the
    /// last change of month or year left it (the 31st of January and a month is the 2nd or
    /// 3rd of March): `floor` takes them back.
    over: i64,
    given: Option<Given>,
}

/// The days of a month.
fn month_days(y: i64, m: i64) -> i64 {
    (from_civil(y, m + 1, 1, 0) - from_civil(y, m, 1, 0)) / DAY
}

pub struct Civil {
    pub y: i64,
    pub m: i64,
    pub d: i64,
    pub h: i64,
    pub min: i64,
    /// Milliseconds of the minute.
    pub ms: i64,
}

/// The Julian milliseconds of a date in the Gregorian calendar; the month and the day may lie
/// outside their ranges (the 31st of a month with 30 days is the 1st of the next).
pub fn from_civil(y: i64, m: i64, d: i64, time_ms: i64) -> i64 {
    let (y, m) = (y + (m - 1).div_euclid(12), (m - 1).rem_euclid(12) + 1);
    let (yy, mm) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let a = yy.div_euclid(100);
    let b = 2 - a + a.div_euclid(4);
    let x1 = 36_525 * (yy + 4716) / 100;
    let x2 = 306_001 * (mm + 1) / 10_000;
    // (the day number is a half more than a whole: days start at noon)
    ((x1 + x2 + d + b - 1524) * 2 - 1) * (DAY / 2) + time_ms
}

/// The local time of the moment `jd`, as SQLite works it out, where `ahead` says how far local
/// time is ahead of UTC at a moment counted from 1970. It is asked about moments from 1970 to
/// 2038 only, which is what the C library is sure to know. A moment outside them is asked about
/// as the same day and time of a year from 1997 to 2003 (the one as far from a multiple of four
/// as its own), and the answer is set as many years back again. That can be the 29th of
/// February of a year that has none (1900 is asked about as 2000): the day after the 28th,
/// and the date to write while nothing computes it anew, which comes second.
fn local(jd: i64, ahead: impl Fn(i64) -> i64) -> (i64, Option<(i64, i64, i64)>) {
    if (EPOCH..=ASKED_UNTIL).contains(&jd) {
        return (jd + ahead(jd - EPOCH), None);
    }
    let time = |c: &Civil| (c.h * 60 + c.min) * 60_000 + c.ms;
    let c = to_civil(jd);
    let years = 2000 + c.y % 4 - c.y;
    let there = from_civil(c.y + years, c.m, c.d, time(&c));
    let l = to_civil(there + ahead(there - EPOCH));
    let at = from_civil(l.y - years, l.m, l.d, time(&l));
    let none_such = (l.m, l.d) == (2, 29) && to_civil(at).d != 29;
    (at, none_such.then_some((l.y - years, 2, 29)))
}

pub fn to_civil(jd: i64) -> Civil {
    let z = (jd + DAY / 2).div_euclid(DAY);
    let alpha = (100 * z - 186_721_625).div_euclid(3_652_425);
    let a = z + 1 + alpha - alpha.div_euclid(4);
    let b = a + 1524;
    let c = (100 * b - 12_210).div_euclid(36_525);
    let d = (36_525 * c).div_euclid(100);
    let e = (b - d) * 10_000 / 306_001;
    let day = b - d - 306_001 * e / 10_000;
    let m = if e < 14 { e - 1 } else { e - 13 };
    let y = if m > 2 { c - 4716 } else { c - 4715 };
    let ms = (jd + DAY / 2).rem_euclid(DAY);
    Civil { y, m, d: day, h: ms / 3_600_000, min: ms / 60_000 % 60, ms: ms % 60_000 }
}

thread_local! {
    /// Set when the clock, or the machine's time zone, was asked: what reads them gives
    /// another answer another time, and cannot be part of an index.
    pub static CLOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Now, in Julian milliseconds.
pub fn now() -> i64 {
    CLOCK.with(|c| c.set(true));
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    EPOCH + unix
}

/// `n` digits as a number within a range.
fn digits(s: &str, n: usize, lo: i64, hi: i64) -> Option<(i64, &str)> {
    let head = s.get(..n)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i64 = head.parse().ok()?;
    (lo..=hi).contains(&v).then(|| (v, &s[n..]))
}

/// The spaces SQLite passes over around a date and its time zone.
fn space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}')
}

/// The milliseconds of a time of day written as hours, minutes and seconds (the hour may be
/// 24: the end of the day).
fn day_ms((h, m, s): (i64, i64, f64)) -> i64 {
    h * 3_600_000 + m * 60_000 + (s * 1000.0 + 0.5) as i64
}

/// `HH:MM[:SS[.fff]]`, with an optional time zone (`Z`, `+08:00`) after it: the hour, the
/// minute and the seconds as written (a fraction beyond .999 cut to it, as SQLite does), and
/// the zone's minutes east of UTC (None without one). The hour 24 is the end of the day and
/// nothing after it: `24:00:00`.
fn clock(s: &str) -> Option<((i64, i64, f64), Option<i64>)> {
    let (h, s) = digits(s, 2, 0, 24)?;
    let (m, s) = digits(s.strip_prefix(':')?, 2, 0, 59)?;
    let (mut sec, mut s) = (0.0, s);
    if let Some(rest) = s.strip_prefix(':') {
        let (whole, rest) = digits(rest, 2, 0, 59)?;
        sec = whole as f64;
        s = rest;
        if let Some(frac) = rest.strip_prefix('.').filter(|f| f.starts_with(|c: char| c.is_ascii_digit())) {
            let n = frac.bytes().take_while(u8::is_ascii_digit).count();
            let (mut ms, mut scale) = (0.0f64, 1.0f64);
            for b in frac[..n].bytes() {
                ms = ms * 10.0 + (b - b'0') as f64;
                scale *= 10.0;
            }
            sec += (ms / scale).min(0.999);
            s = &frac[n..];
        }
    }
    if h == 24 && (m, sec) != (0, 0.0) {
        return None;
    }
    let zone = s.trim_start_matches(space);
    if zone.is_empty() {
        return Some(((h, m, sec), None));
    }
    let (sign, rest) = match zone.as_bytes()[0] {
        b'Z' | b'z' => return zone[1..].trim_start_matches(space).is_empty().then_some(((h, m, sec), Some(0))),
        b'+' => (1, &zone[1..]),
        b'-' => (-1, &zone[1..]),
        _ => return None,
    };
    let (zh, rest) = digits(rest, 2, 0, 14)?;
    let (zm, rest) = digits(rest.strip_prefix(':')?, 2, 0, 59)?;
    rest.trim_start_matches(space).is_empty().then_some(((h, m, sec), Some(sign * (zh * 60 + zm))))
}

/// A date, a time or both: the time in Julian milliseconds, what was written (unless a time
/// zone other than UTC was given, or the hour 24 after a date: then it is computed anew),
/// whether there was a time zone, and by how many days the date runs over the end of its month.
fn full(s: &str) -> Option<(i64, Option<Given>, bool, i64)> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let date = digits(body, 4, 0, 9999).and_then(|(y, r)| {
        let (m, r) = digits(r.strip_prefix('-')?, 2, 1, 12)?;
        let (d, r) = digits(r.strip_prefix('-')?, 2, 1, 31)?;
        Some((if neg { -y } else { y }, m, d, r))
    });
    let ((y, m, d), time, zone) = match date {
        Some((y, m, d, rest)) => {
            let rest = rest.trim_start_matches(|c| space(c) || c == 'T');
            let (time, zone) = if rest.is_empty() { (None, None) } else { clock(rest).map(|(t, z)| (Some(t), z))? };
            ((y, m, d), time, zone)
        }
        // a time of day alone is one of 2000-01-01
        None if !neg => {
            let (t, z) = clock(body)?;
            ((2000, 1, 1), Some(t), z)
        }
        None => return None,
    };
    let jd = from_civil(y, m, d, time.map_or(0, day_ms)) - zone.unwrap_or(0) * 60_000;
    // (the hour 24 of a date is the next day from here on, and no date when there is no next)
    if date.is_some() && time.is_some_and(|(h, _, _)| h == 24) {
        return (jd <= LAST).then_some((jd, None, zone.is_some(), 0));
    }
    let given = match (date, zone.unwrap_or(0)) {
        (_, 0) => Some(Given { date: date.map(|_| (y, m, d)), time }),
        // (a time of day that a zone moved is still one of 2000-01-01 to `start of`)
        (None, _) => Some(Given { date: None, time: None }),
        _ => None,
    };
    Some((jd, given, zone.is_some(), if date.is_some() { (d - month_days(y, m)).max(0) } else { 0 }))
}

fn number_of_days(r: f64) -> Option<i64> {
    (0.0..5_373_484.5).contains(&r).then(|| (r * DAY as f64 + 0.5) as i64)
}

impl Time {
    fn current(subsec: bool) -> Time {
        Time { jd: now(), raw: None, subsec, utc: true, local: false, over: 0, given: None }
    }

    /// A time value: `'now'`, a date, a time, both, or a number (a Julian day, unless the
    /// modifier behind it says that it is a Unix timestamp).
    fn parse(v: &Value) -> Option<Time> {
        let number = |r: f64| Some(Time { jd: number_of_days(r).unwrap_or(-1), raw: Some(r), subsec: false, utc: false, local: false, over: 0, given: None });
        match v {
            Value::Int(i) => number(*i as f64),
            Value::Bool(b) => number(*b as i64 as f64),
            Value::Float(f) => number(*f),
            Value::Blob(b) => Time::parse(&Value::Text(String::from_utf8_lossy(b).into_owned())),
            Value::Text(t) => {
                let t = t.trim_end_matches(space);
                if let Some((jd, given, utc, over)) = full(t) {
                    return Some(Time { jd, raw: None, subsec: false, utc, local: false, over, given });
                }
                if t.eq_ignore_ascii_case("now") {
                    return Some(Time::current(false));
                }
                if t.eq_ignore_ascii_case("subsec") || t.eq_ignore_ascii_case("subsecond") {
                    return Some(Time::current(true));
                }
                match crate::value::atof(t.as_bytes()) {
                    (r, 1..) => number(r),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn valid(&self) -> bool {
        (0..=LAST).contains(&self.jd)
    }

    fn civil(&self) -> Civil {
        to_civil(self.jd)
    }

    /// The date as written while it is (the 30th of February stays one), else as computed; a
    /// time of day alone is one of 2000-01-01.
    fn ymd(&self) -> (i64, i64, i64) {
        match self.given {
            Some(Given { date: Some(d), .. }) => d,
            Some(Given { date: None, time: Some(_) }) => (2000, 1, 1),
            _ => {
                let c = self.civil();
                (c.y, c.m, c.d)
            }
        }
    }

    /// The date `start of` and `end of` go on from: a time of day alone that nothing has
    /// computed is one of 2000-01-01 to them, also where a time zone made it another day.
    fn day(&self) -> (i64, i64, i64) {
        match self.given {
            Some(Given { date: None, .. }) => (2000, 1, 1),
            _ => self.ymd(),
        }
    }

    /// The milliseconds of the day, of the time as written while it is (24:00 is the end of
    /// the day).
    fn time_ms(&self) -> i64 {
        match self.given {
            Some(Given { time: Some(t), .. }) => day_ms(t),
            _ => (self.jd + DAY / 2).rem_euclid(DAY),
        }
    }

    /// The fields of the time: as written while they are, else as computed (the seconds with
    /// their fraction).
    fn fields(&self) -> (Civil, f64) {
        let c = self.civil();
        let (y, m, d) = match self.given {
            Some(Given { date: Some(d), .. }) => d,
            _ => (c.y, c.m, c.d),
        };
        let (h, min, s) = match self.given {
            Some(Given { time: Some(t), .. }) => t,
            _ => (c.h, c.min, (c.ms % 60_000) as f64 / 1000.0),
        };
        (Civil { y, m, d, h, min, ms: (s * 1000.0) as i64 }, s)
    }

    /// Apply one modifier; None when it is not one, or takes the time out of range. Words are
    /// matched whole, without spaces around them, as in SQLite.
    fn modify(&mut self, text: &str, first: bool) -> Option<()> {
        let m = text.to_ascii_lowercase();
        let m = m.as_str();
        match m {
            "unixepoch" | "auto" | "julianday" => {
                if m == "auto" && first && self.raw.is_none() {
                    return Some(());
                }
                let r = self.raw.filter(|_| first)?;
                if m == "unixepoch" || (m == "auto" && number_of_days(r).is_none()) {
                    let ms = r * 1000.0 + EPOCH as f64;
                    if !(0.0..=LAST as f64).contains(&ms) {
                        return None;
                    }
                    self.jd = (ms + 0.5) as i64;
                }
                self.raw = None;
                return self.valid().then_some(());
            }
            "subsec" | "subsecond" => {
                self.subsec = true;
                return Some(());
            }
            // these move a time that is not there yet by the machine's offset from UTC
            "localtime" => {
                CLOCK.with(|c| c.set(true));
                // (a number that counts no day has no local time; SQLite goes on from
                // 2000-01-01 there)
                if !self.valid() {
                    return None;
                }
                if !self.local {
                    let (jd, date) = local(self.jd, super::zone::offset_ms);
                    self.jd = jd;
                    self.given = date.map(|d| Given { date: Some(d), time: None });
                    (self.local, self.utc) = (true, false);
                }
                return self.valid().then_some(());
            }
            "utc" if self.utc => return Some(()),
            "utc" => {
                CLOCK.with(|c| c.set(true));
                (self.local, self.utc, self.given, self.over) = (false, true, None, 0);
                // the moment whose local time this is, looked for as SQLite does: a guess is
                // set right by what its own local time is off, four times at the most (an hour
                // that summer time leaves out has no such moment)
                let (mut guess, mut off) = (self.jd, 0);
                for _ in 0..4 {
                    guess -= off;
                    if !(0..=LAST).contains(&guess) {
                        return None;
                    }
                    let (there, _) = local(guess, super::zone::offset_ms);
                    // (a local time after the year 9999 is no time to SQLite, and it finds
                    // none from there)
                    if there > LAST {
                        return None;
                    }
                    off = there - self.jd;
                    if off == 0 {
                        break;
                    }
                }
                self.jd = guess;
                return self.valid().then_some(());
            }
            "ceiling" => {
                (self.over, self.given) = (0, None);
                return Some(());
            }
            "floor" => {
                self.given = None;
                self.jd -= self.over * DAY;
                self.over = 0;
                return Some(());
            }
            _ => {}
        }
        // A step that needs the date (start of, weekday, months and years) refuses a time out
        // of range; one that only adds to the time (seconds to days, HH:MM) does not, and
        // the steps after it may bring the time back, as in SQLite. What stands at the end
        // is checked by `of`.
        let in_range = self.valid();
        // (a number that is no day, and that no 'unixepoch' has read as seconds, is no time)
        if !in_range && (self.raw.is_some() || m.starts_with("start of ") || m.starts_with("end of ") || m.starts_with("weekday ")) {
            return None;
        }
        self.raw = None;
        let (start, end) = (m.strip_prefix("start of "), m.strip_prefix("end of "));
        if let Some(what) = start.or(end) {
            // (the date as it stands, at midnight or at the last millisecond before the next:
            // one written as the 30th of February stays one, and its month is February)
            let (y, mo, d) = self.day();
            let (mo, d) = match (what, end.is_some()) {
                ("day", _) => (mo, d),
                ("month", false) => (mo, 1),
                ("month", true) => (mo, month_days(y, mo)),
                ("year", false) => (1, 1),
                ("year", true) => (12, 31),
                _ => return None,
            };
            // (the days a change of month ran over are forgotten with the day they were of)
            if what != "day" {
                self.over = 0;
            }
            let time = if end.is_some() { (23, 59, 59.999) } else { (0, 0, 0.0) };
            self.given = Some(Given { date: Some((y, mo, d)), time: Some(time) });
            self.jd = from_civil(y, mo, d, if end.is_some() { DAY - 1 } else { 0 });
            return Some(());
        }
        if let Some(day) = m.strip_prefix("weekday ") {
            // the next day of the week that is this one, or with a - anywhere in the number
            // the last one that was (today, if it is today)
            let (r, code) = crate::value::atof(day.as_bytes());
            if code <= 0 || r.abs() >= 7.0 || r.fract() != 0.0 {
                return None;
            }
            (self.given, self.over) = (None, 0);
            let today = (self.jd + DAY * 3 / 2).div_euclid(DAY) % 7;
            let wanted = r.abs() as i64;
            self.jd += if day.contains('-') { -(today - wanted).rem_euclid(7) } else { (wanted - today).rem_euclid(7) } * DAY;
            return Some(());
        }
        let b = m.as_bytes();
        if !matches!(b.first()?, b'+' | b'-' | b'0'..=b'9') {
            return None;
        }
        let sign = if b[0] == b'-' { -1 } else { 1 };
        // the number: up to a space or a colon, or the - after a year of 4 or 5 digits
        let mut n = 1;
        while n < b.len() && b[n] != b':' && !space(b[n] as char) {
            if b[n] == b'-' && (n == 5 || n == 6) && b[1..n].iter().all(u8::is_ascii_digit) {
                break;
            }
            n += 1;
        }
        let (r, code) = crate::value::atof(&b[..n]);
        if code <= 0 {
            return None;
        }
        let (y0, mo0, d0) = if in_range { self.ymd() } else { (0, 1, 1) };
        let time = if in_range { self.time_ms() } else { 0 };
        self.given = None;
        if b.get(n) == Some(&b'-') {
            // [+-]YYYY-MM-DD [HH:MM[:SS]]: that much more or less
            if !matches!(b[0], b'+' | b'-') || !in_range {
                return None;
            }
            let (y, rest) = digits(&m[1..], n - 1, 0, 99_999)?;
            let (mo, rest) = digits(rest.strip_prefix('-')?, 2, 0, 11)?;
            let (d, rest) = digits(rest.strip_prefix('-')?, 2, 0, 30)?;
            let shift = match rest.strip_prefix(space) {
                _ if rest.is_empty() => 0,
                // (a time, and no time zone behind it)
                Some(t) => day_ms(clock(t).filter(|(_, zone)| zone.is_none())?.0),
                None => return None,
            };
            let (y, mo) = (y0 + sign * y, mo0 + sign * mo);
            self.over = (d0 - month_days(y + (mo - 1).div_euclid(12), (mo - 1).rem_euclid(12) + 1)).max(0);
            self.jd = from_civil(y, mo, d0, time) + sign * (d * DAY + shift);
            return self.valid().then_some(());
        }
        if b.get(n) == Some(&b':') {
            // [+-]HH:MM[:SS[.fff]]: that much more or less, up to 24:00, and no time zone
            let (t, _) = clock(m.trim_start_matches(['+', '-'])).filter(|(_, zone)| zone.is_none())?;
            self.jd += sign * day_ms(t);
            self.over = 0;
            return Some(());
        }
        // NNN units
        let unit = m[n..].trim_start_matches(space);
        if !(3..=10).contains(&unit.len()) {
            return None;
        }
        let unit = unit.strip_suffix('s').unwrap_or(unit);
        self.over = 0;
        let half = if r < 0.0 { -0.5 } else { 0.5 };
        let whole = r.trunc();
        // years and months count in the calendar, and what is left of them in days
        let (months, per) = match unit {
            "month" if r.abs() < 176_546.0 => (whole as i64, 30.0),
            "year" if r.abs() < 14_713.0 => (whole as i64 * 12, 365.0),
            _ => {
                let (unit_ms, limit) = match unit {
                    "second" => (1000.0, 4.6427e14),
                    "minute" => (60_000.0, 7.7379e12),
                    "hour" => (3_600_000.0, 1.2897e11),
                    "day" => (DAY as f64, 5_373_485.0),
                    _ => return None,
                };
                if r.abs() >= limit {
                    return None;
                }
                self.jd += (r * unit_ms + half) as i64;
                return Some(());
            }
        };
        if !in_range {
            return None;
        }
        self.over = (d0 - month_days(y0 + (mo0 + months - 1).div_euclid(12), (mo0 + months - 1).rem_euclid(12) + 1)).max(0);
        self.jd = from_civil(y0, mo0 + months, d0, time);
        let rest = (r - whole) * per * DAY as f64;
        if rest != 0.0 {
            self.jd += (rest + half) as i64;
        }
        self.valid().then_some(())
    }

    /// The time the arguments of a date function describe: a time value and its modifiers (no
    /// argument: now).
    fn of(args: &[Value]) -> Option<Time> {
        let Some((v, modifiers)) = args.split_first() else {
            return Some(Time::current(false));
        };
        let mut t = Time::parse(v)?;
        for (i, m) in modifiers.iter().enumerate() {
            let m = match m {
                Value::Null | Value::Vector(_) => return None,
                m => super::eval::as_text(m)?,
            };
            t.modify(&m, i == 0)?;
        }
        // (a date past the end of its month is written as the day it is, and the hour 24 of
        // a time alone as the start of the next day)
        if let Some(g) = &mut t.given {
            if g.date.is_some_and(|(_, _, d)| d > 28) {
                g.date = None;
            }
            if g.time.is_some_and(|(h, _, _)| h == 24) {
                g.time = None;
            }
        }
        t.valid().then_some(t)
    }
}

/// What a date function returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Date,
    Time,
    DateTime,
    JulianDay,
    UnixEpoch,
}

/// The seconds of a time: cut to whole ones, or with `subsec` rounded to milliseconds.
fn seconds(s: f64, subsec: bool) -> String {
    if subsec {
        let ms = (1000.0 * s + 0.5) as i64;
        format!("{:02}.{:03}", ms / 1000, ms % 1000)
    } else {
        format!("{:02}", s as i64)
    }
}

/// A float as SQLite's printf() writes it (the seconds of `%f`, the day number of `%J`).
fn printed(format: &str, f: f64) -> String {
    super::printf::printf(format, &[Value::Float(f)]).unwrap_or_default()
}

/// The date functions. What cannot be read as a time, and NULL, give NULL.
pub fn call(kind: Kind, args: &[Value]) -> Value {
    let Some(t) = Time::of(args) else { return Value::Null };
    let (c, s) = t.fields();
    let date = || if c.y < 0 { format!("-{:04}-{:02}-{:02}", -c.y, c.m, c.d) } else { format!("{:04}-{:02}-{:02}", c.y, c.m, c.d) };
    let time = || format!("{:02}:{:02}:{}", c.h, c.min, seconds(s, t.subsec));
    match kind {
        Kind::Date => Value::Text(date()),
        Kind::Time => Value::Text(time()),
        Kind::DateTime => Value::Text(format!("{} {}", date(), time())),
        Kind::JulianDay => Value::Float(t.jd as f64 / DAY as f64),
        Kind::UnixEpoch if t.subsec => Value::Float((t.jd - EPOCH) as f64 / 1000.0),
        Kind::UnixEpoch => Value::Int((t.jd - EPOCH).div_euclid(1000)),
    }
}

/// The ISO 8601 year and week of a date.
fn iso_week(jd: i64) -> (i64, i64) {
    let days = (jd + DAY / 2).div_euclid(DAY);
    // the Thursday of the same week decides
    let monday = days.rem_euclid(7);
    let thursday = days - monday + 3;
    let at = |day: i64| day * DAY - DAY / 2;
    let c = to_civil(at(thursday));
    let first = (from_civil(c.y, 1, 1, 0) + DAY / 2).div_euclid(DAY);
    (c.y, (thursday - first) / 7 + 1)
}

/// `strftime(format, time, modifiers...)`; None for a format this does not know.
pub fn strftime(format: &str, args: &[Value]) -> Option<Value> {
    let Some(t) = Time::of(args) else { return Some(Value::Null) };
    let (c, s) = t.fields();
    // (a year before the year 1 has its sign before its four digits, as date() writes it)
    let year = |y: i64| if y < 0 { format!("-{:04}", -y) } else { format!("{y:04}") };
    let day_of_year = || (from_civil(c.y, c.m, c.d, 0) - from_civil(c.y, 1, 1, 0)) / DAY + 1;
    let weekday = (t.jd + DAY * 3 / 2).div_euclid(DAY) % 7;
    let hour12 = (c.h + 11) % 12 + 1;
    let mut out = String::with_capacity(format.len() + 16);
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let piece = match chars.next()? {
            'd' => format!("{:02}", c.d),
            'e' => format!("{:2}", c.d),
            'f' => printed("%06.3f", s.min(59.999)),
            'F' => format!("{}-{:02}-{:02}", year(c.y), c.m, c.d),
            'G' => year(iso_week(t.jd).0),
            // (the last two digits, whatever the sign: 13 for the year -4713)
            'g' => format!("{:02}", iso_week(t.jd).0.abs() % 100),
            'V' => format!("{:02}", iso_week(t.jd).1),
            'H' => format!("{:02}", c.h),
            'k' => format!("{:2}", c.h),
            'I' => format!("{hour12:02}"),
            'l' => format!("{hour12:2}"),
            'j' => format!("{:03}", day_of_year()),
            'J' => printed("%.16g", t.jd as f64 / DAY as f64),
            'm' => format!("{:02}", c.m),
            'M' => format!("{:02}", c.min),
            'p' => (if c.h >= 12 { "PM" } else { "AM" }).to_string(),
            'P' => (if c.h >= 12 { "pm" } else { "am" }).to_string(),
            'R' => format!("{:02}:{:02}", c.h, c.min),
            's' if t.subsec => printed("%.3f", (t.jd - EPOCH) as f64 / 1000.0),
            's' => (t.jd - EPOCH).div_euclid(1000).to_string(),
            'S' => format!("{:02}", s as i64),
            'T' => format!("{:02}:{:02}:{:02}", c.h, c.min, s as i64),
            'u' => (if weekday == 0 { 7 } else { weekday }).to_string(),
            'w' => weekday.to_string(),
            // the week of the year, its first day being a Sunday (U) or a Monday (W)
            'U' => format!("{:02}", (day_of_year() + 6 - weekday) / 7),
            'W' => format!("{:02}", (day_of_year() + 6 - (weekday + 6) % 7) / 7),
            'Y' => year(c.y),
            '%' => "%".to_string(),
            _ => return None,
        };
        out.push_str(&piece);
    }
    Some(Value::Text(out))
}

/// `timediff(a, b)`: what has to be added to `b` to reach `a`, as `+YYYY-MM-DD HH:MM:SS.SSS`.
pub fn timediff(a: &Value, b: &Value) -> Value {
    let (Some(x), Some(y)) = (Time::of(std::slice::from_ref(a)), Time::of(std::slice::from_ref(b))) else { return Value::Null };
    let (sign, late, early) = if x.jd >= y.jd { ('+', x, y) } else { ('-', y, x) };
    let (l, e) = (late.civil(), early.civil());
    let time = (early.jd + DAY / 2).rem_euclid(DAY);
    // whole months, then what is left in days and time
    let mut months = (l.y - e.y) * 12 + l.m - e.m;
    let after = |n: i64| if sign == '+' { from_civil(e.y, e.m + n, e.d, time) } else { early.jd };
    let mut rest;
    if sign == '+' {
        while after(months) > late.jd {
            months -= 1;
        }
        rest = late.jd - after(months);
    } else {
        // counted back from the later one
        let ltime = (late.jd + DAY / 2).rem_euclid(DAY);
        while from_civil(l.y, l.m - months, l.d, ltime) < early.jd {
            months -= 1;
        }
        rest = from_civil(l.y, l.m - months, l.d, ltime) - early.jd;
    }
    let days = rest / DAY;
    rest %= DAY;
    Value::Text(format!("{sign}{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}", months / 12, months % 12, days, rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(kind: Kind, args: &[&str]) -> String {
        match call(kind, &args.iter().map(|a| Value::from(*a)).collect::<Vec<_>>()) {
            Value::Text(t) => t,
            Value::Null => "NULL".into(),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn a_far_year_is_asked_about_as_a_year_near_2000() {
        // a time zone an hour ahead of UTC in the July of 2001 and two in that of 1997, and
        // with UTC the rest of the time
        let july = |y| from_civil(y, 7, 1, 0)..from_civil(y, 8, 1, 0);
        let ahead = |unix_ms: i64| match unix_ms + EPOCH {
            jd if july(2001).contains(&jd) => 3_600_000,
            jd if july(1997).contains(&jd) => 7_200_000,
            _ => 0,
        };
        let noon = 12 * 3_600_000;
        // (1945 and 2041 are one year after a multiple of four, as 2001 is; a year before the
        // year 0 counts from the multiple of four after it: -4711 is three before one, as 1997)
        for (y, hours) in [(2001, 1), (2002, 0), (1997, 2), (1945, 1), (1946, 0), (1601, 1), (801, 1), (2041, 1), (2042, 0), (9997, 1), (-4711, 2), (-4712, 0), (-3, 2)] {
            let at = from_civil(y, 7, 15, noon);
            assert_eq!(local(at, ahead), (at + hours * 3_600_000, None), "the July of {y}");
            let at = from_civil(y, 1, 15, noon);
            assert_eq!(local(at, ahead), (at, None), "the January of {y}");
        }
        // what comes back is set back by years, not by days: the hours that end a year
        let east = |_: i64| 8 * 3_600_000;
        assert_eq!(local(from_civil(1899, 12, 31, 20 * 3_600_000), east), (from_civil(1900, 1, 1, 4 * 3_600_000), None));
        // and so the first of March of 1900 comes out a day late west of UTC, as in SQLite: 2000
        // has a 29th of February to go back to, and 1900 has none
        let west = |_: i64| -5 * 3_600_000;
        assert_eq!(local(from_civil(1900, 3, 1, 0), west), (from_civil(1900, 3, 1, 19 * 3_600_000), Some((1900, 2, 29))));
        assert_eq!(local(from_civil(1900, 2, 28, 20 * 3_600_000), east), (from_civil(1900, 3, 1, 4 * 3_600_000), Some((1900, 2, 29))));
        assert_eq!(local(from_civil(1904, 3, 1, 0), west), (from_civil(1904, 2, 29, 19 * 3_600_000), None));
    }

    #[test]
    fn calendar_round_trips() {
        // every day from the year -4712 on
        let mut jd = DAY / 2;
        let mut last = to_civil(jd);
        while jd < LAST - DAY {
            let c = to_civil(jd);
            assert_eq!(from_civil(c.y, c.m, c.d, 0), jd);
            assert!((c.y, c.m, c.d) >= (last.y, last.m, last.d));
            last = c;
            jd += DAY * 13;
        }
        assert_eq!(from_civil(1970, 1, 1, 0), EPOCH);
        assert_eq!(from_civil(9999, 12, 31, DAY - 1), LAST);
    }

    #[test]
    fn modifiers() {
        assert_eq!(d(Kind::Date, &["2024-01-31", "+1 month"]), "2024-03-02");
        assert_eq!(d(Kind::Date, &["2024-03-15", "start of month", "-1 day"]), "2024-02-29");
        assert_eq!(d(Kind::DateTime, &["2024-02-29 12:30:00", "+1 year", "-30 minutes"]), "2025-03-01 12:00:00");
        assert_eq!(d(Kind::Time, &["10:00", "+90 minutes"]), "11:30:00");
        assert_eq!(d(Kind::Date, &["2024-05-15", "weekday 0"]), "2024-05-19");
        assert_eq!(d(Kind::DateTime, &["2024-01-01T10:00:00+08:00"]), "2024-01-01 02:00:00");
        assert_eq!(d(Kind::Date, &["2024-13-01"]), "NULL");
        assert_eq!(d(Kind::Date, &["hello"]), "NULL");
        assert_eq!(d(Kind::Date, &["2024-01-01", "sideways"]), "NULL");
        assert_eq!(call(Kind::DateTime, &[Value::Int(1_704_067_200), Value::from("unixepoch")]), Value::from("2024-01-01 00:00:00"));
        assert_eq!(call(Kind::UnixEpoch, &[Value::from("2024-01-01")]), Value::Int(1_704_067_200));
        assert_eq!(call(Kind::JulianDay, &[Value::from("2000-01-01 12:00")]), Value::Float(2_451_545.0));
        assert_eq!(iso_week(from_civil(2021, 1, 3, 0)), (2020, 53));
        assert_eq!(timediff(&Value::from("2024-03-01"), &Value::from("2023-12-31")), Value::from("+0000-01-30 00:00:00.000"));
    }
}
