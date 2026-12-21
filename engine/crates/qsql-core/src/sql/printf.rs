//! `printf()` / `format()` as SQLite has it: the conversions of C, and `%q`, `%Q`, `%w` for
//! texts that go into SQL. The digits of a float are found as SQLite finds them
//! (`sqlite3FpDecode`): at most 16 significant ones (26 with the flag `!`), and zeros after
//! them; `round()` and the text of a REAL use the same digits.

use super::eval::{as_text, err};
use crate::error::Result;
use crate::value::Value;

/// `x[0] + x[1]` times `y + yy`, in two floats (Dekker), as SQLite's `dekkerMul2`.
fn dekker(x: &mut [f64; 2], y: f64, yy: f64) {
    let split = |v: f64| f64::from_bits(v.to_bits() & 0xffff_ffff_fc00_0000);
    let (hx, hy) = (split(x[0]), split(y));
    let (tx, ty) = (x[0] - hx, y - hy);
    let p = hx * hy;
    let q = hx * ty + tx * hy;
    let c = p + q;
    let mut cc = p - c + q + tx * ty;
    cc += x[0] * yy + x[1] * y;
    x[0] = c + cc;
    x[1] = c - x[0];
    x[1] += cc;
}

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
/// `-round` digits behind the point, and to at most `most` (SQLite's `sqlite3FpDecode`).
// (the constants are written as SQLite writes them)
#[allow(clippy::excessive_precision)]
pub fn decode(r: f64, mut round: i32, most: i32) -> Digits {
    let negative = r < 0.0;
    let r = r.abs();
    if r == 0.0 {
        return Digits { negative: false, special: 0, digits: vec![b'0'], point: 1 };
    }
    if r.is_infinite() || r.is_nan() {
        return Digits { negative, special: if r.is_nan() { 2 } else { 1 }, digits: Vec::new(), point: 0 };
    }
    // between 1e17 and 1e19, in two floats for the precision
    let mut rr = [r, 0.0];
    let mut exp = 0;
    if rr[0] > 9.223_372_036_854_774_784e18 {
        while rr[0] > 9.223_372_036_854_774_784e118 {
            exp += 100;
            dekker(&mut rr, 1.0e-100, -1.999_189_980_260_288_361_96e-117);
        }
        while rr[0] > 9.223_372_036_854_774_784e28 {
            exp += 10;
            dekker(&mut rr, 1.0e-10, -3.643_219_731_549_774_157_9e-27);
        }
        while rr[0] > 9.223_372_036_854_774_784e18 {
            exp += 1;
            dekker(&mut rr, 1.0e-01, -5.551_115_123_125_782_702_1e-18);
        }
    } else {
        while rr[0] < 9.223_372_036_854_774_784e-83 {
            exp -= 100;
            dekker(&mut rr, 1.0e+100, -1.590_289_110_975_991_804_6e+83);
        }
        while rr[0] < 9.223_372_036_854_774_784e+07 {
            exp -= 10;
            dekker(&mut rr, 1.0e+10, 0.0);
        }
        while rr[0] < 9.223_372_036_854_774_78e+17 {
            exp -= 1;
            dekker(&mut rr, 1.0e+01, 0.0);
        }
    }
    let v = if rr[1] < 0.0 { (rr[0] as u64).wrapping_sub((-rr[1]) as u64) } else { (rr[0] as u64).wrapping_add(rr[1] as u64) };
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
    if round > 0 && (round < digits.len() as i32 || digits.len() as i32 > most) {
        let round = round.min(most) as usize;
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
    /// `!`: 26 digits in place of 16, and a point with a digit after it.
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
    let mut d = decode(value, round, if how.alt2 { 26 } else { 16 });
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
    let prefix = if d.negative { Some('-') } else { how.prefix };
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

/// A float in at most 15 significant digits, always with a point (`%!.15g`): the text of a
/// REAL in SQLite.
pub fn real_text(f: f64) -> String {
    float_as(f, FloatAs { conversion: 'g', precision: Some(15), alt2: true, ..FloatAs::default() })
}

/// `round(x, digits)` as SQLite computes it: the number written with `%!.*f`, read back.
pub fn round(x: f64, digits: usize) -> f64 {
    let text = float_as(x, FloatAs { conversion: 'f', precision: Some(digits), alt2: true, ..FloatAs::default() });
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

/// The text `printf()` writes; None where it wrote nothing, not even an empty conversion,
/// which SQLite gives as NULL. Widths and precisions count bytes, as in SQLite, unless the
/// flag `!` makes them count characters.
pub fn printf(format: &str, args: &[Value]) -> Result<Option<String>> {
    let f = format.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(f.len() + 32);
    let mut args = args.iter();
    let next_int = |args: &mut std::slice::Iter<'_, Value>| args.next().map_or(0, Value::int);
    let mut i = 0;
    // (a conversion that writes nothing still makes the result a text)
    let mut wrote = false;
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
                let alternate = alternate && magnitude != 0 && matches!(c, b'x' | b'X' | b'o' | b'p');
                let mut precision = precision.unwrap_or(0);
                if zero && precision + (sign.is_some() as usize) < width {
                    precision = width - sign.is_some() as usize;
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
                if alternate {
                    body.extend_from_slice(match c {
                        b'o' => b"0",
                        b'x' => b"0x",
                        _ => b"0X",
                    });
                }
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
                    wrote = true;
                    continue;
                }
                body = one;
                chars_wide = true;
            }
            b'%' => body.push(b'%'),
            b'n' => {
                wrote = true;
                continue;
            }
            // an unknown conversion ends the text, as in SQLite
            _ => break,
        }
        wrote = true;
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
    if out.is_empty() && !wrote {
        return Ok(None);
    }
    Ok(Some(match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions() {
        let p = |f: &str, a: &[Value]| printf(f, a).unwrap().unwrap_or_default();
        assert_eq!(p("%05d|%.2f|%s|%-4s|", &[Value::Int(42), Value::Float(1.23456), Value::from("x"), Value::from("ab")]), "00042|1.23|x|ab  |");
        assert_eq!(p("%,d %+d % d %x %X %o %%", &[Value::Int(-1234567), Value::Int(5), Value::Int(5), Value::Int(255), Value::Int(255), Value::Int(8)]), "-1,234,567 +5  5 ff FF 10 %");
        assert_eq!(p("%q %Q %Q %5c|", &[Value::from("it's"), Value::from("it's"), Value::Null, Value::from("xyz")]), "it''s 'it''s' NULL     x|");
        assert_eq!(p("%e %g %g %g", &[Value::Float(12345.678), Value::Float(0.0001), Value::Float(1e10), Value::Float(1.5)]), "1.234568e+04 0.0001 1e+10 1.5");
        assert_eq!(p("%*d|%-*d|", &[Value::Int(5), Value::Int(42), Value::Int(4), Value::Int(7)]), "   42|7   |");
        assert_eq!(p("%d %s", &[]), "0 ");
        assert_eq!(p("%06.2f|%.0f|%.9s", &[Value::Float(-1.23456), Value::Float(2.5), Value::from("臺灣颱風")]), "-01.23|3|臺灣颱");
        assert_eq!(p("%.20f|%#g|%!.20f|%.0f", &[Value::Float(0.1), Value::Float(1.0), Value::Float(436.81635), Value::Float(9223372036854775807.0)]), "0.10000000000000000000|1.00000|436.81635|9223372036854776000");
        assert_eq!(printf("", &[]).unwrap(), None);
        assert_eq!([real_text(0.1 + 0.2), real_text(1e20), real_text(-1.5e-7), real_text(100.0)], ["0.3", "1.0e+20", "-1.5e-07", "100.0"]);
        assert_eq!([round(436.81635, 4), round(1.0005, 3), round(2.675, 2)], [436.8164, 1.0, 2.67]);
    }
}
