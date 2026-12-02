//! Lexical analysis. `zh_tw` is the default analyzer: NFKC (full-width to half-width), case
//! folding, OpenCC s2twp so simplified and mainland forms meet Taiwan forms, a few extra variant
//! folds, then script-aware tokenization. Asking for an analyzer that does not exist is an error.
//!
//! The write path analyzes every chunk, so the work is arranged to cost little per character
//! (E9): the characters that NFKC and case folding leave alone or map one to one (ASCII, the
//! CJK ideographs, the usual CJK and full-width punctuation) are folded directly and only the
//! runs around other characters go through the general Unicode algorithms; conversion and
//! tokenization work on one buffer of characters; a chunk's distinct terms are counted without
//! a string per token. The result is, character for character, what the first implementation
//! produced (kept in the tests as the reference).

mod opencc;
mod tokenize;

use std::cell::RefCell;
use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization;

use crate::error::{Error, Result};

pub use tokenize::is_cjk;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Analyzer {
    /// Default for Traditional Chinese (Taiwan) text.
    ZhTw,
    /// NFKC, case folding and tokenization only; no script conversion. A reference point.
    CjkBigram,
}

pub const ANALYZERS: &[&str] = &["zh_tw", "cjk_bigram"];

/// Variant pairs that OpenCC keeps apart but searchers expect to match.
fn fold_extra(c: char) -> char {
    match c {
        '臺' => '台',
        _ => c,
    }
}

fn converter() -> &'static opencc::Converter {
    static C: OnceLock<opencc::Converter> = OnceLock::new();
    C.get_or_init(opencc::Converter::s2twp)
}

/// What NFKC followed by lowercasing makes of `c`, for the characters where that is one
/// character whatever stands next to it: `c` has no decomposition (or a known single one), is
/// a starter, and never combines with the character before it. None for every other
/// character.
#[inline]
fn fast(c: char) -> Option<char> {
    let u = c as u32;
    if u < 0x80 {
        return Some((u as u8).to_ascii_lowercase() as char);
    }
    match u {
        // CJK unified ideographs and extension A
        0x4E00..=0x9FFF | 0x3400..=0x4DBF => Some(c),
        // 、。〈〉《》「」『』【】〔〕 — ‘ ’ “ ” ·
        0x3001 | 0x3002 | 0x3008..=0x3011 | 0x3014 | 0x3015 | 0x2014 | 0x2018 | 0x2019 | 0x201C | 0x201D | 0x00B7 => Some(c),
        // the ideographic space
        0x3000 => Some(' '),
        // full-width ASCII
        0xFF01..=0xFF5E => Some(((u - 0xFEE0) as u8).to_ascii_lowercase() as char),
        _ => None,
    }
}

/// NFKC and lowercase of `text` into `out`. A character is folded directly when it and the
/// character after it are both `fast` (so nothing can combine with it); the other runs take
/// the general path. False when the text holds a capital sigma, whose lowercase depends on
/// the letters around it: the caller then takes the general path for the whole text.
fn fold(text: &str, out: &mut Vec<char>) -> bool {
    out.clear();
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next_fast = chars.peek().is_none_or(|&(_, d)| fast(d).is_some());
        if let (Some(f), true) = (fast(c), next_fast) {
            out.push(f);
            continue;
        }
        // a run for the general path: this character and every one after it that is not fast
        let mut end = text.len();
        while let Some(&(j, d)) = chars.peek() {
            if fast(d).is_some() {
                end = j;
                break;
            }
            chars.next();
        }
        let run: String = text[i..end].nfkc().collect();
        if run.contains('Σ') {
            return false;
        }
        out.extend(run.to_lowercase().chars());
    }
    true
}

/// A chunk's distinct terms with their frequencies, in order of first occurrence, and its
/// length in tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TermCounts {
    bytes: String,
    /// Where each term ends in `bytes`.
    ends: Vec<u32>,
    tf: Vec<u32>,
    /// Tokens in the text, repeats included.
    pub tokens: u32,
}

