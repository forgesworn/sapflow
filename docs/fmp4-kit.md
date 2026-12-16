# Local fMP4 writer comparison

Sapflow `9689aaf` integrates the MIT [fmp4-kit snapshot](../vendor/fmp4-kit/SOURCE.md)
from `7dc28ca`. The baseline is Sapflow `3e751a1`, which already writes media
directly into the final fragment. Both use the same muxer, playlist policy,
recording logic and contiguous `Bytes` interface.

The kit encodes initialisation segments and fragments. Sapflow supplies the
stream configuration, edit windows and confirmed final audio duration. A
typical 200 ms mixed part borrows six video and ten AAC payloads. Up to 32
sample descriptors fit on the stack. Longer parts reserve a descriptor array.
The contiguous path copies each coded sample once into the final allocation.
Viewer writes and recording still use Sapflow's existing buffers.

## Compatibility

* The stream profile accepts one active run per declared track, in either order.
  All-empty input keeps the old sequence-only fragment. Unknown or repeated
  active tracks return empty bytes. The previous public helper could serialise
  undeclared or repeated tracks. Sapflow does not emit those layouts.
* Parameter sets must have the correct NAL types and fit 16-bit lengths.
  The declared AAC rate must agree with its frequency index. Existing indexed
  signalling, including the legacy 16.16 rate limit, stays intact. Edited
  headers still require 48 kHz mono AAC-LC.
* The [header regression](../crates/sapflow-hls/tests/fmp4_wire.rs) hashes
  12,501 length-prefixed headers. The digest was obtained by linking the same
  generator against each release library separately. It matched for all
  indexed two-byte field combinations tested, fixed-width file durations,
  mixed native edits and audio-only edits. This checks metadata bytes. Some
  field combinations are outside playable codec profiles.
* Independent `mp4-atom` tests cover track order, empty runs, signed offsets,
  extended decode times, roll signalling, final AAC trims, rebasing and
  descriptor storage boundaries. The decoder and old encoder remain development
  dependencies only. Cargo's normal and build graphs for `sapflow`,
  `sapflow-hls` and `sapflow-ffi` exclude `mp4-atom`. The generated server
  inventory removes 13 entries and adds the kit's MIT notice.
* The local path keeps this checkout self-contained. Publishing `sapflow-hls`
  to a registry would first require a published matching library or a change
  to the packaging plan.

## Release measurements

Apple M1, arm64 macOS 14.6.1, rustc 1.94.1, default target CPU, thin LTO,
one code generation unit. Build the server and viewer separately to keep the
viewer's HTTP features out of the measured server.

```sh
cargo build --release --locked -p sapflow
cargo build --release --locked -p sapflow-bench
cargo run --release --locked -p sapflow-hls --example fmp4-encode-bench -- --iterations 3000 --rounds 12
```

The release executable shrank from 3,597,792 to 3,415,520 bytes (5.1%).
SHA-256 for the two server binaries, baseline first, then candidate, then
the fragment benchmark executable.

```text
3414d8a9fb9fbd4a2ddf95fab0ad59bee38bc1c250a7cafc01c6c1ed4e11839d
9ca66e8d71a1bfc5ec68d7ad7fdabc11644bedf8e9e6c96e633471363ddb2d07
a27385947421ea681129dab39f836139e630682446b252d8b798f7b3ccbfd26e
```

The table reports the median of 12 batch means in nanoseconds per part.
Each batch encodes 3,000 parts, alternating the first writer each round.
Timing includes allocation, Sapflow's sample adaptation, writing and drop.
Generated payloads, warm-up comparisons and final byte checks are outside
the timer.

| Payload model | Output bytes | Previous | Kit | Reduction | Faster rounds |
| --- | ---: | ---: | ---: | ---: | ---: |
| Mixed 720p, six video and ten audio | 66,116 | 2,167.5 | 1,232.9 | 43.1% | 11/12 |
| Mixed with a 512 KiB keyframe | 691,744 | 19,025.9 | 18,390.8 | 3.3% | 6/12 |
| Ten AAC units | 3,456 | 777.2 | 171.0 | 78.0% | 12/12 |
| One small AAC unit | 144 | 497.0 | 64.9 | 86.9% | 12/12 |

