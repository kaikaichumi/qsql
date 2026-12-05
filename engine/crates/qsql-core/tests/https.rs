//! Embedding endpoints over https (milestone E13): the built-in HTTP client checks the
//! server's certificate against the authorities it was told to trust and against the name it
//! called, keeps its connection for the next call, and leaves a proxy out of a call to this
//! machine. A server with a certificate of its own stands in for a hosted model.
//!
//! One test, step after step: it changes the process's environment (the proxy variables).

#![cfg(feature = "tls")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use qsql_core::*;

#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    requests: AtomicUsize,
    /// Requests that carried the bearer token and the extra header.
    authorized: AtomicUsize,
}

/// Answer embedding requests on a connection until the client closes it: for text number i
/// the vector [i, number of characters].
fn answer(mut stream: impl Read + Write, seen: &Seen) {
    loop {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        let length: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).map(|v| v.trim().parse().unwrap()).unwrap_or(0);
        let mut body = vec![0u8; length];
        if stream.read_exact(&mut body).is_err() {
            return;
        }
        seen.requests.fetch_add(1, SeqCst);
        if head.contains("authorization: bearer secret") && head.contains("x-team: search") {
            seen.authorized.fetch_add(1, SeqCst);
        }
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let data: Vec<serde_json::Value> =
            request["input"].as_array().unwrap().iter().enumerate().map(|(i, t)| serde_json::json!({ "index": i, "embedding": [i as f32, t.as_str().unwrap().chars().count() as f32] })).collect();
        let json = serde_json::json!({ "data": data, "model": request["model"] }).to_string();
        if write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}", json.len()).and_then(|_| stream.flush()).is_err() {
            return;
        }
    }
}

/// An https server on a port of this machine; its threads end with the test.
fn serve(config: Arc<rustls::ServerConfig>) -> (u16, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Seen::default());
    let counted = seen.clone();
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            counted.connections.fetch_add(1, SeqCst);
            let (config, seen) = (config.clone(), counted.clone());
            std::thread::spawn(move || {
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
                let Ok(session) = rustls::ServerConnection::new(config) else { return };
                answer(rustls::StreamOwned::new(session, tcp), &seen);
            });
        }
    });
    (port, seen)
}

struct Named(&'static str, Arc<HttpEmbedder>);

fn texts() -> Vec<String> {
    vec!["颱風".to_string(), "所得稅申報".to_string(), "x".to_string()]
}

fn expected() -> Vec<Vec<f32>> {
    vec![vec![0.0, 2.0], vec![1.0, 5.0], vec![2.0, 1.0]]
}

#[test]
fn an_https_endpoint_is_believed_only_on_a_certificate_it_can_show() {
    let dir = tempfile::tempdir().unwrap();
    // the server's certificate: for the name "localhost", signed by nobody but itself
    let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let ca = dir.path().join("server.pem");
    std::fs::write(&ca, cert.pem()).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(signing_key.serialize_der().into());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    let (port, seen) = serve(Arc::new(config));
    let by_name = format!("https://localhost:{port}/v1/embeddings");
    let options = |trust: Trust| HttpOptions { api_key: Some("secret".into()), headers: vec![("X-Team".into(), "search".into())], trust, timeout: Some(Duration::from_secs(20)), query_timeout: None };

    // told to trust that certificate: the model answers, call after call on one connection
    let trusted = HttpEmbedder::with_options(&by_name, "m", 2, options(Trust::File(ca.clone()))).unwrap();
    let before = seen.connections.load(SeqCst);
    for _ in 0..4 {
        assert_eq!(trusted.embed(&texts(), false).unwrap(), expected());
    }
    assert_eq!(seen.connections.load(SeqCst) - before, 1, "four calls, one connection (and one handshake)");
    assert_eq!((seen.requests.load(SeqCst), seen.authorized.load(SeqCst)), (4, 4), "the key and the extra header went with every call");

    // not told: neither the system's authorities nor the bundled ones signed it, and no
    // request (with its key) is sent to a server that cannot show who it is
    for (name, trust) in [("system", Trust::System), ("bundled", Trust::Bundled)] {
        let e = HttpEmbedder::with_options(&by_name, "m", 2, options(trust)).unwrap();
        let error = e.embed(&texts(), false).unwrap_err();
        assert!(error.unavailable && !error.message.contains("HTTP "), "{name}: {error}");
    }
    // the right certificate under another name than the one called
    let by_address = HttpEmbedder::with_options(&format!("https://127.0.0.1:{port}/v1/embeddings"), "m", 2, options(Trust::File(ca.clone()))).unwrap();
    let error = by_address.embed(&texts(), false).unwrap_err();
    assert!(error.unavailable && !error.message.contains("HTTP "), "{error}");
    // plain http to a port that speaks TLS is an error, not a wait
    let plain = HttpEmbedder::with_options(&format!("http://127.0.0.1:{port}/v1/embeddings"), "m", 2, options(Trust::System)).unwrap();
    assert!(plain.embed(&texts(), false).is_err());
    assert_eq!(seen.requests.load(SeqCst), 4, "none of those reached the model");
    // a CA file that is none
    let empty = dir.path().join("empty.pem");
    std::fs::write(&empty, "not a certificate").unwrap();
    for path in [empty, dir.path().join("missing.pem")] {
        let error = HttpEmbedder::with_options(&by_name, "m", 2, options(Trust::File(path))).err().expect("refused").to_string();
        assert!(error.contains("CA file"), "{error}");
    }

    // a proxy for the way out of this machine is not asked for a server on it
    std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:9");
    std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9");
    let local = Arc::new(HttpEmbedder::with_options(&by_name, "m", 2, options(Trust::File(ca.clone()))).unwrap());
    assert_eq!(local.embed(&texts(), false).unwrap(), expected());

    // and as the model of a retrieval index: rows embedded in their commit, a question's text
    // embedded for the query
    let Named(name, model) = Named("hosted", local);
    let schema = Schema { dim: 0, attrs: vec![], analyzer: "zh_tw".into(), stats_scope: StatsScope::Global };
    let db = Database::create_with(dir.path().join("db.qsql"), schema, Options { manual_embedding: true, ..Options::default() }).unwrap();
    db.register_embedder(name, model);
    db.sql("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)", &[]).unwrap();
    db.sql("CREATE RETRIEVAL INDEX ri ON notes (body) EMBED WITH 'hosted'", &[]).unwrap();
    db.sql("INSERT INTO notes VALUES (1, '颱風'), (2, '所得稅申報期限'), (3, '停班停課的標準')", &[]).unwrap();
    let status = db.retrieval_status().into_iter().find(|s| s.name == "ri").unwrap();
    assert_eq!((status.chunks, status.current, status.pending, status.failed), (3, 3, 0, 0), "{status:?}");
    let rows = db.sql("SELECT id FROM retrieve(ri, text => '颱風') LIMIT 3", &[]).unwrap().pop().unwrap().rows;
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows.len(), 3, "the vector half finds the rows without the word too");
    db.check().unwrap();
}
