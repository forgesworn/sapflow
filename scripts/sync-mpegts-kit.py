#!/usr/bin/env python3
"""Embed the reviewed mpegts-kit source so sapflow crates can ship cleanly."""

from pathlib import Path
import argparse
import re
import subprocess

REV = "474deb3c75941f80f09241c00b6234b0112949f4"
ROOT = Path(__file__).resolve().parents[1]
TARGETS = (
    (ROOT / "crates/sapflow-hls/src/mpegts_kit", "sapflow_hls::mpegts_kit::"),
    (ROOT / "crates/sapflow-client/src/mpegts_kit", "sapflow_client::mpegts_kit::"),
)


def source(repo, path):
    return subprocess.check_output(
        ["git", "-C", repo, "show", f"{REV}:{path}"], text=True
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="local forgesworn/mpegts-kit repository")
    repo = parser.parse_args().checkout

    for dest, crate_prefix in TARGETS:
        dest.mkdir(exist_ok=True)
        (dest / "LICENSE").write_text(source(repo, "LICENSE"))
        for module in ("lib", "crc", "demux", "pes", "psi", "ts"):
            rust = source(repo, f"src/{module}.rs")
            if module == "lib":
                module = "mod"
                anchor = rust.index("#![forbid(unsafe_code)]")
                rust = (
                    "//! The ForgeSworn mpegts-kit demuxer and 188-byte packet writer.\n"
                    f"//! Source <https://github.com/forgesworn/mpegts-kit/tree/{REV}>\n"
                    "//! Regenerate with scripts/sync-mpegts-kit.py.\n"
                    + rust[anchor:]
                )
                rust = rust.replace("#![no_std]\n", "").replace(
                    "extern crate alloc;\n", ""
                )
                # Strip crate-level attributes that belong at crate root when embedded as a module.
                rust = re.sub(
                    r"#!\[cfg_attr\(\s*not\(test\),\s*deny\((?:.|\n)*?\)\s*\)\]\s*",
                    "",
                    rust,
                )
            # Embedding crates already have std. Resolve sibling modules locally.
            rust = re.sub(r'(?m)^[ \t]*#\[cfg\(feature = "alloc"\)\]\n', "", rust)
            rust = rust.replace("use alloc::vec::Vec;\n", "")
            rust = rust.replace("use crate::", "use super::").replace(
                "alloc::vec::Vec", "Vec"
            )
            rust = rust.replace("mpegts_kit::", crate_prefix)
            (dest / f"{module}.rs").write_text(rust)
        subprocess.run(
            ["rustfmt", "--edition", "2024", *sorted(dest.glob("*.rs"))],
            check=True,
        )


if __name__ == "__main__":
    main()
