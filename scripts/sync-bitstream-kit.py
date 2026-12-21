#!/usr/bin/env python3
"""Embed the reviewed bitstream-kit source so sapflow crates can ship cleanly."""

from pathlib import Path
import argparse
import re
import subprocess

REV = "fbc120833cbb0e902fd9aa0891132b16e67a3cd1"
ROOT = Path(__file__).resolve().parents[1]
TARGETS = (
    (ROOT / "crates/sapflow-hls/src/bitstream_kit", "sapflow_hls::bitstream_kit::"),
    (ROOT / "crates/sapflow-client/src/bitstream_kit", "sapflow_client::bitstream_kit::"),
)


def source(repo, path):
    return subprocess.check_output(
        ["git", "-C", repo, "show", f"{REV}:{path}"], text=True
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="local forgesworn/bitstream-kit repository")
    repo = parser.parse_args().checkout

    for dest, crate_prefix in TARGETS:
        dest.mkdir(exist_ok=True)
        (dest / "LICENSE").write_text(source(repo, "LICENSE"))
        for module in ("lib", "bits", "annexb", "h264", "hevc", "av1", "aac", "opus"):
            rust = source(repo, f"src/{module}.rs")
            if module == "lib":
                module = "mod"
                anchor = rust.index("#![forbid(unsafe_code)]")
                rust = (
                    "//! The ForgeSworn bitstream-kit framing and parameter-set parsers.\n"
                    f"//! Source <https://github.com/forgesworn/bitstream-kit/tree/{REV}>\n"
                    "//! Regenerate with scripts/sync-bitstream-kit.py.\n"
                    + rust[anchor:]
                )
                rust = rust.replace("#![no_std]\n", "").replace(
                    "extern crate alloc;\n", ""
                )
                rust = re.sub(
                    r"#!\[cfg_attr\(\s*not\(test\),\s*deny\((?:.|\n)*?\)\s*\)\]\s*",
                    "",
                    rust,
                )
            rust = re.sub(r'(?m)^[ \t]*#\[cfg\(feature = "alloc"\)\]\n', "", rust)
            rust = rust.replace("use alloc::string::String;\n", "")
            rust = rust.replace("use alloc::vec::Vec;\n", "")
            if module != "mod":
                rust = rust.replace("crate::", "super::")
            else:
                rust = rust.replace("use crate::", "use super::")
            rust = rust.replace("alloc::string::String", "String")
            rust = rust.replace("alloc::vec::Vec", "Vec")
            rust = rust.replace("bitstream_kit::", crate_prefix)
            (dest / f"{module}.rs").write_text(rust)
        subprocess.run(
            ["rustfmt", "--edition", "2024", *sorted(dest.glob("*.rs"))],
            check=True,
        )


if __name__ == "__main__":
    main()
