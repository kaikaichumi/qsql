"""Write engine/THIRD-PARTY.md: the crates compiled into the Python wheel, qsql-server, the C
library and the Node.js addon, the license each declares, and the license texts they ship
(their notices have to travel with the binaries). Then copy it, with LICENSE and NOTICE from
the project's root, beside the Python package, where the wheel and the source distribution
take them from.

Run it from the engine directory after changing dependencies:

    python tools/third_party.py
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
from pathlib import Path

ENGINE = Path(__file__).resolve().parent.parent
ROOT = ENGINE.parent
PACKAGE = ENGINE / "crates" / "qsql-py"
LICENSE_FILE = re.compile(r"^(LICEN[SC]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT)([-_.].*)?$", re.I)


def cargo(*args: str) -> str:
    return subprocess.run(["cargo", *args], cwd=ENGINE, capture_output=True, text=True, encoding="utf-8", check=True).stdout


def linked() -> dict[tuple[str, str], str]:
    """(name, version) -> declared license, for what the programs and libraries are built from."""
    out = cargo("tree", "-p", "qsql-py", "-p", "qsql-server", "-p", "qsql-c", "-p", "qsql-node", "-e", "normal", "--target", "all", "--prefix", "none", "--format", "{p}|{l}")
    crates = {}
    for line in out.splitlines():
        package, _, license_ = line.partition("|")
        parts = package.replace(" (proc-macro)", "").replace(" (*)", "").split()
        if len(parts) < 2 or parts[0].startswith("qsql-"):
            continue
        crates[(parts[0], parts[1].lstrip("v"))] = license_.replace(" (*)", "").strip() or "(not declared in the crate's manifest)"
    return crates


def sources() -> dict[tuple[str, str], Path]:
    """(name, version) -> the directory cargo unpacked the crate into."""
    packages = json.loads(cargo("metadata", "--format-version", "1"))["packages"]
    return {(p["name"], p["version"]): Path(p["manifest_path"]).parent for p in packages}


def main() -> None:
    crates = linked()
    where = sources()
    lines = [
        "# Third-party software",
        "",
        "The Qsql wheel, `qsql-server`, the C library and the Node.js addon are built from the Qsql",
        "sources and the Rust crates below (all of them on every platform together; each uses a part).",
        "This file is made by `engine/tools/third_party.py` from `cargo tree` and from the license",
        "files each crate ships.",
        "",
        "The text analysis data in `engine/crates/qsql-core/data/opencc` comes from OpenCC",
        "(https://github.com/BYVoid/OpenCC, Apache-2.0); its license is beside it.",
        "",
        "| Crate | Version | License |",
        "|---|---|---|",
    ]
    lines += [f"| {name} | {version} | {license_} |" for (name, version), license_ in sorted(crates.items())]

    # the texts: one section per distinct text, naming every crate that ships it
    texts: dict[str, list[str]] = {}
    without = []
    for (name, version) in sorted(crates):
        directory = where.get((name, version))
        files = sorted(f for f in directory.iterdir() if f.is_file() and LICENSE_FILE.match(f.name)) if directory and directory.exists() else []
        if not files:
            without.append(f"{name} {version} ({crates[(name, version)]})")
        for f in files:
            text = "\n".join(line.rstrip() for line in f.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip("\n").split("\n"))
            texts.setdefault(text, []).append(f"{name} {version} ({f.name})")
    lines += ["", "## License texts", "", "Each text is followed by the crates that ship it."]
    for text, users in sorted(texts.items(), key=lambda item: (-len(item[1]), item[1][0])):
        fence = "~~~~" if "~~~~" not in text else "~~~~~~~~"
        lines += ["", "### " + users[0] + (f" and {len(users) - 1} more" if len(users) > 1 else ""), ""]
        if len(users) > 1:
            lines += ["Shipped by: " + ", ".join(users) + ".", ""]
        lines += [fence + "text", text, fence]
    if without:
        lines += ["", "## Crates that ship no license file", "", "Their manifests declare the license given in the table above:", ""]
        lines += [f"- {w}" for w in without]
    out = ENGINE / "THIRD-PARTY.md"
    out.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
    for name, source in [("LICENSE", ROOT / "LICENSE"), ("NOTICE", ROOT / "NOTICE"), ("THIRD-PARTY.md", out)]:
        shutil.copyfile(source, PACKAGE / name)
    print(len(crates), "crates;", len(texts), "distinct license texts;", len(without), "crates without a license file;", out.stat().st_size // 1024, "KB")


if __name__ == "__main__":
    main()
