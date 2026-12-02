//! Milestone E4: the hybrid channel, score details and its WHY NOT stages; MaxScore BM25.

use qsql_core::*;

fn schema() -> Schema {
    Schema { dim: 4, attrs: vec![("n".into(), AttrType::Int)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn unit(i: usize, lean: f32) -> Vec<f32> {
    let mut v = vec![0.05f32; 4];
    v[i % 4] = 1.0;
    v[(i + 2) % 4] += lean;
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / n).collect()
}

fn doc(id: &str, n: i64, text: &str, vector: Vec<f32>) -> DocumentInput {
    DocumentInput {
        doc_id: id.into(),
        version: 1,
        tenant: "t".into(),
        acl: vec!["g".into()],
        attrs: vec![("n".into(), AttrValue::Int(n))],
        chunks: vec![ChunkInput { ordinal: 0, text: text.to_string(), vector }],
    }
}

fn query(channel: Channel, k: usize, text: &str, vector: Vec<f32>, window: Option<usize>, fusion: Option<Fusion>) -> Query {
    Query { channel, k, principal: Some("p".into()), text: Some(text.into()), vector: Some(vector), filter: None, approx: None, fusion, window }
}

fn ids(hits: &[Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.doc_id.as_str()).collect()
}

/// 40 documents: ten about typhoons on axis 0, ten about taxes on axis 1, the rest on axes 2
/// and 3; each leans a little towards the axis two steps on, so documents of one topic are
/// ordered among themselves.
fn corpus(db: &Database) {
    db.begin().unwrap();
    for i in 0..40 {
        let (text, v) = match i % 4 {
            0 => (format!("颱風假 停班停課 第{i}號公告"), unit(0, i as f32 * 0.02)),
            1 => (format!("所得稅 申報 期限 延長 第{i}號公告"), unit(1, i as f32 * 0.02)),
            2 => (format!("股票 收盤 上漲 第{i}號公告"), unit(2, i as f32 * 0.02)),
            _ => (format!("顯示卡 效能 測試 第{i}號公告"), unit(3, i as f32 * 0.02)),
        };
        db.put_document(doc(&format!("d{i:02}"), i, &text, v)).unwrap();
    }
    db.set_membership("p", &["g".into()]).unwrap();
    db.commit().unwrap();
}

#[test]
fn hybrid_fuses_both_channels_and_explains_every_score() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("h.qsql"), schema()).unwrap();
    corpus(&db);
    // the text asks for typhoons, the vector points at taxes: both must show up
    let q = query(Channel::Hybrid, 10, "颱風", unit(1, 0.0), Some(20), Some(Fusion::Rrf { k: 60.0 }));
    let out = db.search(&q).unwrap();
    assert_eq!(out.plan.method, "hybrid");
    assert_eq!(out.plan.window, 20);
    let lex = db.search(&query(Channel::Lexical, 20, "颱風", unit(1, 0.0), None, None)).unwrap();
    let den = db.search(&query(Channel::Dense, 20, "颱風", unit(1, 0.0), None, None)).unwrap();
    assert_eq!(lex.plan.query_terms, 3, "颱 + 風 + 颱風: {:?}", lex.plan);
    assert!(lex.plan.score_bound.unwrap() > 0.0);
    assert_eq!(out.hits.len(), 10);
    for h in &out.hits {
        let d = h.details.as_ref().expect("every hybrid hit carries details");
        assert_eq!(d.fusion, "rrf");
        let l = d.lexical.as_ref().map_or(0.0, |c| c.contribution);
        let r = d.dense.as_ref().map_or(0.0, |c| c.contribution);
        assert_eq!(h.score, l + r, "fused score is exactly the sum of the contributions");
        assert_eq!(h.score, d.fused);
        if let Some(c) = &d.lexical {
            assert_eq!(lex.hits[c.rank - 1].chunk_id, h.chunk_id);
            assert_eq!(lex.hits[c.rank - 1].score, c.score);
            assert_eq!(c.contribution, 1.0 / (60.0 + c.rank as f64));
            assert!((0.0..=1.0).contains(&c.normalized));
            if c.rank == 1 {
                assert_eq!(c.normalized, 1.0);
            }
        }
        if let Some(c) = &d.dense {
            assert_eq!(den.hits[c.rank - 1].chunk_id, h.chunk_id);
            assert_eq!(den.hits[c.rank - 1].score, c.score);
            assert!((0.0..=1.0).contains(&c.normalized));
        }
        assert!(d.lexical.is_some() || d.dense.is_some());
    }
    let got = ids(&out.hits);
    assert!(got.iter().any(|d| ["d00", "d04", "d08"].contains(d)), "typhoon documents (lexical) missing: {got:?}");
    assert!(got.iter().any(|d| ["d01", "d05", "d09"].contains(d)), "tax documents (dense) missing: {got:?}");
    // the default is linear fusion at lexical weight 0.5 of the min-max scores
    let lin = db.search(&query(Channel::Hybrid, 10, "颱風", unit(1, 0.0), Some(20), None)).unwrap();
    assert_eq!(lin.plan.reason, "linear");
    assert_eq!(lin.plan.lexical_weight, Some(0.5));
    assert!(lin.plan.dense_top1_cosine.unwrap() > 0.9);
    for h in &lin.hits {
        let d = h.details.as_ref().unwrap();
        assert_eq!((d.fusion, d.lexical_weight), ("linear", Some(0.5)));
        if let Some(c) = &d.lexical {
            assert_eq!(c.contribution, 0.5 * c.normalized);
        }
        if let Some(c) = &d.dense {
            assert_eq!(c.contribution, 0.5 * c.normalized);
        }
        assert_eq!(h.score, d.lexical.as_ref().map_or(0.0, |c| c.contribution) + d.dense.as_ref().map_or(0.0, |c| c.contribution));
    }
    // the top of each channel is normalized to 1, so both channel leaders tie at 0.5
    assert_eq!(lin.hits[0].score, 0.5);
    assert_eq!(lin.hits[1].score, 0.5);
    let w = db.search(&query(Channel::Hybrid, 10, "颱風", unit(1, 0.0), Some(20), Some(Fusion::parse("linear:0.8").unwrap()))).unwrap();
    assert_eq!(w.plan.lexical_weight, Some(0.8));
    assert!(Fusion::parse("linear:1.5").is_err());
    // text and vector agreeing on typhoons: the best fused hit comes from both channels
    let both = db.search(&query(Channel::Hybrid, 10, "颱風", unit(0, 0.0), Some(20), None)).unwrap();
    let top = &both.hits[0].details.as_ref().unwrap();
    assert!(top.lexical.is_some() && top.dense.is_some(), "the best fused hit should come from both channels: {top:?}");
    assert!(both.hits[0].doc_id.ends_with('0') || both.hits[0].doc_id.ends_with('4') || both.hits[0].doc_id.ends_with('8'), "{:?}", ids(&both.hits));
    // rrf with another k changes contributions but not the composition rule
    let q2 = query(Channel::Hybrid, 10, "颱風", unit(1, 0.0), Some(20), Some(Fusion::parse("rrf:10").unwrap()));
    let out2 = db.search(&q2).unwrap();
    let d = out2.hits[0].details.as_ref().unwrap();
    if let Some(c) = &d.lexical {
        assert_eq!(c.contribution, 1.0 / (10.0 + c.rank as f64));
    }
    assert!(Fusion::parse("nosuch").is_err() && Fusion::parse("rrf:-1").is_err());
    // the window never drops below k
    let wide = db.search(&query(Channel::Hybrid, 30, "颱風", unit(1, 0.0), Some(5), None)).unwrap();
    assert_eq!(wide.plan.window, 30);
}

