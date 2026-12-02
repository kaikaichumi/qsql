//! Script-aware tokenization of normalized text.
//!
//! CJK runs produce every character and every adjacent pair, so one- and two-character queries
//! match without a dictionary. Letter/digit runs, joined by `_`, `.` or `-` between two such
//! characters, produce the whole run (identifiers, model numbers, code) plus its parts split at
//! joiners and at letter-digit boundaries ("iphone15" -> iphone15, iphone, 15).
//!
//! Every token is a piece of the text, so the tokenizer returns ranges of characters and
//! allocates nothing per token.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Cjk,
    Word,
    Joiner,
    Other,
}

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF       // Hiragana, Katakana
        | 0x3100..=0x312F     // Bopomofo
        | 0x31A0..=0x31BF     // Bopomofo extended
        | 0x3400..=0x4DBF     // CJK extension A
        | 0x4E00..=0x9FFF     // CJK unified ideographs
        | 0xAC00..=0xD7AF     // Hangul syllables
        | 0xF900..=0xFAFF     // CJK compatibility ideographs
        | 0x20000..=0x323AF)  // CJK extensions B-H
}

#[inline]
fn class(c: char) -> Class {
    if is_cjk(c) {
        Class::Cjk
    } else if c.is_alphanumeric() {
        Class::Word
    } else if matches!(c, '_' | '.' | '-') {
        Class::Joiner
    } else {
        Class::Other
    }
}

/// The tokens of `chars`, in order, as (first character, characters).
pub fn ranges(chars: &[char], out: &mut Vec<(u32, u32)>) {
    let mut i = 0;
    while i < chars.len() {
        match class(chars[i]) {
            Class::Cjk => {
                let start = i;
                while i < chars.len() && class(chars[i]) == Class::Cjk {
                    i += 1;
                }
                for j in start..i {
                    out.push((j as u32, 1));
                    if j + 1 < i {
                        out.push((j as u32, 2));
                    }
                }
            }
            Class::Word => {
                let start = i;
                while i < chars.len() {
                    match class(chars[i]) {
                        Class::Word => i += 1,
                        Class::Joiner if i + 1 < chars.len() && class(chars[i + 1]) == Class::Word => i += 1,
                        _ => break,
                    }
                }
                word(chars, start, i, out);
            }
            Class::Joiner | Class::Other => i += 1,
        }
    }
}

/// The run `chars[start..end]` whole and, when it has several, its parts.
fn word(chars: &[char], start: usize, end: usize, out: &mut Vec<(u32, u32)>) {
    out.push((start as u32, (end - start) as u32));
    let whole = out.len();
    let mut from: Option<usize> = None;
    let mut prev_digit: Option<bool> = None;
    for (i, &c) in chars.iter().enumerate().take(end).skip(start) {
        if class(c) == Class::Joiner {
            if let Some(f) = from.take() {
                out.push((f as u32, (i - f) as u32));
            }
            prev_digit = None;
            continue;
        }
        let digit = c.is_numeric();
        if prev_digit.is_some_and(|p| p != digit) {
            if let Some(f) = from.take() {
                out.push((f as u32, (i - f) as u32));
            }
        }
        from.get_or_insert(i);
        prev_digit = Some(digit);
    }
    if let Some(f) = from {
        out.push((f as u32, (end - f) as u32));
    }
    if out.len() - whole <= 1 {
        // one part: it is the run itself
        out.truncate(whole);
    }
}

/// The tokenizer as it was first written (a string per token): what `ranges` must agree with.
#[cfg(test)]
pub mod reference {
    use super::{class, Class};

    pub fn tokenize(text: &str, out: &mut Vec<String>) {
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match class(chars[i]) {
                Class::Cjk => {
                    let start = i;
                    while i < chars.len() && class(chars[i]) == Class::Cjk {
                        i += 1;
                    }
                    let run = &chars[start..i];
                    for (j, c) in run.iter().enumerate() {
                        out.push(c.to_string());
                        if j + 1 < run.len() {
                            out.push([*c, run[j + 1]].iter().collect());
                        }
                    }
                }
                Class::Word => {
                    let start = i;
                    while i < chars.len() {
                        match class(chars[i]) {
                            Class::Word => i += 1,
                            Class::Joiner if i + 1 < chars.len() && class(chars[i + 1]) == Class::Word => i += 1,
                            _ => break,
                        }
                    }
                    word(&chars[start..i], out);
                }
                Class::Joiner | Class::Other => i += 1,
            }
        }
    }

    fn word(run: &[char], out: &mut Vec<String>) {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut prev_digit: Option<bool> = None;
        for &c in run {
            if class(c) == Class::Joiner {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
                prev_digit = None;
                continue;
            }
            let digit = c.is_numeric();
            if prev_digit.is_some_and(|p| p != digit) && !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            cur.push(c);
            prev_digit = Some(digit);
        }
        if !cur.is_empty() {
            parts.push(cur);
        }
        out.push(run.iter().collect());
        if parts.len() > 1 {
            out.extend(parts);
        }
    }
}
