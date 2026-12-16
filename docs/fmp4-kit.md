# Local fMP4 writer comparison

[Mixed header optimisation](#mixed-header-optimisation) covers the latest
measurements. [Shared live parts](#shared-live-parts) describes the first
shared-buffer implementation. The first measurements below describe the
earlier contiguous interface.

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

## Mixed RTMP boundary correction and M4 comparison

The preceding M1 results predate the correction in `35f50cf`. See
[the updated policy](reference.md#mixed-rtmp-boundaries) for the shared HLS
and recording change. The 48 kHz four-second reproduction with the original
kit server retained 185 of 189 AAC packets. The first keyframe previously
waited for its successor before it could stage audio. At disconnect, the
pending picture and AAC at or after its start were discarded.

The [generated recording check](../scripts/check-mixed-rtmp.py) replays one
FLV with real-time stream copy and verifies both tracks with FFmpeg
`-xerror`. It compares each stream's ordered packet SHA-256 values, checks
every adjacent DTS against the preceding duration and compares the SHA-256
of the decoded signed 16-bit PCM to the source FLV. In comparison mode it
also requires identical whole MP4 files and checks measured and excluded
request errors. It uses disposable loopback listeners and temporary media.

```sh
python3 -B scripts/check-mixed-rtmp.py "$KIT"
python3 -B scripts/check-mixed-rtmp.py "$KIT" --rate 44100
ulimit -Sn 16384
python3 -B scripts/check-mixed-rtmp.py "$PREVIOUS" "$KIT" --bench "$VIEWER" --secs 30 --repeat 2
```

Both M1 (FFmpeg 8.0.1) and M4 Max (FFmpeg 8.1.2) passed the four-second
check with 189/189 AAC packets at 48 kHz and 174/174 at 44.1 kHz. Each
retained all 120 pictures. Audio began at zero and video at 21 and 23 ms
respectively. The PCM comparison uses the same decoder for the input and
the recording. These checks cannot identify encoder priming or padding,
establish microphone quality or demonstrate gapless playback across a
real outage.

A fresh M4 fixture using the original 22-second recipe (`--secs 12`
with the viewer and kit server) kept all 1,033 AAC packets and all 660
pictures. The 64 viewers completed 9,216 measured requests without errors.
The first video DTS was 1,890 ticks at 90 kHz, preserving the 21 ms lead.
The whole recording SHA-256 was
`152ee11d5ede121e77ff6c12029a011b39f2d4ea46f2a0bb369e67a2ac927f4e`.
This reproduces the earlier workload with regenerated input.

### Controlled loopback, 16 December 2026

Both M4 Max release builds include the same RTMP fix. The old writer uses
Sapflow `3e751a1` with the changes to `flv.rs`, `muxer.rs` and server
`stream.rs`. The candidate also includes the writer, codec checks, library
and dependency changes from `9689aaf`. Both use arm64 macOS 27.2.1, Rust
1.94.1 and the separate release build commands above. SHA-256 values for
the old server, kit server, viewer, generated FLV, recorded MP4 and decoded
PCM follow in that order.

```text
e68e74e05d765366a8f9f25518c060a5b8052bc13708a16b333b41af5f61ebf9
f097cc7afbe97463feb517d03f973631dac0c7ce456b5940a7106ba0859d7031
bf0d1ca284a765f0056324f96f0ec98f18fd383c70749ae3416fc3c447c50b4b
c09bdc4b9c326ffd64267b2a29209605d34ccd06b0af08b3aa09d9b559d55760
ce5fb3e5c8def255ceb68aca07460b8fe2ab01fd81ebd44df00462d47dccbd37
5a956619ee2f05a9d5dc0bd8eb86c1cfd9356daaa0cbffd470fc3655bd63de6d
```

One generated 40-second 720p30 H.264 and 48 kHz AAC source supplied eight
fresh server processes. Each used Sapflow's HTTP backend with four threads,
recording and a one-second reconnect grace. All 64 simulated HTTP/1.1
viewers fetched media.
Measurement started after four seconds of publishing and two seconds of ramp.
The three one-second CPU samples before the series were 88.82%, 88.24% and
89.90% idle. One-minute load at each start ranged from 2.70 to 4.70. The
machine was shared. CPU below is server user plus system time as a percentage
of one core over the viewer command including ramp. RSS is a single reading
at the end of that command.

| Pair | Writer | Part spread p50 / p95 (ms) | Playlist p95 (ms) | Segment p95 (ms) | CPU | RSS (MiB) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | Previous | 3.2 / 6.7 | 3.5 | 3.0 | 3.79% | 16.0 |
| 1 | Kit | 2.6 / 5.7 | 3.1 | 2.8 | 3.23% | 15.6 |
| 2 | Kit | 2.8 / 6.5 | 3.3 | 3.0 | 3.17% | 16.0 |
| 2 | Previous | 3.1 / 5.6 | 3.4 | 2.9 | 3.35% | 15.6 |
| 3 | Previous | 2.9 / 6.0 | 3.1 | 3.1 | 3.48% | 16.0 |
| 3 | Kit | 3.2 / 6.3 | 3.3 | 3.0 | 3.60% | 16.8 |
| 4 | Kit | 3.0 / 6.3 | 3.7 | 3.3 | 3.54% | 16.2 |
| 4 | Previous | 3.0 / 7.2 | 3.4 | 3.1 | 3.51% | 16.0 |

All eight trials reported 150 parts, mean reach 64/64, 23,040 measured
requests each and zero errors including ramp. Each MP4 kept all 1,876 AAC
packets and 1,200 H.264 pictures. The median of the four reported p95
spreads was 6.35 ms for the previous writer and 6.30 ms for the kit, with
two wins each. The difference is smaller than the viewer's 0.1 ms reporting
step. Median server CPU was 3.50% and 3.39% of one core. Neither measure
shows a consistent winner. Part spread measures the time between first
and last receipt by simulated clients. Capture-to-speaker latency remains
unmeasured.

### Separate viewer host under load

A second ABBA series kept the same M4 servers, publisher, source hash,
recording check and timings. The M1 ran `sapflow-bench --url "$MASTER"
--viewers 64 --full 8 --secs 30 --ramp 2` through a fresh SSH loopback
forward per trial. Eight viewers fetched media and all 64 followed the
playlist. A second SSH channel signalled completion to the harness.
The M1 viewer binary SHA-256 was
`c43fd8ad4114104f34c4aafe6b0f43b0f42964ce24b4cd32b9be712100a57569`.

| Writer | M1 one-minute load | Requests | Parts observed | Mean reach | Part spread p95 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Previous | 348.57 | 11,630 | 135 | 8/8 | 132.9 |
| Kit | 288.70 | 12,713 | 151 | 8/8 | 122.6 |
| Kit | 238.10 | 11,468 | 138 | 7/8 | 321.6 |
| Previous | 214.53 | 11,663 | 141 | 7/8 | 343.7 |

All 47,474 measured requests completed without reported errors. All four
MP4s matched the loopback recording and decoded PCM hashes. The viewer host
was under extreme load, the tunnel shared a single transport, and the number
of parts seen varied. This is a stress observation. It cannot qualify viewer
latency over a production network.

### Verification of the correction

* The workspace passed 923 tests with six ignored on the M1. The HLS
  library also passed all 250 tests separately. Seven new tests cover
  packet timing and order, the 44.1 kHz reconnect boundary, conservative
  fallbacks and payload refusal. Formatting and workspace Clippy with
  `--all-targets -- -D warnings` passed.
* The M4 release kit server passed `scripts/smoke.sh` using Sapflow's
  HTTP backend with four threads. This included SRT and RTMP, encrypted SRT, segment and part
  decode, callbacks, recording, takeover, reconnect and shutdown.
* Debug `flv_ingest`, `muxer_timing` and `ts_ingest` replayed 4, 10 and 5
  fixed inputs respectively on the M4, including the new synthetic mixed
  seed. No sanitizer coverage or mutation campaign is claimed.
* The comparison harness subsequently disconnected child standard input
  to prevent FFmpeg consuming shell input. The 22-second check used this
  revision. The release server and viewer binaries stayed unchanged.

## Shared live parts

Sapflow `49286b6` uses fmp4-kit `2febf50`. The kit still uses safe Rust
with zero external dependencies. Its new `Fragment::header_vec()` reserves
just the MP4 prefix. Sapflow gives the resulting buffer and the original
video and AAC buffers to the playlist. The muxer transfers ownership, so
the run descriptors can expire immediately. Nothing in this change alters
audio encoding, clocks, part duration or the order of the samples.

A typical 66,116-byte mixed part has a 416-byte header and 65,700 media
bytes. The 16 media buffers stay in place. The limit is 22 samples, leaving
room for both headers in 24 vectored write slots. Below 16 KiB, for single
tracks and above the sample limit, the kit still writes one contiguous
buffer. These thresholds bound the number of buffers and avoid applying the
new layout to tiny fragments. They are tuning choices.

`Part.data` now uses the same `SegmentData` type as a complete segment.
Stream its chunks in order. Call `to_bytes()` explicitly for a contiguous
copy of a split part. A full segment clones buffer handles when it closes.
Neither HTTP backend joins the payloads. The recording worker checks the
first chunk against the full length, assembles the recording buffer once and
patches its timestamps there. The byte budgets charge logical lengths.
A retained sample slice can pin extra allocation capacity. Producers should
pass compact buffers.

### Measuring the live part

Apple M4 Max, arm64 macOS, Rust 1.94.1, default release target, 16 December
2026. Run the two modes separately on an otherwise quiet machine.

```sh
cargo build --release --locked -p sapflow-hls --example fmp4-encode-bench
target/release/examples/fmp4-encode-bench --live --iterations 1024 --rounds 12
target/release/examples/fmp4-encode-bench --live-hot --iterations 6000 --rounds 12
```

All four writers consume owned sample vectors. The baseline is the frozen
`3e751a1` direct-mdat writer using mp4-atom. The contiguous kit calls
`encode_part`. Shared uses the muxer's `encode_live_part`. Joined uses
that same function followed immediately by `to_bytes()`. Warm-up checks
compare complete fragments for 16 sequences. Each round checks the total
length and final fragment against the baseline. The starting writer rotates
each round. Timings exclude generating samples and verifying bytes.

* Fresh feeds independently allocated samples and retains 16 complete parts
  per batch. Ready includes sample adaptation, encoding and insertion into
  the batch. Release includes ready time plus dropping all retained bodies.
* Hot uses the same payload allocations repeatedly, preparing fresh owning
  handles before timing. Outputs are dropped immediately except for the final
  byte check. This is closest to the previous contiguous benchmark.

Times are medians of 12 round means in nanoseconds per part. Ratios compare
the original with shared. The frame sizes model compressed content. The
benchmark excludes codec work, segment closure, recording and socket writes.

| Input and measurement | Original | Contiguous kit | Shared | Joined | Speed-up |
| --- | ---: | ---: | ---: | ---: | ---: |
| Mixed, fresh, ready | 2,287.0 | 1,773.4 | 153.6 | 1,888.1 | 14.89× |
| Mixed, fresh, including release | 2,328.4 | 1,813.3 | 338.0 | 1,928.9 | 6.89× |
| Mixed, hot, including release | 1,498.0 | 978.3 | 187.6 | 1,128.5 | 7.99× |
| Large keyframe, fresh, ready | 11,775.2 | 11,252.0 | 155.9 | 11,327.2 | 75.52× |
| Large keyframe, fresh, including release | 11,821.3 | 11,296.6 | 384.8 | 11,371.6 | 30.72× |
| Large keyframe, hot, including release | 9,383.5 | 8,825.5 | 189.7 | 9,008.3 | 49.46× |

Both mixed input modes cleared 5× including release in all 12 paired
rounds. For fresh inputs this saves about 1.99 microseconds per 200 ms part.
Joining again reduces that gain to 1.21×. A caller that needs contiguous
bytes should continue using `encode_part`. The 691,744-byte case has a
512 KiB keyframe. Its larger gain comes from avoiding the larger copy.
One part is made per stream and shared across viewers, so this saving
does not multiply by the viewer count.

The benchmark executable SHA-256 was
`dde6cba369e74daef5a00e946ef1ca10e060aeac4dfe96fa42a00868a964c61c`.
An earlier M4 build measured 6.71× fresh and 8.07× hot on a quieter run.
Heavy concurrent work produced much larger timing ranges on the M1 and
during initial M4 runs. No M1 speed target is inferred from them.

### Checking delivery and sound

Use the original server at `3e751a1` with the same mixed RTMP boundary fixes.
Apply only the changes to `muxer.rs`, `flv.rs` and `stream.rs` from `35f50cf`
to the baseline. Build the release servers and viewer separately. On the
candidate checkout run the following with a file descriptor limit of at
least 512.

```sh
python3 -Bu scripts/check-mixed-rtmp.py target/release/sapflow --rate 44100 --http hyper
python3 -Bu scripts/check-mixed-rtmp.py "$ORIGINAL" target/release/sapflow --bench target/release/sapflow-bench --secs 12
```

The M4 ran both publishers and viewers on loopback. Each 48 kHz trial
uses a 22-second generated source, four HTTP worker threads, recording
enabled and 64 simulated viewers. The 12-second measurement follows a
two-second ramp. The harness then fetches individual parts and compares
them with the complete segment, including Content-Length. The same segment
must be present in the recording since these fixtures start at zero.

| Writer in run order | Requests | Part spread p95 (ms) | Segment p95 (ms) | Server CPU (% of one core) |
| --- | ---: | ---: | ---: | ---: |
| Original | 9,216 | 4.8 | 2.1 | 1.85 |
| Shared | 9,216 | 2.8 | 1.8 | 1.55 |
| Shared | 9,064 | 6.6 | 5.0 | 1.85 |
| Original | 9,216 | 16.4 | 12.0 | 1.83 |

All 36,712 measured requests succeeded with mean reach 64/64. The third
window saw 59 parts and the others saw 60. Every recording retained all
1,033 AAC packets and 660 video frames with matching ordered payload hashes,
continuous track timestamps, successful decode and identical decoded PCM.
Each served set of five parts matched the 334,006-byte segment and recording.
The separate four-second 44.1 kHz Hyper test passed the same checks for
174 AAC packets, 120 frames and a 354,674-byte segment.

Viewer results vary under concurrent load. The earlier ABBA trial on the
same hardware completed 36,864 requests without errors. Its p95 part spreads
were 1.7, 2.0, 1.5 and 1.7 ms. Server CPU in that order was 1.32%, 1.55%,
1.41% and 1.20%. Sending more buffers per viewer has a cost. These short
trials establish no consistent viewer latency or whole-server CPU benefit.
Capture-to-speaker latency was outside the measurement.

SHA-256 digests for the final loopback comparison follow in order of the
original server, shared server, viewer and identical 48 kHz recordings.

```text
e68e74e05d765366a8f9f25518c060a5b8052bc13708a16b333b41af5f61ebf9
f02018e42e3affb4bf0a53760bf056226c2d1de6dbb1671f41706d1631ec02c3
bf0d1ca284a765f0056324f96f0ec98f18fd383c70749ae3416fc3c447c50b4b
152ee11d5ede121e77ff6c12029a011b39f2d4ea46f2a0bb369e67a2ac927f4e
```

Workspace formatting and all-target Clippy with warnings denied passed.
The workspace passed 925 tests with six ignored. The debug fuzz runners
replayed the FLV, muxer timing and TS seeds and stored regressions. The
muxer replay compares mixed chunk output and rebased timestamps with the
contiguous path. This was fixed-input replay without sanitizers. The
release server passed `scripts/smoke.sh` with four own HTTP threads,
including SRT, encrypted SRT, RTMP, reconnect, recording and shutdown.

The standalone kit passed tests with both allocation modes and Clippy.
`python3 -B scripts/check-targets.py --installed` passed 34 builds across
13 targets on the M1, including 12 wire checks per WebAssembly variant.
Cross-compilation alone provides no performance result for those devices.

## Mixed header optimisation

Sapflow `7f5d41c` uses fmp4-kit `5e9a895`. The comparison here is against
the previous **shared** writer at `8e87d70` with kit `2febf50`. Both already
retain the original media. Both use the same 66,116-byte generated part
with six video frames, ten AAC units and a 416-byte prefix.

The new `mixed_header` takes the producer's frame slices. It checks size and
offset limits while writing entries, so the muxer no longer constructs an
array of borrowed sample descriptors. Fixed MP4 fields are emitted together.
Sapflow collects the header and payload handles directly into a shared slice
and uses the checked length. Release builds skip a second length summation.
The existing chunk limit, order, clocks and part API are unchanged. A
sub-16 KiB mixed part extends the header allocation to hold the media, which
can require a reallocation. Single-track parts and parts above the sample
limit still use the general encoder.

### Paired comparison on the M4 Max

Rust 1.94.1, arm64 macOS, 16 December 2026, default release profile.
To isolate the mixed workload, apply only the changes in
`crates/sapflow-hls/examples` from `7f5d41c` to the previous checkout.
Build each with `cargo build --release --locked -p sapflow-hls --example
fmp4-encode-bench`. Use the same two commands for each executable.

```sh
"$BENCH" --live --mixed-only --iterations 2048 --rounds 2
"$BENCH" --live-hot --mixed-only --iterations 8192 --rounds 2
```

Run each input mode for 24 adjacent pairs, alternating which build goes
first. Each pair uses one invocation of each build. The table gives medians
of the 24 invocation means, including all trials. Each invocation checks
the complete output against the original direct-mdat writer. Cross-check
the output lengths and final checksums between builds. Fixture preparation
and byte checks stay outside the timer.

| Mixed part, ns | Previous | New | Time saved | Faster pairs |
| --- | ---: | ---: | ---: | ---: |
| Fresh, ready to serve | 150.47 | 98.54 | 34.5% | 24/24 |
| Fresh, including release | 329.05 | 279.77 | 15.0% | 24/24 |
| Reused, including release | 186.88 | 130.26 | 30.3% | 24/24 |

Fresh includes ownership transfer of independently allocated payloads.
Ready stops after insertion into the batch of 16 retained bodies. Release
includes dropping those bodies. The differences between the fresh medians
are roughly 180 ns in either build, so avoiding more work during header creation
has diminishing returns. Reused input keeps the same backing allocations
warm and drops each output immediately apart from the final verification.

The earlier 338.03 ns fresh result used the full four-writer benchmark.
The matched 329.05 ns result above is the baseline for this change. Initial
exploratory comparisons on a heavily loaded host showed conflicting fresh
results. In the focused comparison the fresh ranges including release were
322.2 to 381.1 ns and 270.8 to 315.0 ns. These are packaging measurements
on one machine. Network writes, recording and player buffering are separate.

Benchmark SHA-256 digests in previous and new order follow.

```text
5dab2b1b5d76ad4e2bae40cb86aa507908dba08c45d5e3e4a626837204d64cd0
960f92425882e3eb0530515f8b0011cd58798e1da93e4ca8856f7089558abc2f
```

### Full writer comparison and delivery

The full 12-round benchmark rotates four writers and includes a large
keyframe workload between mixed rounds. Its reference is the earlier
mp4-atom writer at `3e751a1`. For 1,024 fresh mixed parts per round,
including release, it measured 3,791.3 ns for mp4-atom and 391.9 ns for
the new shared writer (9.67×). With 6,000 reused inputs the corresponding
figures were 1,974.7 and 160.0 ns (12.34×). The fresh shared rounds ranged
from 281.0 to 648.9 ns under concurrent load. Comparing that median directly
with a different machine load or the focused measurement would mix methods.

A second full comparison interleaved the two shared builds. Each mode ran
four pairs of four-round invocations, alternating which executable started
each pair. Both executables used the same harness with `--mixed-only` omitted.
The 16 round means per build include the original and contiguous controls
interspersed with both mixed workloads. These medians include release.

| Mixed part | Previous (ns) | New (ns) | Time saved | Faster rounds | New vs mp4-atom |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fresh | 362.1 | 292.9 | 19.1% | 16/16 | 8.34× |
| Reused | 192.0 | 134.5 | 29.9% | 16/16 | 12.10× |

Fresh ready time also fell from 161.4 to 104.4 ns. Forcing contiguous
output after sharing still cost 1,942 ns per fresh part. The contiguous
kit produced it directly in 1,866.5 ns. Use the shared path where the
consumer accepts multiple buffers.

The same loopback test as [the previous delivery check](#checking-delivery-and-sound)
ran on the M4 with the previous shared server and this revision. Both used
the own HTTP backend, four worker threads, 48 kHz audio and recording.
Each trial drove 64 simulated viewers for 12 measured seconds after ramp-up.

| Writer in order | Requests | Reach | Part spread p95 (ms) | Server CPU (% of one core) |
| --- | ---: | ---: | ---: | ---: |
| Previous shared | 9,307 | 64/64 | 1.7 | 1.67 |
| New shared | 9,216 | 64/64 | 1.4 | 1.62 |
| New shared | 9,216 | 64/64 | 1.5 | 1.34 |
| Previous shared | 9,216 | 64/64 | 1.7 | 1.13 |

All 36,955 measured requests succeeded. In every trial five part responses
matched the complete 334,006-byte segment and the recording. All four MP4
files matched byte for byte. Each retained all 1,033 AAC packets and 660
video frames in order with continuous track timestamps and matching
decoded audio. The 44.1 kHz Hyper check also passed with 174 AAC packets,
120 video frames and a 354,674-byte segment. The short loopback results
give no basis for a claim about end-to-end viewer latency.

The following SHA-256 digests identify the previous server, new server and
identical 48 kHz recordings.

```text
f02018e42e3affb4bf0a53760bf056226c2d1de6dbb1671f41706d1631ec02c3
d0b702eaa84d64541253a723c10dbe3fc2409b4dee76fe73f03e95ebadc8f742
cca0441f715b520b28be8291ac287401137642c610f686c2c420a60e59b2044e
```

The standalone crate passed tests and Clippy with both feature sets.
The installed-target script completed 34 builds across 13 targets, including
13 wire checks per native and WebAssembly variant. The two RISC-V targets
were unavailable. Performance measurements here apply only to the M4 Max.

Sapflow passed formatting, all-target Clippy and 926 workspace tests with
six ignored. The FLV, muxer timing and TS debug fuzz runners replayed their
fixed seeds and regressions. The release server passed `scripts/smoke.sh`
with four own HTTP threads, including RTMP, SRT, encryption, recording,
reconnect and shutdown.

## Recycling mixed live buffers

Sapflow owns the incoming bytes and the playlist window. The standalone
fmp4-kit at `5e9a895` and its vendored source are unchanged. This work adds
no dependency, platform-specific code or unsafe Rust.

The muxer drains only the samples that belong to the closing part, retaining
the vectors and any later AAC samples. It releases oversized vector storage
once the outstanding samples fit into 64 slots. Segment closure reserves
the chunk list in one pass over the parts. Borrowed AAC goes through one
admission check before allocation. A complete single AVC slice with a
four-byte length already has the required form. Other access units still
use the converter, including parameter sets, delimiters and multiple NALs.

The mixed path packs borrowed packets up to 16 KiB into 64 KiB buffers.
Each packet is frozen before publication. Eviction releases the playlist's
part references and examines up to 128 chunks. An outstanding segment or
segment body skips reclamation. An outstanding part or byte slice prevents
reuse of the corresponding allocation. The pool accepts only uniquely
owned buffers that rewind to exactly 64 KiB without growth. A stream
can keep six spares (384 KiB) and one active buffer. Reader-held storage
and unused space in live buffers are additional. Retaining one small
sample can pin neighbouring packets. Ending a run clears the pool.

### FLV ingest through playlist eviction

On 16 December 2026 the M4 Max ran arm64 macOS 27.2 and Rust 1.94.1.
Compare `f889ebf` with `cc17c91` using the same
`crates/sapflow-hls/examples/mixed-ingest-bench.rs` in both builds.

```sh
cargo build --release --locked -p sapflow-hls --example mixed-ingest-bench
for profile in variable fixed; do
  target/release/examples/mixed-ingest-bench "$profile" 3600
  /usr/bin/time -l target/release/examples/mixed-ingest-bench "$profile" 3600 --cuts
done
```

The harness supplies synthetic FLV tags at 30 fps, one keyframe per second,
and 48 kHz AAC with 1,024 samples per packet. Variable sizes span roughly
3 to 15 kB for ordinary pictures, 48 to 95 kB for keyframes and 200 to
439 bytes for AAC. Fixed sizes are 9,000, 48,000 and 320 bytes. After
28 simulated seconds of warm-up each timed invocation advances a further
hour without pacing, closing 18,000 parts. Input preparation, verification
and the final destruction of the 24-segment window are outside the timer.
The timer includes ingest, sample allocation, sealing, assembly and expiry.
Both builds must agree on the part count, final window length and SHA-256
over part IDs and bytes. Each segment must also match its constituent parts.

Use 24 adjacent pairs per profile, alternating the first executable.
The numbers below are the medians of the per-invocation elapsed times
divided by the part count. The previous and new builds agreed on every
output check. The final variable and fixed windows contained 8,387,955
and 7,827,600 bytes respectively.

| Input sizes | Previous ns/part | New ns/part | Time saved | New faster |
| --- | ---: | ---: | ---: | ---: |
| Variable | 2,927.53 | 1,993.33 | 31.9% | 24/24 |
| Fixed | 2,583.03 | 1,904.36 | 26.3% | 24/24 |

Variable invocation means ranged from 2,830 to 3,763 ns before and 1,962
to 2,112 ns after. The fixed ranges were 2,548 to 2,694 ns and 1,890 to
2,040 ns. In an earlier ten-pair experiment, adding the spare pool to
shared buffers saved about 2% on its own. Most of the gain came from
avoiding small allocations in the first place.

Measure `--cuts` separately for 12 alternating pairs per profile.
This times the video call on each keyframe, including the segment cut
and eviction. Each percentile is the median of 12 run percentiles over
3,600 calls each. RSS is the median peak of the entire benchmark process
including synthetic inputs and verification.

| Profile and build | p50 µs | p95 µs | p99 µs | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: |
| Variable previous | 3.833 | 4.291 | 4.709 | 14.48 |
| Variable new | 2.292 | 2.667 | 2.834 | 13.27 |
| Fixed previous | 3.292 | 3.791 | 4.125 | 13.58 |
| Fixed new | 1.959 | 2.083 | 2.459 | 12.92 |

The earlier [writer-only method](#paired-comparison-on-the-m4-max) gave
317.78 to 309.08 ns for fresh buffers and 150.76 to 145.27 ns for reused
ones, including release. The new writer won 16 and 19 of 24 pairs
respectively. Fresh invocation means varied from 273 to 910 ns before and
262 to 720 ns after. Those small differences do not establish a material
change in the standalone writer. This optimisation targets Sapflow's
allocation and playlist lifecycle.

SHA-256 of the previous and new ingest benchmark executables follows.

```text
8bb2ee0deac77bf5dfdedd4a77debad6b3b48ccc3617d80f67feaa7cdabd766d
eceb8d63088188bd00f39276174ccac61d884fb31106f904e58aadb34c1fb6ca
```

### Mixed recording and 64-viewer delivery across eviction

Build the servers and viewer separately as above. Use FFmpeg 8.1.2 and
`scripts/check-mixed-rtmp.py` with the 44.1 kHz Hyper command above.
For each candidate, compare against the server at `f889ebf`.

```sh
python3 -Bu scripts/check-mixed-rtmp.py "$PREVIOUS" target/release/sapflow --bench target/release/sapflow-bench --secs 30
python3 -Bu scripts/check-mixed-rtmp.py target/release/sapflow "$PREVIOUS" --bench target/release/sapflow-bench --secs 30
```

The paired trials used Sapflow's own HTTP backend with four threads.
Each ran 64 simulated viewers for 30 measured seconds and recorded the same
40-second 720p30, 48 kHz stream across the default 24-segment window.
Each command runs four trials in ABBA order. The table gives medians of
four trials per build in each comparison, with server CPU as a percentage
of one core. Part spread measures the time between the first and last
viewer receiving a part.

| Comparison | Build | Part spread p95 ms | Segment p99 ms | CPU % | Final RSS MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| First | Previous | 4.45 | 2.85 | 3.07 | 17.0 |
| First | Recycling | 4.70 | 3.25 | 3.78 | 17.0 |
| Second | Previous | 4.70 | 3.20 | 3.64 | 16.9 |
| Second | Recycling and batching | 4.60 | 2.95 | 3.50 | 17.0 |

Recycling alone used more server CPU and showed higher p99 segment time
in both orders. The previous HTTP batch held 24 buffers, enough for the
header and one part. `0097943` offers up to 116 buffers, enough for
the HTTP header and five full parts. This uses 1,856 bytes of stack for
the slice array on arm64. A short write, a blocked socket or a longer
segment still resumes at the exact byte offset.

The combined build improved the trial medians slightly against its own
control, though the ranges overlap. Segment p99 ranged from 2.9 to 3.5 ms
before and 2.4 to 3.8 ms after. The two comparisons ran at different times
under changing load. None of these measurements establish a reduction in
glass-to-glass latency.

All 184,320 measured requests in the final comparison succeeded, as did
the 184,320 in the first. Every trial reached all 64 viewers on 150 parts.
Five served parts matched the 343,557-byte segment and its recording.
All 16 files matched byte for byte, with all 1,876 AAC packets and 1,200
video frames in order, continuous track timestamps and identical decoded
audio to the source. The separate 44.1 kHz Hyper check passed with
174 AAC packets, 120 video frames and a 354,674-byte segment.

SHA-256 values identify the previous server, recycling alone, the final
server and the 48 kHz recordings, in that order.

```text
d0b702eaa84d64541253a723c10dbe3fc2409b4dee76fe73f03e95ebadc8f742
a860a4ab4640eaf4df4e8c2d489f86dc9ca2683c88933ef46a3ecb5957d1d6d6
f002291354e7e411884609287c8111c422f98b451a97cff7b5fb09fb20ac7efb
ce5fb3e5c8def255ceb68aca07460b8fe2ab01fd81ebd44df00462d47dccbd37
```

The final revision passed formatting, all-target Clippy and 930 workspace
tests with six ignored. The FLV, muxer timing and TS fuzz runners replayed
the fixed seeds and regressions. The release smoke test passed with four
own HTTP threads, including RTMP, SRT, recording, reconnect and shutdown.
Performance figures apply to this M4 Max under local load.