#[test]
fn calibrated_fusion_uses_the_installed_profile_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h.qsql");
    let db = Database::create(&path, schema()).unwrap();
    corpus(&db);
    let q = query(Channel::Hybrid, 5, "颱風", unit(1, 0.0), Some(20), Some(Fusion::Calibrated));
    assert!(db.search(&q).is_err(), "calibrated fusion without a profile must fail loudly");
    assert!(db.set_fusion_profile(Some(r#"{"bias": "x"}"#)).is_err());
    let profile = r#"{"version": 1, "fitted_on": "test", "bias": -0.2, "slope": -5.0, "pivot": 0.7}"#;
    db.set_fusion_profile(Some(profile)).unwrap();
    let out = db.search(&q).unwrap();
    assert_eq!(out.plan.reason, "calibrated");
    let c = out.plan.dense_top1_cosine.unwrap();
    let expected = 1.0 / (1.0 + (-(-0.2 + -5.0 * (c - 0.7))).exp());
    assert_eq!(out.plan.lexical_weight, Some(expected));
    let d = out.hits[0].details.as_ref().unwrap();
    assert_eq!((d.fusion, d.lexical_weight), ("calibrated", Some(expected)));
    assert_eq!(db.why_not(&q, &out.hits[0].chunk_id).unwrap().stage, "RETURNED");
    assert_eq!(db.status().fusion_profile.unwrap()["version"], 1);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.fusion_profile().as_deref(), Some(profile));
    assert_eq!(db.search(&q).unwrap().plan.lexical_weight, Some(expected));
    db.set_fusion_profile(None).unwrap();
    assert!(db.search(&q).is_err());
    drop(db);
    assert!(Database::open(&path).unwrap().fusion_profile().is_none());
}

#[test]
fn why_not_names_hybrid_stages() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("h.qsql"), schema()).unwrap();
    corpus(&db);
    let ask = |q: &Query, cid: &str| db.why_not(q, cid).unwrap();
    let text = |w: &WhyNot| serde_json::to_string(w).unwrap();
    // lexical: typhoon; dense: axis 0 (typhoon documents too)
    let q = query(Channel::Hybrid, 3, "颱風", unit(0, 0.0), Some(5), None);
    let out = db.search(&q).unwrap();
    let first = ask(&q, &out.hits[0].chunk_id);
    assert_eq!(first.stage, "RETURNED");
    let fj = text(&first);
    assert!(fj.contains("\"rank\":1") && fj.contains("\"details\"") && fj.contains("\"channels\""), "{fj}");
    // a stock document holds no query term and is far from axis 0: no channel produces it
    let none = ask(&q, "d02#1#0");
    assert_eq!(none.stage, "NO_CHANNEL", "{}", text(&none));
    let nj = text(&none);
    assert!(nj.contains("\"lexical\":{\"analyzer\"") || nj.contains("\"stage\":\"ANALYZER\""), "{nj}");
    assert!(nj.contains("\"stage\":\"WINDOW\""), "dense must report WINDOW: {nj}");
    // a typhoon document beyond k but inside a window: CUTOFF with its fused rank and details
    let q_wide = query(Channel::Hybrid, 1, "颱風", unit(0, 0.0), Some(20), None);
    let wide = db.search(&query(Channel::Hybrid, 20, "颱風", unit(0, 0.0), Some(20), None)).unwrap();
    let fifth = &wide.hits[4];
    let cut = ask(&q_wide, &fifth.chunk_id);
    assert_eq!(cut.stage, "CUTOFF", "{}", text(&cut));
    let cj = text(&cut);
    assert!(cj.contains("\"rank\":5") && cj.contains("\"kth_score\"") && cj.contains("\"details\""), "{cj}");
    // a typhoon document outside a tiny window on both channels: NO_CHANNEL with WINDOW on each
    let q_tiny = query(Channel::Hybrid, 1, "颱風", unit(0, 0.0), Some(1), None);
    let tiny = db.search(&query(Channel::Lexical, 20, "颱風", unit(0, 0.0), None, None)).unwrap();
    let last_typhoon = tiny.hits.last().unwrap();
    let w = ask(&q_tiny, &last_typhoon.chunk_id);
    assert_eq!(w.stage, "NO_CHANNEL", "{}", text(&w));
    assert!(text(&w).matches("\"stage\":\"WINDOW\"").count() == 2, "{}", text(&w));
    // hidden and missing chunks look the same
    let hidden = text(&ask(&Query { principal: Some("nobody".into()), ..q.clone() }, "d00#1#0"));
    let missing = text(&ask(&Query { principal: Some("nobody".into()), ..q.clone() }, "zz#1#0"));
    assert_eq!(hidden, missing);
    // the explanation is deterministic
    assert_eq!(text(&ask(&q, "d02#1#0")), nj);
}

