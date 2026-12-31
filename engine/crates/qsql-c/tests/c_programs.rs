//! C programs compiled against include/qsql.h and the shared library, and run: the test
//! program of the interface (tests/c/api_test.c) and every example of docs/c.md. The compiler
//! is the one the cc crate finds for this target (Visual Studio's on Windows, where no
//! compiler needs to be on PATH).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Where cargo put the library that this `cargo test` built. Cargo has laid its files out
/// in two ways: the library beside the test programs (`target/release/deps`), or every
/// target in a directory of its own (`target/release/build/qsql-c/HASH/out`, the test
/// program in one and the library in another). Either way `target/release` has a copy that
/// `cargo build` alone renews. So the directories above this program and the `out` of their
/// neighbours are looked through, and of the copies found the newest is the one just built.
fn library_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = if cfg!(windows) { "qsql.dll.lib" } else if cfg!(target_os = "macos") { "libqsql.dylib" } else { "libqsql.so" };
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in exe.ancestors().skip(1).take(5) {
        if dir.join(name).exists() {
            found.push(dir.to_path_buf());
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let out = entry.path().join("out");
            if out.join(name).exists() {
                found.push(out);
            }
        }
    }
    let written = |dir: &PathBuf| dir.join(name).metadata().and_then(|m| m.modified()).ok();
    found.into_iter().max_by_key(written).unwrap_or_else(|| panic!("no {name} near {}: build the library first (cargo build -p qsql-c)", exe.display()))
}

/// The system libraries the static library needs. They are the compiler's to say, and
/// differ between its versions (`cargo rustc -p qsql-c --lib --crate-type staticlib --
/// --print native-static-libs` prints them): where QSQL_C_STATIC_LIBS holds what it said of
/// this build, that is what the programs are linked with, so that the list a release hands
/// out beside the library is the one that was tried (CI does). Otherwise a list that has
/// held for the compilers tried so far.
fn static_libs() -> Vec<String> {
    if let Ok(said) = std::env::var("QSQL_C_STATIC_LIBS") {
        if !said.trim().is_empty() {
            return said.split_whitespace().map(str::to_string).collect();
        }
    }
    let known: &[&str] = if cfg!(windows) {
        &["kernel32.lib", "bcrypt.lib", "advapi32.lib", "ntdll.lib", "userenv.lib", "ws2_32.lib", "dbghelp.lib", "synchronization.lib"]
    } else if cfg!(target_os = "macos") {
        &["-framework", "Security", "-framework", "CoreFoundation", "-liconv", "-lpthread", "-ldl", "-lm", "-lc"]
    } else {
        &["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl", "-lc"]
    };
    known.iter().map(|l| l.to_string()).collect()
}

/// Compile one C file into an executable in `out`, linked against the shared library or the
/// static one.
fn compile(source: &Path, out: &Path) -> PathBuf {
    compile_with(source, out, false)
}

fn compile_with(source: &Path, out: &Path, statically: bool) -> PathBuf {
    let tool = cc::Build::new()
        .target(env!("QSQL_C_TARGET"))
        .host(env!("QSQL_C_HOST"))
        .opt_level(0)
        .debug(false)
        .cargo_metadata(false)
        .cargo_warnings(false)
        .cargo_output(false)
        .get_compiler();
    let lib = library_dir();
    let exe = out.join(if cfg!(windows) { "program.exe" } else { "program" });
    let mut cmd = tool.to_command();
    cmd.current_dir(out).arg("-I").arg(crate_dir().join("include"));
    if statically {
        cmd.arg("-DQSQL_STATIC");
    }
    if tool.is_like_msvc() {
        // the sources hold UTF-8 text that must reach the program as it is
        cmd.args(["-utf-8", "-W3"]).arg(source).arg(format!("-Fe{}", exe.display())).arg("-link");
        if statically {
            cmd.arg(lib.join("qsql.lib")).args(static_libs());
        } else {
            cmd.arg(lib.join("qsql.dll.lib"));
        }
    } else {
        cmd.args(["-std=c11", "-Wall"]).arg(source).arg("-o").arg(&exe);
        if statically {
            cmd.arg(lib.join("libqsql.a")).args(static_libs());
        } else {
            cmd.arg("-L").arg(&lib).arg("-lqsql").arg("-lpthread").arg(format!("-Wl,-rpath,{}", lib.display()));
        }
    }
    let made = cmd.output().expect("run the C compiler");
    assert!(made.status.success(), "compiling {} failed:\n{}{}", source.display(), String::from_utf8_lossy(&made.stdout), String::from_utf8_lossy(&made.stderr));
    exe
}

/// Run a compiled program with the library where it is found.
fn run(exe: &Path, dir: &Path, args: &[&str]) -> Output {
    let lib = library_dir();
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir).args(args);
    if cfg!(windows) {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![lib];
        dirs.extend(std::env::split_paths(&path));
        cmd.env("PATH", std::env::join_paths(dirs).unwrap());
    }
    cmd.output().expect("run the program")
}

