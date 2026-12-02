//! OpenCC conversion (Simplified → Traditional with Taiwan phrases and variants), used to fold
//! documents and queries onto one written form before matching. It is never applied to stored
//! text. Dictionaries come from OpenCC (Apache-2.0); see data/opencc/LICENSE.

use crate::hash::FastMap;

/// Forward longest-match dictionary, stored as a trie. The edges out of the root for the
/// characters of the basic plane are a table (one read decides that nothing starts at a
/// character, which is the usual case); the others share one hash map.
pub struct Dict {
    /// The node after each character below U+10000 from the root; 0 for none.
    root: Vec<u32>,
    /// Every other edge: (node, character) -> node.
    edges: FastMap<u64, u32>,
    /// Per node: the index of its output plus one (0 for none).
    values: Vec<u32>,
    /// Per node: whether edges leave it.
    inner: Vec<bool>,
    outputs: Vec<Vec<char>>,
}

const TABLE: usize = 0x10000;

fn edge(node: u32, ch: char) -> u64 {
    (node as u64) << 32 | ch as u64
}

impl Dict {
    /// Build from OpenCC text dictionaries ("key<TAB>value [value...]"); on duplicate keys the
    /// earlier source wins, matching OpenCC dictionary groups.
    pub fn from_sources(sources: &[&str]) -> Self {
        let mut d = Dict { root: vec![0; TABLE], edges: FastMap::default(), values: vec![0], inner: vec![false], outputs: Vec::new() };
        for src in sources {
            for line in src.lines() {
                let Some((key, values)) = line.split_once('\t') else { continue };
                let Some(first) = values.split(' ').next() else { continue };
                if !key.is_empty() && !first.is_empty() {
                    d.insert(key, first);
                }
            }
        }
        d
    }

    #[inline]
    fn child(&self, node: u32, ch: char) -> u32 {
        if node == 0 && (ch as usize) < TABLE {
            return self.root[ch as usize];
        }
        self.edges.get(&edge(node, ch)).copied().unwrap_or(0)
    }

    fn insert(&mut self, key: &str, value: &str) {
        let mut node = 0u32;
        for ch in key.chars() {
            let next = self.child(node, ch);
            node = if next != 0 {
                next
            } else {
                let next = self.values.len() as u32;
                self.values.push(0);
                self.inner.push(false);
                if node == 0 && (ch as usize) < TABLE {
                    self.root[ch as usize] = next;
                } else {
                    self.edges.insert(edge(node, ch), next);
                }
                self.inner[node as usize] = true;
                next
            };
        }
        if self.values[node as usize] == 0 {
            self.outputs.push(value.chars().collect());
            self.values[node as usize] = self.outputs.len() as u32;
        }
    }

    /// Replace every longest match in `input`, from left to right; `out` receives the result.
    pub fn convert(&self, input: &[char], out: &mut Vec<char>) {
        out.clear();
        let mut i = 0;
        while i < input.len() {
            let mut node = self.child(0, input[i]);
            if node == 0 {
                out.push(input[i]);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut best = (self.values[node as usize], j);
            while self.inner[node as usize] && j < input.len() {
                let next = self.child(node, input[j]);
                if next == 0 {
                    break;
                }
                node = next;
                j += 1;
                if self.values[node as usize] != 0 {
                    best = (self.values[node as usize], j);
                }
            }
            match best {
                (0, _) => {
                    out.push(input[i]);
                    i += 1;
                }
                (v, end) => {
                    out.extend_from_slice(&self.outputs[v as usize - 1]);
                    i = end;
                }
            }
        }
    }
}

/// The OpenCC `s2twp` chain: ST phrases+characters, then Taiwan phrases, then Taiwan variants.
pub struct Converter {
    stages: Vec<Dict>,
}

impl Converter {
    pub fn s2twp() -> Self {
        Converter {
            stages: vec![
                Dict::from_sources(&[
                    include_str!("../../data/opencc/STPhrases.txt"),
                    include_str!("../../data/opencc/STCharacters.txt"),
                ]),
                Dict::from_sources(&[include_str!("../../data/opencc/TWPhrases.txt")]),
                Dict::from_sources(&[
                    include_str!("../../data/opencc/TWVariantsPhrases.txt"),
                    include_str!("../../data/opencc/TWVariants.txt"),
                ]),
            ],
        }
    }

    /// Convert `text` in place; `scratch` is working space.
    pub fn convert(&self, text: &mut Vec<char>, scratch: &mut Vec<char>) {
        for d in &self.stages {
            d.convert(text, scratch);
            std::mem::swap(text, scratch);
        }
    }
}

/// The dictionary as it was first written (one hash map of edges, strings in and out): what
/// the faster one must agree with.
#[cfg(test)]
pub mod reference {
    use std::collections::HashMap;

    pub struct Dict {
        edges: HashMap<(u32, char), u32>,
        values: Vec<Option<u32>>,
        outputs: Vec<String>,
    }

    impl Dict {
        pub fn from_sources(sources: &[&str]) -> Self {
            let mut d = Dict { edges: HashMap::new(), values: vec![None], outputs: Vec::new() };
            for src in sources {
                for line in src.lines() {
                    let Some((key, values)) = line.split_once('\t') else { continue };
                    let Some(first) = values.split(' ').next() else { continue };
                    if !key.is_empty() && !first.is_empty() {
                        d.insert(key, first);
                    }
                }
            }
            d
        }

        fn insert(&mut self, key: &str, value: &str) {
            let mut node = 0u32;
            for ch in key.chars() {
                node = match self.edges.get(&(node, ch)) {
                    Some(&next) => next,
                    None => {
                        let next = self.values.len() as u32;
                        self.values.push(None);
                        self.edges.insert((node, ch), next);
                        next
                    }
                };
            }
            if self.values[node as usize].is_none() {
                self.values[node as usize] = Some(self.outputs.len() as u32);
                self.outputs.push(value.to_string());
            }
        }

        pub fn convert(&self, text: &str) -> String {
            let chars: Vec<char> = text.chars().collect();
            let mut out = String::with_capacity(text.len());
            let mut i = 0;
            while i < chars.len() {
                let (mut node, mut best, mut j) = (0u32, None, i);
                while j < chars.len() {
                    let Some(&next) = self.edges.get(&(node, chars[j])) else { break };
                    node = next;
                    j += 1;
                    if let Some(v) = self.values[next as usize] {
                        best = Some((j, v));
                    }
                }
                match best {
                    Some((end, v)) => {
                        out.push_str(&self.outputs[v as usize]);
                        i = end;
                    }
                    None => {
                        out.push(chars[i]);
                        i += 1;
                    }
                }
            }
            out
        }
    }

    pub struct Converter {
        stages: Vec<Dict>,
    }

    impl Converter {
        pub fn s2twp() -> Self {
            Converter {
                stages: vec![
                    Dict::from_sources(&[include_str!("../../data/opencc/STPhrases.txt"), include_str!("../../data/opencc/STCharacters.txt")]),
                    Dict::from_sources(&[include_str!("../../data/opencc/TWPhrases.txt")]),
                    Dict::from_sources(&[include_str!("../../data/opencc/TWVariantsPhrases.txt"), include_str!("../../data/opencc/TWVariants.txt")]),
                ],
            }
        }

        pub fn convert(&self, text: &str) -> String {
            let mut s = text.to_string();
            for d in &self.stages {
                s = d.convert(&s);
            }
            s
        }
    }
}
