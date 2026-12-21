#!/usr/bin/env python3
"""Embed the reviewed fmp4-kit source so sapflow-hls can ship on crates.io."""

from pathlib import Path
import argparse
import re
import subprocess

REV = "b1eb7d4ef019dd92c179cbd972b67639029484de"
DEST = Path(__file__).resolve().parents[1] / "crates/sapflow-hls/src/fmp4_kit"


def source(repo, path):
    return subprocess.check_output(
        ["git", "-C", repo, "show", f"{REV}:{path}"], text=True
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="local forgesworn/fmp4-kit repository")
    repo = parser.parse_args().checkout
    DEST.mkdir(exist_ok=True)
    (DEST / "LICENSE").write_text(source(repo, "LICENSE"))
    for module in ("lib", "fragment", "init", "parts", "read", "write"):
        rust = source(repo, f"src/{module}.rs")
        if module == "lib":
            module = "mod"
            rust = (
                "//! The ForgeSworn fmp4-kit writer and demuxer with allocation enabled.\n"
                f"//! Source <https://github.com/forgesworn/fmp4-kit/tree/{REV}>\n"
                "//! Regenerate with scripts/sync-fmp4-kit.py.\n"
                + rust[rust.index("#![forbid(unsafe_code)]"):]
            ).replace("extern crate alloc;\n", "")
            for mod_name in ("fragment", "parts", "write"):
                rust = rust.replace(
                    f"mod {mod_name};",
                    f"#[allow(clippy::unwrap_used)]\nmod {mod_name};",
                )
        # The embedding crate already has std. Resolve sibling modules locally.
        rust = re.sub(r'(?m)^[ \t]*#\[cfg\(feature = "alloc"\)\]\n', "", rust)
        rust = rust.replace("use crate::", "use super::").replace("alloc::vec::Vec", "Vec")
        # Keep the upstream examples executable in sapflow-hls doctests.
        rust = rust.replace("fmp4_kit::", "sapflow_hls::fmp4_kit::")
        (DEST / f"{module}.rs").write_text(rust)
    subprocess.run(
        ["rustfmt", "--edition", "2024", *sorted(DEST.glob("*.rs"))],
        check=True,
    )


if __name__ == "__main__":
    main()
