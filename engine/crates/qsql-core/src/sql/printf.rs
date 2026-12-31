//! `printf()` / `format()` as SQLite has it: the conversions of C, `%q`, `%Q`, `%w` for texts
//! that go into SQL, and `%j`, `%J` for texts that go into JSON. The digits of a float are found as SQLite finds them
//! (`sqlite3FpDecode`): at most 16 significant ones (20 with the flag `!`), and zeros after
//! them; `round()` and the text of a REAL use the same digits.

use super::eval::{as_text, err};
use crate::fp::{from_decimal, to_decimal};
use crate::error::Result;
use crate::value::Value;

/// The decimal digits of a float.
pub struct Digits {
    pub negative: bool,
    /// 0, or 1 for an infinity and 2 for NaN.
    pub special: u8,
    /// The significant digits, without zeros at the end ("0" for zero).
    pub digits: Vec<u8>,
    /// Where the point goes: the number is 0.DIGITS times 10^point.
    pub point: i32,
}

/// The digits of `r` rounded to `round` significant digits, or for `round` of 0 and less to
/// `-round` digits behind the point, and to at most `most` (SQLite's `sqlite3FpDecode`, as it
/// is since 3.53: 18 digits of the float are found, and what is asked for is rounded from
/// them, so that a digit may be one more than the float's own digits say). 17 digits are the
/// ones a float is read back from: where the 18 end in 99 or in 000, and the float is read
/// back from what stands before them, only that much is given (0.1 and not
/// 0.10000000000000001).
pub fn decode(r: f64, mut round: i32, most: i32) -> Digits {
    let negative = r < 0.0;
    let r = r.abs();
    if r == 0.0 {
        return Digits { negative: false, special: 0, digits: vec![b'0'], point: 1 };
    }
    if r.is_infinite() || r.is_nan() {
        return Digits { negative, special: if r.is_nan() { 2 } else { 1 }, digits: Vec::new(), point: 0 };
    }
    // the float as 64 bits with the highest set, times a power of two
    let bits = r.to_bits();
    let (fraction, exponent) = (bits & 0x000f_ffff_ffff_ffff, ((bits >> 52) & 0x7ff) as i32);
    let (m, e) = match exponent {
        0 => (fraction << fraction.leading_zeros(), -1074 - fraction.leading_zeros() as i32),
        _ => (fraction << 11 | 1 << 63, exponent - 1086),
    };
    let (v, exp) = to_decimal(m, e, if round <= 0 || round >= 16 { 18 } else { round + 3 });
    let mut digits = v.to_string().into_bytes();
    let mut point = digits.len() as i32 + exp;
    if round <= 0 {
        round = point - round;
        if round == 0 && digits[0] >= b'5' {
            round = 1;
            digits.insert(0, b'0');
            point += 1;
        }
    }
    let n = digits.len() as i32;
    if round > 0 && (round < n || n > most) {
        let mut round = round.min(most) as usize;
        if round == 17 {
            let whole = |z: &[u8]| z.iter().fold(0u64, |v, d| v * 10 + (d - b'0') as u64);
            let back = |v: u64, kept: usize| r == from_decimal(v, exp + n - kept as i32);
            if digits[14..16] == *b"99" {
                let kept = digits[..14].iter().rposition(|d| *d != b'9').map_or(0, |at| at + 1);
                if back(if kept == 0 { 1 } else { whole(&digits[..kept]) + 1 }, kept) {
                    round = kept + 1;
                }
            } else if point >= n || digits[13..16] == *b"000" {
                let kept = digits[..13].iter().rposition(|d| *d != b'0').map_or(0, |at| at + 1);
                if back(whole(&digits[..kept]), kept) {
                    round = kept + 1;
                }
            }
        }
        let up = digits[round] >= b'5';
        digits.truncate(round);
        if up {
            let mut j = round;
            loop {
                if j == 0 {
                    digits.insert(0, b'1');
                    point += 1;
                    break;
                }
                j -= 1;
                if digits[j] < b'9' {
                    digits[j] += 1;
                    break;
                }
                digits[j] = b'0';
            }
        }
    }
    while digits.len() > 1 && digits.last() == Some(&b'0') {
        digits.pop();
    }
    Digits { negative, special: 0, digits, point }
}

