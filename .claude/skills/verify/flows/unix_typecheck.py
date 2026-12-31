"""Type-check the Unix half of `store/coord.rs` on a machine that compiles for no Unix.

    python unix_typecheck.py REPO DIR [TARGET]

Windows builds none of the code under `#[cfg(unix)]`, and the whole crate cannot be
checked for another target here (a dependency's build script wants that target's C
compiler). `store/coord.rs` needs nothing of the crate but `BlobRef`, so it is checked
alone, in a crate made in DIR (which must not exist yet) that depends on `libc` only,
for a Unix target whose standard library is installed (`rustup target list --installed`;
x86_64-linux-android by default). Twice:

- as it is: the arms of Linux and Android;
- a copy in which the arms of "not Linux" (macOS, the BSDs) are the ones compiled, with
  stand-ins for `shm_open` and `shm_unlink`, which Android's libc has not.

It says nothing of what the code does: only CI runs it on Linux and macOS.
Ends with the exit code of `cargo check`.
"""
import os
import pathlib
import re
import subprocess
import sys

BLOB = """    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct BlobRef {
        pub page: u32,
        pub off: u32,
        pub len: u32,
        pub crc: u32,
    }
"""

LIB = (
    "#![allow(dead_code)]\n"
    "pub mod store {\n" + BLOB + "    pub mod coord;\n}\n"
    "pub mod other {\n" + BLOB +
    "    pub unsafe fn shm_open(_name: *const libc::c_char, _flags: libc::c_int, _mode: libc::c_uint) -> libc::c_int {\n"
    "        -1\n    }\n"
    "    pub unsafe fn shm_unlink(_name: *const libc::c_char) -> libc::c_int {\n"
    "        -1\n    }\n"
    "    pub mod coord;\n}\n"
)

LINUX = 'any(target_os = "linux", target_os = "android")'
OTHER = 'any(target_os = "linux", target_os = "none")'


def main() -> int:
    repo, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    target = sys.argv[3] if len(sys.argv) > 3 else "x86_64-linux-android"
    text = (repo / "engine/crates/qsql-core/src/store/coord.rs").read_text(encoding="utf-8")
    lock = (repo / "engine/Cargo.lock").read_text(encoding="utf-8")
    libc = re.search(r'name = "libc"\nversion = "([^"]+)"', lock).group(1)

    switched = text.replace(LINUX, OTHER)
    # whether a file lies on another machine is asked in its own way on each system, and
    # stays as it is
    remote = "#[cfg(" + OTHER + ")]\n    pub fn remote("
    assert switched.count(remote) == 1, "the arm of `remote` for Linux was not found"
    switched = switched.replace(remote, "#[cfg(" + LINUX + ")]\n    pub fn remote(")
    switched = switched.replace("libc::shm_open(", "crate::other::shm_open(").replace("libc::shm_unlink(", "crate::other::shm_unlink(")

    for d in ("src/store", "src/other"):
        (out / d).mkdir(parents=True)
    (out / "Cargo.toml").write_text(
        '[package]\nname = "coordcheck"\nversion = "0.0.0"\nedition = "2021"\n\n'
        f'[dependencies]\nlibc = "={libc}"\n\n[workspace]\n',
        encoding="utf-8", newline="\n")
    (out / "src/lib.rs").write_text(LIB, encoding="utf-8", newline="\n")
    (out / "src/store/coord.rs").write_text(text, encoding="utf-8", newline="\n")
    (out / "src/other/coord.rs").write_text(switched, encoding="utf-8", newline="\n")
    print(f"arms switched in the copy: {text.count(LINUX) - 1}; libc {libc}; target {target}", flush=True)

    env = dict(os.environ, CARGO_TARGET_DIR=str(out / "target"), CARGO_NET_OFFLINE="true")
    done = subprocess.run(["cargo", "check", "--offline", "--target", target, "--tests"], cwd=out, env=env)
    print("BAD: []" if done.returncode == 0 else "BAD: ['the Unix half of store/coord.rs does not compile']")
    return done.returncode


if __name__ == "__main__":
    sys.exit(main())
