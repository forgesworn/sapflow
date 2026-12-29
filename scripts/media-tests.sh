#!/usr/bin/env bash
# The tests that need FFmpeg (7 or later), ffprobe and srt-live-transmit. Not
# the hardware transcoder's, which also need a Mac: their command is in
# docs/stage2-hardware-transcoding.md.
#
# `cargo test --workspace` does not show that they pass: without the tools some
# return early and still report ok, and the rest are #[ignore]d. Here a missing
# tool is a failure.
set -euo pipefail
cd "$(dirname "$0")/.."

for bin in ffmpeg ffprobe srt-live-transmit; do
  command -v "$bin" >/dev/null || { echo "missing $bin" >&2; exit 1; }
done
export SAPFLOW_REQUIRE_FFMPEG=1

# Every test in the crates that have such tests: a new test needs no entry
# here, a new crate does. Left out are a benchmark and two fuzz seed writers.
cargo test --locked -p sapflow -p sapflow-hls -p sapflow-client -- --include-ignored \
  --skip conventional_playlist_cache_microbenchmark \
  --skip write_opus_evidence \
  --skip write_fmp4_read_fuzz_seeds
cargo test --locked --manifest-path examples/standalone-remux-consumer/Cargo.toml --target-dir target