/// How a float is written: SQLite's `%f`, `%e` and `%g` with their flags.
#[derive(Clone, Copy, Default)]
struct FloatAs {
    /// 'f', 'e', 'g' (or 'E', 'G').
    conversion: char,
    precision: Option<usize>,
    /// `#`: `%g` keeps its zeros at the end.
    alternate: bool,
    /// `!`: 20 digits in place of 16, and a point with a digit after it.
    alt2: bool,
    /// `+` or ` ` before a number that is not negative.
    prefix: Option<char>,
    thousands: bool,
    /// `0` with a width: zeros between the sign and the digits.
    zeros: Option<usize>,
}

fn float_as(value: f64, how: FloatAs) -> String {
    let upper = how.conversion.is_ascii_uppercase();
    let mut kind = how.conversion.to_ascii_lowercase();
    let mut precision = how.precision.unwrap_or(6).min(100_000) as i32;
    let round = match kind {
        'f' => -precision,
        'g' => {
            if precision == 0 {
                precision = 1;
            }
            precision
        }
        _ => precision + 1,
    };
    let mut d = decode(value, round, if how.alt2 { 20 } else { 16 });
    if d.special == 2 {
        return (if how.zeros.is_some() { "null" } else { "NaN" }).into();
    }
    if d.special == 1 {
        if how.zeros.is_some() {
            // (a nine followed by a thousand zeros, as SQLite writes an infinity with 0)
            d.digits = vec![b'9'];
            d.point = 1000;
        } else {
            return match (d.negative, how.prefix) {
                (true, _) => "-Inf".into(),
                (false, Some(p)) => format!("{p}Inf"),
                (false, None) => "Inf".into(),
            };
        }
    }
    // (`%#f` of a negative number of which only zeros are written has no sign)
    let zero = how.alternate && how.prefix.is_none() && kind == 'f' && d.point <= round;
    let prefix = if d.negative && !zero { Some('-') } else { how.prefix };
    let exp = d.point - 1;
    if kind == 'g' && precision > 0 {
        precision -= 1;
    }
    let trim = if kind == 'g' {
        if exp < -4 || exp > precision {
            kind = 'e';
        } else {
            precision -= exp;
            kind = 'f';
        }
        !how.alternate
    } else {
        how.alt2
    };
    let mut e2 = if kind == 'e' { 0 } else { d.point - 1 };
    let mut out = String::with_capacity(e2.max(0) as usize + precision as usize + 16);
    if let Some(p) = prefix {
        out.push(p);
    }
    let mut digits = d.digits.iter().map(|b| *b as char);
    if e2 < 0 {
        out.push('0');
    } else {
        while e2 >= 0 {
            out.push(digits.next().unwrap_or('0'));
            if how.thousands && e2 % 3 == 0 && e2 > 1 {
                out.push(',');
            }
            e2 -= 1;
        }
    }
    let point = precision > 0 || how.alternate || how.alt2;
    if point {
        out.push('.');
    }
    e2 += 1;
    while e2 < 0 && precision > 0 {
        out.push('0');
        precision -= 1;
        e2 += 1;
    }
    while precision > 0 {
        out.push(digits.next().unwrap_or('0'));
        precision -= 1;
    }
    if trim && point {
        while out.ends_with('0') {
            out.pop();
        }
        if out.ends_with('.') {
            if how.alt2 {
                out.push('0');
            } else {
                out.pop();
            }
        }
    }
    if kind == 'e' {
        let exp = d.point - 1;
        out.push(if upper { 'E' } else { 'e' });
        out.push(if exp < 0 { '-' } else { '+' });
        let exp = exp.abs();
        if exp >= 100 {
            out.push((b'0' + (exp / 100) as u8) as char);
        }
        out.push((b'0' + (exp / 10 % 10) as u8) as char);
        out.push((b'0' + (exp % 10) as u8) as char);
    }
    if let Some(width) = how.zeros {
        if out.len() < width {
            let at = prefix.is_some() as usize;
            out.insert_str(at, &"0".repeat(width - out.len()));
        }
    }
    out
}