The mixed gain saves roughly 0.93 microseconds per typical part. Large
keyframes showed no consistent win. The workload measures serialisation,
with no compression or network activity.

## Viewer delivery and recording

Six bounded loopback trials used the release server with four threads in
Sapflow's own HTTP backend, recording enabled and one second of reconnect
grace. FFmpeg 8.0.1 generated a 22 second FLV fixture per series from
`testsrc2` (1280x720, 30 fps, libx264 veryfast, zerolatency, three threads,
GOP 30, 2.5 Mbit/s) and a 440 Hz sine (48 kHz mono AAC, 128 kbit/s).
Each trial replayed that series' file at real time over RTMP with stream
copy. Four seconds after starting the publisher, the viewer command was
`sapflow-bench --url "$MASTER" --viewers 64 --secs 12 --ramp 2`.
The first series reversed the order after one pair. A second series used
a fresh fixture for packet-level checks.

| Series | Writer | Requests | Mean reach | Part spread p50 / p95 (ms) | Playlist p95 (ms) | Segment p95 (ms) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | Previous | 9,368 | 64/64 | 1.8 / 7.9 | 3.4 | 3.8 |
| 1 | Kit | 9,368 | 64/64 | 5.8 / 25.1 | 10.7 | 13.6 |
| 1 | Kit | 9,366 | 64/64 | 2.3 / 15.0 | 6.6 | 9.6 |
| 1 | Previous | 9,354 | 64/64 | 8.7 / 46.6 | 18.2 | 18.0 |
| 2 | Kit | 9,341 | 64/64 | 8.0 / 26.5 | 15.0 | 19.1 |
| 2 | Previous | 9,388 | 63/64 | 3.6 / 15.3 | 8.4 | 9.5 |

All 56,185 measured requests completed without reported errors. Spread
measures first to last receipt of the same part on this shared machine.
The kit was slower in two of three adjacent pairs on p95 spread. The previous
writer ranged from 7.9 to 46.6 ms. These short trials cannot establish a
viewer latency improvement or rule out a regression. Repeat with separate
load generation and longer interleaved runs before a rollout decision.

Both tracks decoded with FFmpeg in every recording. Entire MP4 files were
byte-identical within each series across both writers. Recording SHA-256
digests in series order were

```text
3fa809e6bd687db686a782c59ef5153304a9d3954a04e9b8fd8553eadcf94c4f
94cb9f5f21da5efd0eddb3a2677566da062e53d5481ec5c07c916c02bf603a9c
```

Series 2 used `ffprobe -show_packets -show_data_hash sha256` on each track
of the FLV and the two recordings. Both recordings contain the exact ordered
AAC packets at zero-based indices 2 through 1030 of 1033 and H.264 packets
0 through 658 of 660. Every retained packet's DTS plus duration equals the
next DTS in its track. The first and last two audio packets and final video
packet are absent in both builds. This experiment leaves Sapflow's existing
start and disconnect policy unchanged. In particular, `Muxer::interrupt`
drops the pending video frame whose duration is unknown. Packet equality does
not establish sample-accurate audio at either boundary.

## Checks and scope

* `cargo test --workspace --locked` passed 916 tests with six ignored.
  `cargo clippy --workspace --all-targets --locked -- -D warnings`,
  `cargo fmt --all --check` and licence inventory regeneration passed.
* Debug libFuzzer binaries replayed the ten parser seeds and regressions and
  ten muxer timing seeds with `-runs=0`. Only corpus replay was measured.
* `SAPFLOW_BIN=./target/release/sapflow SAPFLOW_HTTP_IMPL=own SAPFLOW_HTTP_THREADS=4 bash scripts/smoke.sh`
  passed SRT, RTMP, encrypted publish, callbacks, LL-HLS segments and parts,
  recording decode, reconnect into one recording and clean shutdown.
* The standalone kit passed 17 tests in each allocation mode. Its installed
  target probe compiled 34 configurations across 13 targets. The 12 wire
  checks executed on native arm64 macOS and WebAssembly. The two RISC-V
  targets were unavailable. The integrated server was run only on this Mac.

Production HTTP, native device playback, real gig audio and cross-machine
latency remain unverified. No publication or deployment was performed.
