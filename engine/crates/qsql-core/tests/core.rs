use qsql_core::*;

fn schema() -> Schema {
    Schema { dim: 4, attrs: vec![("n".into(), AttrType::Int), ("cat".into(), AttrType::Text)], analyzer: "zh_tw".into(), stats_scope: StatsScope::Tenant }
}

fn unit(i: usize) -> Vec<f32> {
    let mut v = vec![0.01f32; 4];
    v[i % 4] = 1.0;
    v
}

fn doc(id: &str, version: i64, tenant: &str, acl: &[&str], n: i64, texts: &[&str]) -> DocumentInput {
    DocumentInput {
        doc_id: id.into(),
        version,
        tenant: tenant.into(),
        acl: acl.iter().map(|s| s.to_string()).collect(),
        attrs: vec![("n".into(), AttrValue::Int(n)), ("cat".into(), AttrValue::Text(format!("c{}", n % 3)))],
        chunks: texts.iter().enumerate().map(|(i, t)| ChunkInput { ordinal: i as u32, text: t.to_string(), vector: unit(n as usize + i) }).collect(),
    }
}

fn query(db: &Database, channel: Channel, k: usize, principal: Option<&str>, text: Option<&str>, vector: Option<Vec<f32>>, filter: Option<&str>) -> Vec<Hit> {
    let filter = filter.map(|f| db.parse_filter(f).unwrap());
    let q = Query { channel, k, principal: principal.map(String::from), text: text.map(String::from), vector, filter, approx: None, fusion: None, window: None };
    db.search(&q).unwrap().hits
}

fn lexical(db: &Database, text: &str) -> Vec<String> {
    query(db, Channel::Lexical, 10, None, Some(text), None, None).into_iter().map(|h| h.chunk_id).collect()
}

fn new_db(dir: &tempfile::TempDir) -> Database {
    Database::create(dir.path().join("t.qsql"), schema()).unwrap()
}

#[test]
fn uncommitted_and_rolled_back_writes_are_invisible() {
    let dir = tempfile::tempdir().unwrap();
    let db = new_db(&dir);
    db.begin().unwrap();
    db.put_document(doc("a", 1, "t0", &["g"], 1, &["qzkalpha 颱風假"])).unwrap();
    assert!(lexical(&db, "qzkalpha").is_empty(), "uncommitted write is visible");
    db.rollback().unwrap();
    assert!(lexical(&db, "qzkalpha").is_empty(), "rolled back write is visible");
    db.begin().unwrap();
    db.put_document(doc("a", 2, "t0", &["g"], 1, &["qzkalpha 颱風假"])).unwrap();
    assert_eq!(db.commit().unwrap(), 1);
    assert_eq!(lexical(&db, "颱風"), vec!["a#2#0"]);
}

#[test]
fn update_replaces_every_old_chunk_and_delete_removes_all() {
    let dir = tempfile::tempdir().unwrap();
    let db = new_db(&dir);
    db.begin().unwrap();
    db.put_document(doc("a", 1, "t0", &["g"], 1, &["qzkold0", "qzkold1", "qzkold2"])).unwrap();
    db.commit().unwrap();
    db.begin().unwrap();
    db.put_document(doc("a", 2, "t0", &["g"], 1, &["qzknew0"])).unwrap();
    db.commit().unwrap();
    assert!(lexical(&db, "qzkold2").is_empty());
    assert_eq!(db.scan("base").unwrap(), vec![("a#2#0".to_string(), "a".to_string(), 2)]);
    assert_eq!(db.scan("dense").unwrap(), db.scan("base").unwrap());
    db.begin().unwrap();
    db.delete_document("a").unwrap();
    db.commit().unwrap();
    assert!(db.scan("base").unwrap().is_empty() && db.scan("lexical").unwrap().is_empty() && db.acl_pairs().unwrap().is_empty());
}

#[test]
fn acl_and_filters_apply_before_top_k() {
    let dir = tempfile::tempdir().unwrap();
    let db = new_db(&dir);
    db.begin().unwrap();
    for i in 0..40 {
        let groups: &[&str] = if i % 10 == 0 { &["rare"] } else { &["common"] };
        db.put_document(doc(&format!("d{i:02}"), 1, "t0", groups, i, &["共同 內容"])).unwrap();
    }
    db.set_membership("p", &["rare".into()]).unwrap();
    db.commit().unwrap();
    // only 4 documents are visible to p; all of them must come back, whatever the distances
    let hits = query(&db, Channel::Dense, 10, Some("p"), None, Some(unit(1)), None);
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|h| ["d00", "d10", "d20", "d30"].contains(&h.doc_id.as_str())));
    let hits = query(&db, Channel::Lexical, 10, None, Some("內容"), None, Some(r#"["and", ["ge", "n", 35], ["eq", "cat", "c0"]]"#));
    assert_eq!(hits.iter().map(|h| h.doc_id.as_str()).collect::<Vec<_>>(), vec!["d36", "d39"]);
    // revocation is visible to the next query after the commit
    db.begin().unwrap();
    db.revoke("d10", "rare").unwrap();
    db.commit().unwrap();
    let hits = query(&db, Channel::Dense, 10, Some("p"), None, Some(unit(1)), None);
    assert_eq!(hits.len(), 3);
    assert!(query(&db, Channel::Dense, 10, Some("nobody"), None, Some(unit(1)), None).is_empty());
}

#[test]
fn tenant_scores_do_not_move_when_another_tenant_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = new_db(&dir);
    db.begin().unwrap();
    for i in 0..20 {
        db.put_document(doc(&format!("a{i}"), 1, "ta", &["g"], i, &[if i % 2 == 0 { "颱風 停班 停課" } else { "颱風 消息" }])).unwrap();
    }
    db.commit().unwrap();
    let f = r#"["eq", "tenant", "ta"]"#;
    let before = query(&db, Channel::Lexical, 10, None, Some("颱風停課"), None, Some(f));
    db.begin().unwrap();
    for i in 0..200 {
        db.put_document(doc(&format!("b{i}"), 1, "tb", &["g"], i, &["颱風 颱風 停課"])).unwrap();
    }
    db.commit().unwrap();
    let after = query(&db, Channel::Lexical, 10, None, Some("颱風停課"), None, Some(f));
    assert_eq!(before, after, "tenant ta scores changed after tenant tb wrote");
    assert!(before[0].score.to_bits() == after[0].score.to_bits());
}