/// The text of a REAL in SQLite, always with a point (`%!.17g`): the fewest digits the float
/// is read back from where they are 15 or fewer, and 17 otherwise. (SQLite up to 3.49 wrote
/// 15 digits whatever they read back as.)
pub fn real_text(f: f64) -> String {
    float_as(f, FloatAs { conversion: 'g', precision: Some(17), alt2: true, ..FloatAs::default() })
}

/// `round(x, digits)` as SQLite computes it: the number written with `%#!.*f`, read back
/// (so what rounds to zero is 0.0 and never -0.0).
pub fn round(x: f64, digits: usize) -> f64 {
    let text = float_as(x, FloatAs { conversion: 'f', precision: Some(digits), alternate: true, alt2: true, ..FloatAs::default() });
    crate::value::atof(text.as_bytes()).0
}

/// The English ordinal suffix of `%r`.
fn ordinal(n: u64) -> &'static str {
    match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    }
}

/// The text `printf()` writes: a text also where it wrote nothing (SQLite up to 3.53 gave NULL
/// for a format without anything in it). Widths and precisions count bytes, as in SQLite,
/// unless the flag `!` makes them count characters.
pub fn printf(format: &str, args: &[Value]) -> Result<String> {
    let f = format.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(f.len() + 32);
    let mut args = args.iter();
    let next_int = |args: &mut std::slice::Iter<'_, Value>| args.next().map_or(0, Value::int);
    let mut i = 0;
    while i < f.len() {
        // (a format ends at a NUL, as a C string does)
        if f[i] == 0 {
            break;
        }
        if f[i] != b'%' {
            let start = i;
            while i < f.len() && f[i] != b'%' && f[i] != 0 {
                i += 1;
            }
            out.extend_from_slice(&f[start..i]);
            continue;
        }
        i += 1;
        if i >= f.len() {
            out.push(b'%');
            break;
        }
        let (mut left, mut prefix, mut alternate, mut alt2, mut zero, mut thousands) = (false, None, false, false, false, false);
        let (mut width, mut precision): (usize, Option<usize>) = (0, None);
        // the flags, the width and the precision, in SQLite's order of reading them
        let mut c = f[i];
        loop {
            match c {
                b'-' => left = true,
                b'+' => prefix = Some('+'),
                b' ' => prefix = Some(' '),
                b'#' => alternate = true,
                b'!' => alt2 = true,
                b'0' => zero = true,
                b',' => thousands = true,
                b'l' => {
                    i += 1;
                    if i < f.len() && f[i] == b'l' {
                        i += 1;
                    }
                    c = f.get(i).copied().unwrap_or(0);
                    break;
                }
                b'1'..=b'9' => {
                    let mut w: u64 = 0;
                    while i < f.len() && f[i].is_ascii_digit() {
                        w = (w * 10 + (f[i] - b'0') as u64) & 0xFFFF_FFFF;
                        i += 1;
                    }
                    width = (w & 0x7fff_ffff) as usize;
                    c = f.get(i).copied().unwrap_or(0);
                    if c != b'.' && c != b'l' {
                        break;
                    }
                    continue;
                }
                b'*' => {
                    // (taken as a C int, as SQLite takes it)
                    let w = next_int(&mut args) as i32;
                    if w < 0 {
                        left = true;
                    }
                    width = if w == i32::MIN { 0 } else { w.unsigned_abs() as usize };
                    i += 1;
                    c = f.get(i).copied().unwrap_or(0);
                    if c != b'.' && c != b'l' {
                        break;
                    }
                    continue;
                }
                b'.' => {
                    i += 1;
                    if f.get(i) == Some(&b'*') {
                        let p = next_int(&mut args) as i32;
                        precision = if p < 0 { (p > i32::MIN).then(|| p.unsigned_abs() as usize) } else { Some(p as usize) };
                        i += 1;
                    } else {
                        let mut p: u64 = 0;
                        while i < f.len() && f[i].is_ascii_digit() {
                            p = (p * 10 + (f[i] - b'0') as u64) & 0xFFFF_FFFF;
                            i += 1;
                        }
                        precision = Some((p & 0x7fff_ffff) as usize);
                    }
                    c = f.get(i).copied().unwrap_or(0);
                    if c == b'l' {
                        continue;
                    }
                    break;
                }
                _ => break,
            }
            i += 1;
            match f.get(i) {
                Some(&n) if n != 0 => c = n,
                _ => {
                    c = 0;
                    break;
                }
            }
        }
        i += 1;
        if width > 10_000_000 || precision.is_some_and(|p| p > 10_000_000) {
            return Err(err("string or blob too big"));
        }
        // the text of the conversion; the width is applied to it below
        let mut body: Vec<u8> = Vec::new();
        // (texts and characters count their width in characters with `!`)
        let mut chars_wide = false;
        match c {
            b'd' | b'i' | b'u' | b'x' | b'X' | b'o' | b'p' | b'r' => {
                let v = next_int(&mut args);
                let (radix, upper, signed) = match c {
                    b'x' => (16, false, false),
                    b'X' | b'p' => (16, true, false),
                    b'o' => (8, false, false),
                    b'u' => (10, false, false),
                    _ => (10, false, true),
                };
                let (mut magnitude, sign) = if signed && v < 0 { (v.unsigned_abs(), Some('-')) } else if signed { (v as u64, prefix) } else { (v as u64, None) };
                let thousands = thousands && matches!(c, b'd' | b'i' | b'u');
                // what `#` puts before the digits of a number that is not 0
                let before: &[u8] = match c {
                    _ if !alternate || magnitude == 0 => b"",
                    b'o' => b"0",
                    b'x' | b'p' => b"0x",
                    b'X' => b"0X",
                    _ => b"",
                };
                // the zeros of `0` fill the width, which the sign and what `#` writes are part
                // of (SQLite up to 3.53 left the latter out, and wrote two characters more);
                // and the digits of `%r` are counted with the two letters behind them
                let taken = sign.is_some() as usize + before.len();
                let mut precision = precision.unwrap_or(0);
                if zero && precision + taken < width {
                    precision = width - taken;
                }
                if c == b'r' {
                    precision = precision.saturating_sub(2);
                }
                let n = magnitude;
                let mut digits = Vec::new();
                loop {
                    let d = (magnitude % radix) as u8;
                    digits.push(match d {
                        0..=9 => b'0' + d,
                        _ if upper => b'A' + d - 10,
                        _ => b'a' + d - 10,
                    });
                    magnitude /= radix;
                    if magnitude == 0 {
                        break;
                    }
                }
                while digits.len() < precision {
                    digits.push(b'0');
                }
                digits.reverse();
                if c == b'r' {
                    digits.extend_from_slice(ordinal(n).as_bytes());
                }
                if thousands {
                    let len = digits.len();
                    let mut grouped = Vec::with_capacity(len + len / 3);
                    for (k, d) in digits.iter().enumerate() {
                        if k > 0 && (len - k) % 3 == 0 {
                            grouped.push(b',');
                        }
                        grouped.push(*d);
                    }
                    digits = grouped;
                }
                if let Some(s) = sign {
                    body.push(s as u8);
                }
                body.extend_from_slice(before);
                body.extend_from_slice(&digits);
            }
            b'f' | b'e' | b'E' | b'g' | b'G' => {
                let v = args.next().map_or(0.0, Value::real);
                let how = FloatAs { conversion: c as char, precision, alternate, alt2, prefix, thousands, zeros: (zero && !left).then_some(width) };
                body = float_as(v, how).into_bytes();
            }
            b's' | b'z' => {
                let text = args.next().map(as_text).unwrap_or_default().unwrap_or_default();
                let bytes = text.as_bytes();
                // (a text ends at a NUL here)
                let bytes = &bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())];
                let len = match precision {
                    Some(p) if alt2 => bytes.iter().enumerate().filter(|(_, b)| (**b & 0xc0) != 0x80).nth(p).map_or(bytes.len(), |(k, _)| k),
                    Some(p) => p.min(bytes.len()),
                    None => bytes.len(),
                };
                body.extend_from_slice(&bytes[..len]);
                chars_wide = alt2;
            }
            b'q' | b'Q' | b'w' => {
                let quote = if c == b'w' { b'"' } else { b'\'' };
                let arg = args.next().filter(|v| !v.is_null()).map(as_text);
                let text: std::borrow::Cow<'_, str> = match &arg {
                    Some(Some(t)) => t.clone(),
                    _ if c == b'Q' => "NULL".into(),
                    _ => "(NULL)".into(),
                };
                let quoted = c == b'Q' && arg.is_some();
                let bytes = text.as_bytes();
                let mut end = 0;
                let mut left_over = precision.map_or(usize::MAX, |p| p);
                while end < bytes.len() && bytes[end] != 0 && left_over > 0 {
                    if alt2 && bytes[end] & 0xc0 == 0xc0 {
                        while end + 1 < bytes.len() && bytes[end + 1] & 0xc0 == 0x80 {
                            end += 1;
                        }
                    }
                    end += 1;
                    left_over -= 1;
                }
                if quoted {
                    body.push(quote);
                }
                for &b in &bytes[..end] {
                    body.push(b);
                    if b == quote {
                        body.push(b);
                    }
                }
                if quoted {
                    body.push(quote);
                }
                chars_wide = alt2;
            }
            // a text as it stands inside a JSON string, and with `J` the string itself, or
            // `null` for NULL; the precision counts what is read, not what is written
            b'j' | b'J' => {
                let arg = args.next().filter(|v| !v.is_null()).map(as_text);
                match &arg {
                    Some(Some(text)) => {
                        let bytes = text.as_bytes();
                        let mut end = 0;
                        let mut left_over = precision.unwrap_or(usize::MAX);
                        while end < bytes.len() && bytes[end] != 0 && left_over > 0 {
                            if alt2 && bytes[end] & 0xc0 == 0xc0 {
                                while end + 1 < bytes.len() && bytes[end + 1] & 0xc0 == 0x80 {
                                    end += 1;
                                }
                            }
                            end += 1;
                            left_over -= 1;
                        }
                        if c == b'J' {
                            body.push(b'"');
                        }
                        for &b in &bytes[..end] {
                            match b {
                                b'"' | b'\\' => body.extend_from_slice(&[b'\\', b]),
                                b'\n' => body.extend_from_slice(b"\\n"),
                                b'\t' => body.extend_from_slice(b"\\t"),
                                b'\r' => body.extend_from_slice(b"\\r"),
                                8 => body.extend_from_slice(b"\\b"),
                                12 => body.extend_from_slice(b"\\f"),
                                0..=31 => body.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
                                _ => body.push(b),
                            }
                        }
                        if c == b'J' {
                            body.push(b'"');
                        }
                    }
                    _ if c == b'J' => body.extend_from_slice(b"null"),
                    _ => {}
                }
                chars_wide = alt2;
            }
            b'c' => {
                let text = args.next().map(as_text).unwrap_or_default().unwrap_or_default();
                let one: Vec<u8> = match text.chars().next() {
                    Some(ch) => ch.to_string().into_bytes(),
                    None => vec![0],
                };
                let times = precision.unwrap_or(1).max(1);
                if times > 1 {
                    // (what fills a width goes before the first one, as in SQLite)
                    let width_left = width.saturating_sub(times - 1);
                    if width_left > 1 && !left {
                        out.extend(std::iter::repeat_n(b' ', width_left - 1));
                    }
                    for _ in 0..times {
                        out.extend_from_slice(&one);
                    }
                    if width_left > 1 && left {
                        out.extend(std::iter::repeat_n(b' ', width_left - 1));
                    }
                    continue;
                }
                body = one;
                chars_wide = true;
            }
            b'%' => body.push(b'%'),
            b'n' => continue,
            // an unknown conversion ends the text, as in SQLite
            _ => break,
        }
        if chars_wide {
            width += body.iter().filter(|b| (**b & 0xc0) == 0x80).count();
        }
        let pad = width.saturating_sub(body.len());
        if !left {
            out.extend(std::iter::repeat_n(b' ', pad));
        }
        out.extend_from_slice(&body);
        if left {
            out.extend(std::iter::repeat_n(b' ', pad));
        }
        if out.len() > 1_000_000_000 {
            return Err(err("string or blob too big"));
        }
    }
    Ok(match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions() {
        let p = |f: &str, a: &[Value]| printf(f, a).unwrap();
        assert_eq!(p("%05d|%.2f|%s|%-4s|", &[Value::Int(42), Value::Float(1.23456), Value::from("x"), Value::from("ab")]), "00042|1.23|x|ab  |");
        assert_eq!(p("%,d %+d % d %x %X %o %%", &[Value::Int(-1234567), Value::Int(5), Value::Int(5), Value::Int(255), Value::Int(255), Value::Int(8)]), "-1,234,567 +5  5 ff FF 10 %");
        assert_eq!(p("%q %Q %Q %5c|", &[Value::from("it's"), Value::from("it's"), Value::Null, Value::from("xyz")]), "it''s 'it''s' NULL     x|");
        assert_eq!(p("%e %g %g %g", &[Value::Float(12345.678), Value::Float(0.0001), Value::Float(1e10), Value::Float(1.5)]), "1.234568e+04 0.0001 1e+10 1.5");
        assert_eq!(p("%*d|%-*d|", &[Value::Int(5), Value::Int(42), Value::Int(4), Value::Int(7)]), "   42|7   |");
        assert_eq!(p("%d %s", &[]), "0 ");
        assert_eq!(p("%06.2f|%.0f|%.9s", &[Value::Float(-1.23456), Value::Float(2.5), Value::from("臺灣颱風")]), "-01.23|3|臺灣颱");
        assert_eq!(p("%.20f|%#g|%!.20f|%.0f", &[Value::Float(0.1), Value::Float(1.0), Value::Float(436.81635), Value::Float(9223372036854775807.0)]), "0.10000000000000000000|1.00000|436.81635|9223372036854776000");
        assert_eq!(p("", &[]), "");
        assert_eq!(p("%#06x|%#05o|%#06p|%06r|%.5r", &[Value::Int(255), Value::Int(8), Value::Int(255), Value::Int(3), Value::Int(3)]), "0x00ff|00010|0x00FF|0003rd|003rd");
        assert_eq!(p("%j|%J|%J|%.2j|%6J|", &[Value::from("a\"b\n\u{1}"), Value::from("a\\b"), Value::Null, Value::from("\"\"\""), Value::from("é")]), "a\\\"b\\n\\u0001|\"a\\\\b\"|null|\\\"\\\"|  \"é\"|");
        assert_eq!([real_text(0.1 + 0.2), real_text(1e20), real_text(-1.5e-7), real_text(100.0)], ["0.30000000000000004", "1.0e+20", "-1.5e-07", "100.0"]);
        assert_eq!([real_text(0.1), real_text(1e17), real_text(1e16), real_text(123456789012345678.0)], ["0.1", "1.0e+17", "10000000000000000.0", "1.2345678901234568e+17"]);
        assert_eq!([round(436.81635, 4), round(1.0005, 3), round(2.675, 2)], [436.8164, 1.0, 2.67]);
        assert!(round(-0.004, 2).is_sign_positive() && round(-0.005, 2) == -0.01);
        assert_eq!(p("%#.2f|%#.0f|%#+.2f|%#.2f|%.2f|%#.2e", &[Value::Float(-0.004), Value::Float(-0.4), Value::Float(-0.004), Value::Float(-0.005), Value::Float(-0.004), Value::Float(-0.004)]), "0.00|0.|-0.00|-0.01|-0.00|-4.00e-03");
    }
}
