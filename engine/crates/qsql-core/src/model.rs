use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::filter::Filter;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttrType {
    Int,
    Text,
}

impl AttrType {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "int" => Ok(AttrType::Int),
            "text" => Ok(AttrType::Text),
            _ => Err(Error::Schema(format!("unknown attribute type {s:?}; use int or text"))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AttrValue {
    Int(i64),
    Text(String),
}

/// Which documents BM25 statistics (N, document frequency, average length) are computed over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatsScope {
    /// Per tenant: one tenant's writes never move another tenant's scores (spec AT-2 L5).
    Tenant,
    Global,
}

impl StatsScope {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "tenant" => Ok(StatsScope::Tenant),
            "global" => Ok(StatsScope::Global),
            _ => Err(Error::Schema(format!("unknown stats scope {s:?}; use tenant or global"))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Schema {
    pub dim: usize,
    pub attrs: Vec<(String, AttrType)>,
    pub analyzer: String,
    pub stats_scope: StatsScope,
}

impl Schema {
    pub fn attr_index(&self, name: &str) -> Option<usize> {
        self.attrs.iter().position(|(n, _)| n == name)
    }
}

#[derive(Clone, Debug)]
pub struct ChunkInput {
    pub ordinal: u32,
    pub text: String,
    pub vector: Vec<f32>,
}

#[derive(Clone, Debug)]
pub struct DocumentInput {
    pub doc_id: String,
    pub version: i64,
    pub tenant: String,
    pub acl: Vec<String>,
    pub attrs: Vec<(String, AttrValue)>,
    pub chunks: Vec<ChunkInput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Lexical,
    Dense,
    /// Lexical and dense candidates fused into one ranking (see `fusion`).
    Hybrid,
}

impl Channel {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "lexical" => Ok(Channel::Lexical),
            "dense" => Ok(Channel::Dense),
            "hybrid" => Ok(Channel::Hybrid),
            _ => Err(Error::Invalid(format!("unknown channel {s:?}; use lexical, dense or hybrid"))),
        }
    }
}

/// How a hybrid search combines its channels. Scores are normalized min-max within each
/// channel's candidate window (see `fusion`).
#[derive(Clone, Debug, PartialEq)]
pub enum Fusion {
    /// Reciprocal rank fusion: each channel contributes 1 / (k + rank).
    Rrf { k: f64 },
    /// `lexical` × normalized BM25 + (1 − `lexical`) × normalized dense. The default, at
    /// 0.5: on the zh-TW evaluation set it beat RRF on every query group without any fitting.
    Linear { lexical: f64 },
    /// The lexical weight comes from the database's fusion profile, fitted on relevance
    /// judgements (spec AT-5 E5): a logistic function of the query's dense top-1 cosine.
    Calibrated,
}

impl Default for Fusion {
    fn default() -> Self {
        Fusion::Linear { lexical: 0.5 }
    }
}

impl Fusion {
    /// "rrf", "rrf:<k>", "linear", "linear:<lexical weight>" or "calibrated".
    pub fn parse(s: &str) -> Result<Self> {
        let (name, arg) = s.split_once(':').map_or((s, None), |(n, a)| (n, Some(a)));
        let number = |what: &str, default: f64, lo: f64, hi: f64| -> Result<f64> {
            match arg {
                None => Ok(default),
                Some(a) => a.parse::<f64>().ok().filter(|x| (lo..=hi).contains(x)).ok_or_else(|| Error::Invalid(format!("{what} needs a number in [{lo}, {hi}], got {a:?}"))),
            }
        };
        match name {
            "rrf" => Ok(Fusion::Rrf { k: number("rrf", 60.0, 0.0, f64::INFINITY)? }),
            "linear" => Ok(Fusion::Linear { lexical: number("linear", 0.5, 0.0, 1.0)? }),
            "calibrated" if arg.is_none() => Ok(Fusion::Calibrated),
            _ => Err(Error::Invalid(format!("unknown fusion {s:?}; use rrf, rrf:<k>, linear, linear:<lexical weight> or calibrated"))),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Fusion::Rrf { .. } => "rrf",
            Fusion::Linear { .. } => "linear",
            Fusion::Calibrated => "calibrated",
        }
    }
}

/// A fusion profile: the lexical weight of a calibrated fusion as a logistic function of
/// the query's dense top-1 cosine, `σ(bias + slope × (cosine − pivot))`. Stored in the
/// database as JSON with whatever provenance the fitting tool adds (`version`, `fitted_on`,
/// `model`); only these three numbers are read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FusionProfile {
    pub bias: f64,
    pub slope: f64,
    pub pivot: f64,
}

impl FusionProfile {
    pub fn parse(json: &str) -> Result<Self> {
        let p: FusionProfile = serde_json::from_str(json).map_err(|e| Error::Invalid(format!("fusion profile: {e}")))?;
        if !(p.bias.is_finite() && p.slope.is_finite() && p.pivot.is_finite()) {
            return Err(Error::Invalid("fusion profile: bias, slope and pivot must be finite".into()));
        }
        Ok(p)
    }