impl TermCounts {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, u32)> + '_ {
        let mut start = 0usize;
        self.ends.iter().zip(&self.tf).map(move |(&end, &tf)| {
            let term = &self.bytes[start..end as usize];
            start = end as usize;
            (term, tf)
        })
    }

    fn push(&mut self, term: &[char], tf: u32) {
        self.bytes.extend(term.iter());
        self.ends.push(self.bytes.len() as u32);
        self.tf.push(tf);
    }

    /// From (term, frequency) pairs, for tests.
    pub fn from_pairs(pairs: &[(String, u32)], tokens: u32) -> Self {
        let mut t = TermCounts { tokens, ..TermCounts::default() };
        for (term, tf) in pairs {
            t.bytes.push_str(term);
            t.ends.push(t.bytes.len() as u32);
            t.tf.push(*tf);
        }
        t
    }
}

/// Working space of one thread's analyses.
#[derive(Default)]
struct Scratch {
    text: Vec<char>,
    other: Vec<char>,
    tokens: Vec<(u32, u32)>,
    /// Open addressing over `distinct`: an index plus one, 0 for an empty place.
    table: Vec<u32>,
    /// (first character, characters, frequency) of each distinct term.
    distinct: Vec<(u32, u32, u32)>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

impl Analyzer {
    pub fn by_name(name: &str) -> Result<Self> {
        match name {
            "zh_tw" => Ok(Analyzer::ZhTw),
            "cjk_bigram" => Ok(Analyzer::CjkBigram),
            _ => Err(Error::UnknownAnalyzer(name.to_string())),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Analyzer::ZhTw => "zh_tw",
            Analyzer::CjkBigram => "cjk_bigram",
        }
    }

    /// The normalized text as characters in `out`; `scratch` is working space.
    fn normalize_into(&self, text: &str, out: &mut Vec<char>, scratch: &mut Vec<char>) {
        if !fold(text, out) {
            out.clear();
            out.extend(text.nfkc().collect::<String>().to_lowercase().chars());
        }
        if let Analyzer::ZhTw = self {
            converter().convert(out, scratch);
            for c in out.iter_mut() {
                *c = fold_extra(*c);
            }
        }
    }

    pub fn normalize(&self, text: &str) -> String {
        SCRATCH.with(|s| {
            let s = &mut *s.borrow_mut();
            self.normalize_into(text, &mut s.text, &mut s.other);
            s.text.iter().collect()
        })
    }

    pub fn analyze(&self, text: &str) -> Vec<String> {
        SCRATCH.with(|s| {
            let s = &mut *s.borrow_mut();
            self.normalize_into(text, &mut s.text, &mut s.other);
            s.tokens.clear();
            tokenize::ranges(&s.text, &mut s.tokens);
            s.tokens.iter().map(|&(start, len)| s.text[start as usize..(start + len) as usize].iter().collect()).collect()
        })
    }