#[test]
fn lexical_plan_reports_early_termination_and_filter_first() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("h.qsql"), schema()).unwrap();
    db.begin().unwrap();
    for i in 0..3000 {
        let text = if i % 50 == 0 { format!("颱風假 罕見詞 公告 {i}") } else { format!("公告 第{i}號 停班") };
        db.put_document(doc(&format!("d{i:04}"), i, &text, unit(i as usize, 0.0))).unwrap();
    }
    db.set_membership("p", &["g".into()]).unwrap();
    db.commit().unwrap();
    // "公告" is in every document, "罕見詞" in 60: the common term is looked up for survivors only
    let q = query(Channel::Lexical, 10, "罕見詞 公告", unit(0, 0.0), None, None);
    let out = db.search(&q).unwrap();
    assert_eq!(out.plan.reason, "taat");
    assert!(out.plan.scored < 3000, "{:?}", out.plan);
    assert!(out.plan.postings > 3000);
    assert_eq!(out.hits.len(), 10);
    assert!(out.hits.iter().all(|h| h.doc_id.trim_start_matches('d').parse::<usize>().unwrap() % 50 == 0));
    // a selective filter leads the search
    let f = db.parse_filter(r#"["lt", "n", 40]"#).unwrap();
    let out = db.search(&Query { filter: Some(f), ..q.clone() }).unwrap();
    assert_eq!(out.plan.reason, "filter-first");
    assert_eq!(out.plan.eligible, 40);
    assert_eq!(ids(&out.hits)[0], "d0000");
    // WHY NOT ranks without ranking everything
    let w = db.why_not(&q, "d0100#1#0").unwrap();
    assert!(matches!(w.stage, "RETURNED" | "CUTOFF"));
    let w = db.why_not(&q, "d0001#1#0").unwrap();
    assert_eq!(w.stage, "CUTOFF");
    assert!(serde_json::to_string(&w).unwrap().contains("\"kth_score\""));
}