#[test]
fn reopen_restores_records_and_derived_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.qsql");
    {
        let db = Database::create(&path, schema()).unwrap();
        db.begin().unwrap();
        db.put_document(doc("a", 1, "t0", &["g"], 1, &["臺灣大學", "qzkkeep"])).unwrap();
        db.set_membership("p", &["g".into()]).unwrap();
        db.commit().unwrap();
        db.begin().unwrap();
        db.put_document(doc("b", 1, "t0", &["g"], 2, &["qzklost"])).unwrap();
        // dropped without commit, like a crash in the middle of a transaction
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(db.status().csn, 1);
    assert_eq!(lexical(&db, "台灣"), vec!["a#1#0"]);
    assert!(lexical(&db, "qzklost").is_empty());
    assert_eq!(query(&db, Channel::Dense, 5, Some("p"), None, Some(unit(1)), None).len(), 2);
    assert_eq!(db.acl_pairs().unwrap(), vec![("a".to_string(), "g".to_string())]);
}

#[test]
fn bad_input_fails_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let db = new_db(&dir);
    db.begin().unwrap();
    let mut wrong_dim = doc("a", 1, "t0", &[], 1, &["x"]);
    wrong_dim.chunks[0].vector = vec![1.0; 3];
    assert!(matches!(db.put_document(wrong_dim), Err(Error::Invalid(_))));
    let mut missing = doc("a", 1, "t0", &[], 1, &["x"]);
    missing.attrs.pop();
    assert!(matches!(db.put_document(missing), Err(Error::Invalid(_))));
    assert!(db.parse_filter(r#"["eq", "nosuch", 1]"#).is_err());
    assert!(db.parse_filter(r#"["eq", "n", "text"]"#).is_err());
    let mut s = schema();
    s.analyzer = "nosuch".into();
    assert!(matches!(Database::create(dir.path().join("x.qsql"), s), Err(Error::UnknownAnalyzer(_))));
    db.put_document(doc("e", 1, "t0", &[], 1, &["！？。…"])).unwrap();
    db.commit().unwrap();
    assert_eq!(db.status().empty_token_chunks, 1);
}

#[test]
fn why_not_names_the_first_excluding_stage_and_hides_existence() {
    let dir = tempfile::tempdir().unwrap();
    let db = new_db(&dir);
    db.begin().unwrap();
    db.put_document(doc("d0", 1, "t0", &["g1"], 0, &["颱風 停課"])).unwrap();
    db.put_document(doc("d1", 1, "t0", &["g2"], 1, &["颱風 停課"])).unwrap();
    db.put_document(doc("d2", 1, "t0", &["g1"], 2, &["颱風 消息"])).unwrap();
    db.set_membership("p", &["g1".into()]).unwrap();
    db.commit().unwrap();
    let ask = |channel, k, text: Option<&str>, vector: Option<Vec<f32>>, filter: Option<&str>, cid: &str| {
        let filter = filter.map(|f| db.parse_filter(f).unwrap());
        let q = Query { channel, k, principal: Some("p".into()), text: text.map(String::from), vector, filter, approx: None, fusion: None, window: None };
        serde_json::to_string(&db.why_not(&q, cid).unwrap()).unwrap()
    };
    let hidden = ask(Channel::Dense, 5, None, Some(unit(1)), None, "d1#1#0");
    let missing = ask(Channel::Dense, 5, None, Some(unit(1)), None, "nope#1#0");
    assert_eq!(hidden, missing, "an invisible chunk must look exactly like a missing one");
    assert!(hidden.contains("NOT_VISIBLE"));
    assert!(ask(Channel::Dense, 5, None, Some(unit(0)), Some(r#"["ge", "n", 2]"#), "d0#1#0").contains(r#""predicate":"n >= 2""#));
    assert!(ask(Channel::Lexical, 5, Some("股票"), None, None, "d0#1#0").contains("ANALYZER"));
    let cutoff = ask(Channel::Dense, 1, None, Some(unit(2)), None, "d0#1#0");
    assert!(cutoff.contains("CUTOFF") && cutoff.contains(r#""rank":2"#), "{cutoff}");
    assert!(ask(Channel::Dense, 1, None, Some(unit(0)), None, "d0#1#0").contains("RETURNED"));
}