    /// The distinct terms of `text` and how often each occurs. A term longer than `max_term`
    /// bytes is cut there (at a character) before it is counted.
    pub fn count(&self, text: &str, max_term: usize) -> TermCounts {
        SCRATCH.with(|s| {
            let Scratch { text: chars, other, tokens, table, distinct } = &mut *s.borrow_mut();
            self.normalize_into(text, chars, other);
            tokens.clear();
            tokenize::ranges(chars, tokens);
            let places = (tokens.len() * 2).next_power_of_two().max(16);
            table.clear();
            table.resize(places, 0);
            distinct.clear();
            for &(start, len) in tokens.iter() {
                let (start, mut len) = (start as usize, len as usize);
                if len * 4 > max_term {
                    // only then can it be longer than the limit in bytes
                    let (mut bytes, mut keep) = (0, 0);
                    for c in &chars[start..start + len] {
                        if bytes + c.len_utf8() > max_term {
                            break;
                        }
                        bytes += c.len_utf8();
                        keep += 1;
                    }
                    len = keep;
                }
                let term = &chars[start..start + len];
                let mut at = crate::hash::chars(term) as usize & (places - 1);
                loop {
                    match table[at] {
                        0 => {
                            distinct.push((start as u32, len as u32, 1));
                            table[at] = distinct.len() as u32;
                            break;
                        }
                        d => {
                            let e = &mut distinct[d as usize - 1];
                            if chars[e.0 as usize..(e.0 + e.1) as usize] == *term {
                                e.2 += 1;
                                break;
                            }
                        }
                    }
                    at = (at + 1) & (places - 1);
                }
            }
            let mut out = TermCounts { bytes: String::with_capacity(distinct.len() * 6), ends: Vec::with_capacity(distinct.len()), tf: Vec::with_capacity(distinct.len()), tokens: tokens.len() as u32 };
            for &(start, len, tf) in distinct.iter() {
                out.push(&chars[start as usize..(start + len) as usize], tf);
            }
            out
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(doc: &str, query: &str) -> bool {
        let a = Analyzer::ZhTw;
        let terms = a.analyze(doc);
        a.analyze(query).iter().any(|q| terms.contains(q))
    }

    #[test]
    fn spec_z2_cases_match() {
        // spec AT-6 Z2: the document must be found by the query
        let cases = [
            ("明天放颱風假，學校停課一天", "颱風"),
            ("今年所得稅申報期限延長", "稅"),
            ("國立臺灣大學位於臺北市", "台灣"),
            ("這套軟體支援雲端同步", "软件"),
            ("這裡的風景很美", "這裏"),
            ("這裏的風景很美", "這裡"),
            ("他穿著一件灰色外套", "穿着"),
            ("玉山主峰海拔將近四千公尺", "主峯"),
            ("產品型號ABC123已經停產", "ＡＢＣ１２３"),
            ("產品型號ＡＢＣ１２３已經停產", "ABC123"),
            ("iPhone15電池續航力測試結果", "iPhone15電池"),
            ("依民法第184條規定負損害賠償責任", "第184條"),
            ("依民法第 184 條規定負損害賠償責任", "第 184 條"),
            ("台積電股票代號2330今日收盤上漲", "2330"),
            ("新款顯示卡RTX 4090效能測試", "RTX 4090"),
            ("呼叫 snake_case_name 函式取得結果", "snake_case_name"),
            ("呼叫snake_case_name函式取得結果", "snake_case_name"),
            ("使用 pandas.merge 合併兩個資料表", "pandas.merge"),
        ];
        for (doc, query) in cases {
            assert!(matches(doc, query), "{query} should match {doc}");
        }
    }

    #[test]
    fn identifiers_keep_the_whole_and_the_parts() {
        let t = Analyzer::ZhTw.analyze("iPhone15電池 snake_case_name");
        for want in ["iphone15", "iphone", "15", "電", "池", "電池", "snake_case_name", "snake", "case", "name"] {
            assert!(t.iter().any(|x| x == want), "missing {want} in {t:?}");
        }
    }

    #[test]
    fn punctuation_only_gives_no_terms_and_unknown_analyzer_fails() {
        assert!(Analyzer::ZhTw.analyze("！？。…（）").is_empty());
        assert!(matches!(Analyzer::by_name("nosuch"), Err(Error::UnknownAnalyzer(_))));
    }

    #[test]
    fn typhoon_and_stage_stay_apart() {
        // 颱風 (typhoon) must not be folded onto 台風 (stage presence); simplified 台风 is a typhoon
        let a = Analyzer::ZhTw;
        assert!(!a.analyze("他的台風很穩").iter().any(|t| t == "颱風"));
        assert!(a.analyze("台风登陆").iter().any(|t| t == "颱風"));
    }

    // ---- the analyzer as it was first written, and that the faster one agrees with it ----

    fn reference_converter() -> &'static opencc::reference::Converter {
        static C: OnceLock<opencc::reference::Converter> = OnceLock::new();
        C.get_or_init(opencc::reference::Converter::s2twp)
    }

    fn reference_normalize(a: Analyzer, text: &str) -> String {
        let s = text.nfkc().collect::<String>().to_lowercase();
        match a {
            Analyzer::ZhTw => reference_converter().convert(&s).chars().map(fold_extra).collect(),
            Analyzer::CjkBigram => s,
        }
    }

    fn reference_analyze(a: Analyzer, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        tokenize::reference::tokenize(&reference_normalize(a, text), &mut out);
        out
    }

    /// The first implementation's term counts: a map of strings, sorted.
    fn reference_count(a: Analyzer, text: &str, max_term: usize) -> (Vec<(String, u32)>, u32) {
        let tokens = reference_analyze(a, text);
        let n = tokens.len() as u32;
        let mut counts: std::collections::HashMap<String, u32> = Default::default();
        for mut t in tokens {
            if t.len() > max_term {
                t.truncate(t.floor_char_boundary(max_term));
            }
            *counts.entry(t).or_insert(0) += 1;
        }
        let mut terms: Vec<(String, u32)> = counts.into_iter().collect();
        terms.sort();
        (terms, n)
    }

    fn agree(text: &str) {
        for a in [Analyzer::ZhTw, Analyzer::CjkBigram] {
            assert_eq!(a.normalize(text), reference_normalize(a, text), "normalize {text:?}");
            assert_eq!(a.analyze(text), reference_analyze(a, text), "analyze {text:?}");
            for max_term in [1024, 7] {
                let got = a.count(text, max_term);
                let mut terms: Vec<(String, u32)> = got.iter().map(|(t, tf)| (t.to_string(), tf)).collect();
                // first occurrence order: every term once
                let mut seen = std::collections::HashSet::new();
                assert!(terms.iter().all(|(t, _)| seen.insert(t.clone())), "a term twice in {text:?}");
                terms.sort();
                assert_eq!((terms, got.tokens), reference_count(a, text, max_term), "count {text:?} cut at {max_term}");
            }
        }
    }

    #[test]
    fn every_directly_folded_character_folds_as_the_general_path_does() {
        let mut n = 0;
        for u in 0..=0x10FFFFu32 {
            let Some(c) = char::from_u32(u) else { continue };
            if let Some(f) = fast(c) {
                n += 1;
                let general = c.to_string().nfkc().collect::<String>().to_lowercase();
                assert_eq!(general, f.to_string(), "U+{u:04X}");
                // and it never combines with a character before it
                for before in ['a', 'e', 'か', 'ᄀ', '가', '中', 'σ'] {
                    let pair: String = [before, c].iter().collect();
                    let together = pair.nfkc().collect::<String>();
                    let apart = before.to_string().nfkc().chain(c.to_string().nfkc()).collect::<String>();
                    assert_eq!(together, apart, "U+{u:04X} after {before}");
                }
            }
        }
        assert!(n > 27_000, "{n} characters folded directly");
    }

    #[test]
    fn the_fast_analysis_agrees_with_the_first_implementation() {
        for text in [
            "",
            "明天放颱風假，學校停課一天。",
            "這套软件支援云端同步；台风登陆、这里的风景",
            "國立臺灣大學（ＮＴＵ）位於臺北市　羅斯福路",
            "iPhone15電池 snake_case_name pandas.merge RTX-4090 v1.2.3",
            "ΑΣ ΟΔΟΣ Σίσυφος ΣΑΣ aΣb Σ",
            "ϹΑϹ 𝚺 İstanbul ǅ ﬁne ½ ㎏ ｶﾞ ｱ",
            "e\u{301}cole A\u{30A}ngstro\u{308}m か\u{3099} ᄀ\u{1161}\u{11A8} 가\u{11A8}",
            "Ａ\u{301}Ｂ ｅ\u{301} 中\u{301}文 。\u{3099}",
            "㊙️ 🇹🇼 👍🏽 … ‥ ⋯ 〜 ～",
            "豈 更 車 賈 滑 串 句 龜 龜 契 金 喇 奈",
        ] {
            agree(text);
        }
        // random texts over characters that take every path
        let pool: Vec<char> = "abcXYZ019 _.-,;!ＡＺａｚ０９，。、「」（）　中文台臺湾灣风風软體件这裡裏着著峰峯颱發发头頭髮后後里干乾幹ΣσςΑαϹ𝚺İı\u{301}\u{308}\u{30A}\u{3099}\u{309A}かがカｶﾞᄀ\u{1161}\u{11A8}가각ﬁ½㎏…‥豈龜🙂\u{200D}\u{FE0F}ǅß"
            .chars()
            .collect();
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        let mut rand = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..30_000 {
            let len = (rand() % 24) as usize;
            let text: String = (0..len).map(|_| pool[(rand() % pool.len() as u64) as usize]).collect();
            agree(&text);
        }
        // a term longer than the limit
        agree(&format!("{} {}", "長".repeat(10), "x".repeat(3000)));
        agree(&"ü".repeat(700));
    }

    /// Every line of a real corpus (QSQL_TEST_CORPUS: a JSONL file with a "text" field per
    /// line), when one is given:
    ///     QSQL_TEST_CORPUS=... cargo test --release -p qsql-core --lib corpus -- --ignored
    #[test]
    #[ignore]
    fn the_fast_analysis_agrees_on_a_corpus() {
        use std::io::BufRead;
        let path = std::env::var("QSQL_TEST_CORPUS").expect("QSQL_TEST_CORPUS");
        let mut n = 0;
        for line in std::io::BufReader::new(std::fs::File::open(path).unwrap()).lines() {
            let v: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            agree(v["text"].as_str().unwrap_or(""));
            agree(v["title"].as_str().unwrap_or(""));
            n += 1;
        }
        println!("{n} lines agree");
    }
}
