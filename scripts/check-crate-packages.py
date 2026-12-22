#!/usr/bin/env python3
"""Verify publishable Sapflow workspace crates package cleanly (LQ5)."""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
LIBRARY_PACKAGES = ["sapflow-core", "sapflow-srt", "sapflow-hls", "sapflow-rtmp"]
ALL_PACKAGES = [*LIBRARY_PACKAGES, "sapflow"]


def run(cmd: list[str], extra_env: dict[str, str] | None = None) -> None:
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=ROOT, env=env, check=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--allow-dirty", action="store_true")
    parser.add_argument(
        "--include-server-dry-run",
        action="store_true",
        help="Include `sapflow` binary crate in `cargo publish --dry-run` (requires WHIP deps on crates.io)",
    )
    args = parser.parse_args()
    dirty = ["--allow-dirty"] if args.allow_dirty else []

    # Remove any stale target/package directory so cargo package validates cleanly.
    pkg_dir = ROOT / "target" / "package"
    if pkg_dir.exists():
        shutil.rmtree(pkg_dir)

    for pkg in ALL_PACKAGES:
        run(
            ["cargo", "doc", "--no-deps", "--offline", "--locked", "-p", pkg],
            {"RUSTDOCFLAGS": "-D warnings"},
        )
        run(["cargo", "package", "--list", "--offline", "--locked", *dirty, "-p", pkg])

    dry_pkgs = ALL_PACKAGES if args.include_server_dry_run else LIBRARY_PACKAGES
    dry_cmd = ["cargo", "publish", "--locked", "--dry-run", *dirty]
    for pkg in dry_pkgs:
        dry_cmd.extend(["-p", pkg])
    run(dry_cmd)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