    /// The lexical weight for a query whose dense top-1 cosine is `cosine` (None: no dense
    /// candidate, the lexical channel takes everything).
    pub fn lexical_weight(&self, cosine: Option<f64>) -> f64 {
        match cosine {
            None => 1.0,
            Some(c) => 1.0 / (1.0 + (-(self.bias + self.slope * (c - self.pivot))).exp()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Query {
    pub channel: Channel,
    pub k: usize,
    pub principal: Option<String>,
    pub text: Option<String>,
    pub vector: Option<Vec<f32>>,
    pub filter: Option<Filter>,
    /// Target recall for an approximate search, in (0, 1]; 1 is the exact answer. None asks
    /// for the exact answer, which is the default contract: approximation must be requested
    /// explicitly. In a hybrid search it applies to the dense channel.
    pub approx: Option<f64>,
    /// Hybrid: how the channels are fused (default linear, lexical weight 0.5).
    pub fusion: Option<Fusion>,
    /// Hybrid: candidates taken from each channel before fusion (default 50, at least k).
    pub window: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub chunk_id: String,
    pub doc_id: String,
    pub version: i64,
    /// Lexical: BM25 (higher is better). Dense: L2 distance (lower is better). Hybrid: the
    /// fused score (higher is better), rebuilt exactly from `details`.
    pub score: f64,
    /// Hybrid: the score's composition (spec AT-3 W5).
    pub details: Option<Details>,
    /// The chunk has no vector yet (its embedding is pending or failed): it was found by its
    /// text alone.
    pub pending: bool,
}

/// One channel's part in a fused result.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChannelDetail {
    /// 1-based rank within the channel's candidate window.
    pub rank: usize,
    /// The channel's raw score (BM25, or L2 distance).
    pub score: f64,
    /// The raw score min-max normalized within the channel's candidate window (dense as
    /// −distance²), higher is better; 1 when every candidate scores the same.
    pub normalized: f64,
    /// What the channel added to the fused score.
    pub contribution: f64,
}

/// How a hybrid result's score was composed. `fused` is exactly the lexical contribution plus
/// the dense contribution (missing channels add 0), in that order. For a linear or
/// calibrated fusion each contribution is the channel weight (`lexical_weight`, or 1 minus
/// it) times the normalized score; for RRF it is 1 / (k + rank).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Details {
    pub fusion: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lexical_weight: Option<f64>,
    pub lexical: Option<ChannelDetail>,
    pub dense: Option<ChannelDetail>,
    pub fused: f64,
}

impl Details {
    pub fn new(fusion: &'static str, lexical_weight: Option<f64>) -> Self {
        Details { fusion, lexical_weight, lexical: None, dense: None, fused: 0.0 }
    }
}

/// How a search was answered (spec AT-8 F3). The eligible set is computed exactly before
/// ranking, so the estimated and the actual selectivity are the same number.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Plan {
    /// "exact", "ann", "bm25" or "hybrid".
    pub method: &'static str,
    /// Why this method, e.g. that an exact scan reads less than the approximate one would.
    pub reason: &'static str,
    pub live: usize,
    pub eligible: usize,
    pub selectivity: f64,
    pub threads: usize,
    pub target_recall: Option<f64>,
    pub estimated_recall: f64,
    /// Shadow exact searches behind the estimate; 0 means the estimate is still the target.
    pub calibration_samples: u64,
    pub partitions: usize,
    pub probed: usize,
    pub members_scanned: usize,
    pub eligible_scanned: usize,
    /// Chunks whose int8 distance bound was evaluated (every candidate of an exact scan; the
    /// survivors of the 1-bit codes in an approximate one).
    pub bounded: usize,
    /// Chunks whose f32 vector was read for an exact distance.
    pub reranked: usize,
    pub patience: usize,
    /// Multiplier of the stopping rule's patience and β, learned per kind of search (see
    /// `calibration`).
    pub stop_scale: Option<f64>,
    /// Eligible fraction in the partitions nearest the query, relative to the selectivity.
    pub local_density: Option<f64>,
    /// The cost model's estimates for answering an approximate request either way, in
    /// microseconds; the cheaper one is taken.
    pub ann_estimate_us: Option<f64>,
    pub exact_estimate_us: Option<f64>,
    /// k-th distance over the distance to a typical chunk of the whole index.
    pub contrast: Option<f64>,
    /// Quake's geometric recall estimate for the same scan (spherical caps of the k-th-distance
    /// ball beyond the bisecting hyperplanes of unscanned centroids), reported alongside
    /// `estimated_recall` so the two can be compared against measured recall.
    pub geometric_recall: Option<f64>,
    /// Every partition holding an eligible chunk was scanned.
    pub complete: bool,
    /// No unscanned partition can hold a chunk closer than the k-th result.
    pub certified: bool,
    // ---- lexical ----
    /// Distinct query terms after analysis, and how many of them the index holds.
    pub query_terms: usize,
    pub matched_terms: usize,
    /// Live postings of the matched terms; chunks whose score was started; chunks whose
    /// score was completed (the rest were abandoned by MaxScore).
    pub postings: usize,
    pub candidates: usize,
    pub scored: usize,
    /// Postings walked, postings looked up one by one, and chunks followed after the
    /// walking phase (see `lexical`).
    pub postings_walked: usize,
    pub lookups: usize,
    pub survivors: usize,
    /// The largest BM25 score any chunk could reach for this query.
    pub score_bound: Option<f64>,
    // ---- hybrid ----
    /// Candidates taken from each channel before fusion.
    pub window: usize,
    /// The lexical weight a linear or calibrated fusion used.
    pub lexical_weight: Option<f64>,
    /// Cosine between the query and its nearest dense candidate (what a calibrated fusion
    /// keys on).
    pub dense_top1_cosine: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lexical: Option<Box<Plan>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dense: Option<Box<Plan>>,
}

#[derive(Clone, Debug)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    /// How the answer was computed, in one sentence.
    pub strategy: String,
    /// Chunks that passed visibility, ACL and filter before ranking.
    pub eligible: usize,
    pub estimated_recall: f64,
    pub plan: Plan,
}

pub fn chunk_id(doc_id: &str, version: i64, ordinal: u32) -> String {
    format!("{doc_id}#{version}#{ordinal}")
}