/// A stand-in embedding model behind HTTP, in the OpenAI shape: a text's vector counts its
/// characters into four places. Returns its URL and the headers of the requests it got.
fn model_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                log.lock().unwrap().push(line.trim().to_string());
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let texts: Vec<String> = match &request["input"] {
                serde_json::Value::Array(a) => a.iter().map(|t| t.as_str().unwrap_or("").to_string()).collect(),
                t => vec![t.as_str().unwrap_or("").to_string()],
            };
            let data: Vec<serde_json::Value> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let mut v = [0f32; 4];
                    t.chars().for_each(|c| v[c as usize % 4] += 1.0);
                    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1.0);
                    serde_json::json!({"index": i, "embedding": v.iter().map(|x| x / norm).collect::<Vec<_>>()})
                })
                .collect();
            let out = serde_json::json!({"data": data}).to_string();
            let _ = write!(conn, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
        }
    });
    (url, seen)
}

#[test]
fn the_c_test_program_passes() {
    let build = tempfile::tempdir().unwrap();
    let exe = compile(&crate_dir().join("tests/c/api_test.c"), build.path());
    let work = tempfile::tempdir().unwrap();
    let (url, seen) = model_server();
    let out = run(&exe, work.path(), &[work.path().to_str().unwrap(), &url]);
    let printed = String::from_utf8_lossy(&out.stdout);
    println!("{printed}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "the C test program failed");
    assert!(printed.contains(" checks, 0 failed"), "{printed}");
    assert!(seen.lock().unwrap().iter().any(|h| h.eq_ignore_ascii_case("x-test: yes")), "the endpoint got the header asked for");
}

#[test]
fn the_c_test_program_passes_linked_statically() {
    let build = tempfile::tempdir().unwrap();
    let exe = compile_with(&crate_dir().join("tests/c/api_test.c"), build.path(), true);
    let work = tempfile::tempdir().unwrap();
    // nothing of the shared library may be needed: run it without that directory on PATH
    let out = Command::new(&exe).current_dir(work.path()).arg(work.path()).output().unwrap();
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && printed.contains(" checks, 0 failed"), "{printed}{}", String::from_utf8_lossy(&out.stderr));
}

/// Another process opens a file this one holds (several processes share a file as of 0.15).
#[test]
fn a_file_another_process_holds_opens_there_too() {
    let build = tempfile::tempdir().unwrap();
    let exe = compile(&crate_dir().join("tests/c/api_test.c"), build.path());
    let work = tempfile::tempdir().unwrap();
    let file = work.path().join("held.qsql");
    let path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
    let mut db = std::ptr::null_mut();
    assert_eq!(unsafe { qsql::qsql_open(path.as_ptr(), std::ptr::null(), &mut db, std::ptr::null_mut()) }, qsql::QSQL_OK);
    let out = run(&exe, work.path(), &["open", file.to_str().unwrap()]);
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(printed.starts_with("QSQL_OK"), "{printed}");
    unsafe { qsql::qsql_close(db) };
    let out = run(&exe, work.path(), &["open", file.to_str().unwrap()]);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("QSQL_OK"), "{}", String::from_utf8_lossy(&out.stdout));
}

/// The fenced blocks of a Markdown text: (tags, body).
fn blocks(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if let Some(tags) = line.strip_prefix("```") {
            let mut body = String::new();
            for l in lines.by_ref() {
                if l.trim_end() == "```" {
                    break;
                }
                body.push_str(l);
                body.push('\n');
            }
            out.push((tags.trim().to_string(), body));
        }
    }
    out
}

#[test]
fn the_examples_of_the_documentation_run() {
    let doc = crate_dir().join("../../../docs/c.md");
    let text = std::fs::read_to_string(&doc).unwrap();
    let blocks = blocks(&text);
    let mut ran = 0;
    for (i, (tags, body)) in blocks.iter().enumerate() {
        let tags: Vec<&str> = tags.split_whitespace().collect();
        if tags.first() != Some(&"c") || tags.contains(&"no-run") {
            continue;
        }
        let build = tempfile::tempdir().unwrap();
        let source = build.path().join("example.c");
        std::fs::write(&source, body).unwrap();
        let exe = compile(&source, build.path());
        let work = tempfile::tempdir().unwrap();
        let out = run(&exe, work.path(), &[]);
        let printed = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        assert!(out.status.success(), "C example {} of docs/c.md failed:\n{printed}{}", ran + 1, String::from_utf8_lossy(&out.stderr));
        if let Some((next, want)) = blocks.get(i + 1) {
            if next == "output" {
                let lines = |s: &str| s.trim_end_matches('\n').lines().map(|l| l.trim_end().to_string()).collect::<Vec<_>>();
                assert_eq!(lines(&printed), lines(want), "the output docs/c.md shows for C example {} is not what it prints", ran + 1);
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "docs/c.md has no C example");
}
