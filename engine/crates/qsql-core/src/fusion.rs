//! Fusion of the lexical and dense candidate lists of a hybrid search.
//!
//! Every fused result carries the rank, raw score, normalized score and contribution of each
//! channel it came from (spec AT-3 W5), and the fused score is exactly the sum of the
//! contributions in the order lexical, dense, so anyone can rebuild it from the details.
//!
//! Normalized scores are min-max within the channel's candidate window: BM25 as is, dense as
//! −distance² (for unit vectors an affine image of the cosine, so the same min-max value).
//! A chunk missing from a channel contributes 0 to that channel, the floor of the window.

use std::collections::HashMap;

use crate::model::{ChannelDetail, Details};

/// A fusion rule with every query-dependent choice made (see `model::Fusion`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Resolved {
    Rrf { k: f64 },
    /// Convex combination of the normalized scores: `lexical` × BM25 + (1 − `lexical`) × dense.
    Linear { lexical: f64, name: &'static str },
}

impl Resolved {
    pub fn name(&self) -> &'static str {
        match self {
            Resolved::Rrf { .. } => "rrf",
            Resolved::Linear { name, .. } => name,
        }
    }

    pub fn lexical_weight(&self) -> Option<f64> {
        match self {
            Resolved::Rrf { .. } => None,
            Resolved::Linear { lexical, .. } => Some(*lexical),
        }
    }

    fn contribution(&self, lexical: bool, rank: usize, normalized: f64) -> f64 {
        match *self {
            Resolved::Rrf { k } => 1.0 / (k + rank as f64),
            Resolved::Linear { lexical: w, .. } => (if lexical { w } else { 1.0 - w }) * normalized,
        }
    }
}

/// Min-max over `values` (higher is better); all equal maps to 1.
fn minmax(values: &[f64]) -> Vec<f64> {
    let lo = values.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !(hi > lo) {
        return vec![1.0; values.len()];
    }
    values.iter().map(|v| (v - lo) / (hi - lo)).collect()
}

/// Fuse two ranked lists (slot, raw score) into (slot, fused score, details), best first; ties
/// break on `id(slot)`. Dense scores are L2 distances.
pub fn fuse(lexical: &[(u32, f64)], dense: &[(u32, f64)], fusion: Resolved, id: impl Fn(u32) -> String) -> Vec<(u32, f64, Details)> {
    let mut rows: HashMap<u32, Details> = HashMap::new();
    let name = fusion.name();
    let weight = fusion.lexical_weight();
    let lex_norm = minmax(&lexical.iter().map(|p| p.1).collect::<Vec<_>>());
    for (rank0, (&(s, score), &normalized)) in lexical.iter().zip(&lex_norm).enumerate() {
        let rank = rank0 + 1;
        let contribution = fusion.contribution(true, rank, normalized);
        rows.entry(s).or_insert_with(|| Details::new(name, weight)).lexical = Some(ChannelDetail { rank, score, normalized, contribution });
    }
    let den_norm = minmax(&dense.iter().map(|p| -(p.1 * p.1)).collect::<Vec<_>>());
    for (rank0, (&(s, score), &normalized)) in dense.iter().zip(&den_norm).enumerate() {
        let rank = rank0 + 1;
        let contribution = fusion.contribution(false, rank, normalized);
        rows.entry(s).or_insert_with(|| Details::new(name, weight)).dense = Some(ChannelDetail { rank, score, normalized, contribution });
    }
    let mut out: Vec<(u32, f64, Details)> = rows
        .into_iter()
        .map(|(s, mut d)| {
            d.fused = d.lexical.as_ref().map_or(0.0, |c| c.contribution) + d.dense.as_ref().map_or(0.0, |c| c.contribution);
            (s, d.fused, d)
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| id(a.0).cmp(&id(b.0))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_sums_reciprocal_ranks_and_breaks_ties_on_id() {
        let lex = vec![(1, 9.0), (2, 8.0), (3, 7.0)];
        let den = vec![(3, 0.1), (4, 0.2), (1, 0.3)];
        let out = fuse(&lex, &den, Resolved::Rrf { k: 60.0 }, |s| format!("c{s}"));
        let ids: Vec<u32> = out.iter().map(|r| r.0).collect();
        // 1: 1/61 + 1/63; 3: 1/63 + 1/61 (tie, id breaks it); 2: 1/62; 4: 1/62
        assert_eq!(ids, vec![1, 3, 2, 4]);
        assert_eq!(out[0].1, 1.0 / 61.0 + 1.0 / 63.0);
        assert_eq!(out[1].1, 1.0 / 63.0 + 1.0 / 61.0);
        let d = &out[0].2;
        assert_eq!(d.lexical.as_ref().unwrap().rank, 1);
        assert_eq!(d.dense.as_ref().unwrap().rank, 3);
        assert_eq!(d.lexical.as_ref().unwrap().normalized, 1.0);
        assert_eq!(d.dense.as_ref().unwrap().normalized, 0.0);
        assert_eq!(d.fused, d.lexical.as_ref().unwrap().contribution + d.dense.as_ref().unwrap().contribution);
        assert!(out[2].2.dense.is_none());
        assert!(d.lexical_weight.is_none());
    }

    #[test]
    fn linear_fusion_combines_min_max_scores() {
        let lex = vec![(1, 9.0), (2, 8.0), (3, 7.0)];
        let den = vec![(3, 0.1), (4, 0.2), (1, 0.3)];
        let out = fuse(&lex, &den, Resolved::Linear { lexical: 0.6, name: "linear" }, |s| format!("c{s}"));
        let by: HashMap<u32, &Details> = out.iter().map(|r| (r.0, &r.2)).collect();
        // chunk 1: lexical 1.0, dense −0.09 is the floor → 0
        assert_eq!(by[&1].fused, 0.6 * 1.0 + 0.4 * 0.0);
        // chunk 3: lexical floor 0, dense −0.01 is the top → 1
        assert_eq!(by[&3].fused, 0.4);
        assert_eq!(by[&2].lexical.as_ref().unwrap().normalized, 0.5);
        assert_eq!(by[&2].fused, 0.3);
        assert_eq!(out[0].0, 1);
        assert_eq!(by[&1].lexical_weight, Some(0.6));
        assert_eq!(minmax(&[2.0, 2.0]), vec![1.0, 1.0]);
    }
}
