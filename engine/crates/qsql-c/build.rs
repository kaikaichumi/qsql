// The tests that compile C programs ask the cc crate for the compiler of this target.
fn main() {
    for var in ["TARGET", "HOST"] {
        println!("cargo:rustc-env=QSQL_C_{var}={}", std::env::var(var).unwrap_or_default());
    }
    println!("cargo:rerun-if-changed=build.rs");
}
