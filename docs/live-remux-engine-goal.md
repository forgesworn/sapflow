# Live remux engine goal

Deliver a high-performance, low-latency, high-throughput live remuxing and
packaging engine built from standalone, zero-dependency, `no_std`-capable MIT
Rust kits (`#![forbid(unsafe_code)]`), consumed by `sapflow` and
`sapflow-studio` and measured head-to-head against FFmpeg on matched live remux
workloads.

This goal extends the library programme in
[library-quality-plan.md](library-quality-plan.md) without modifying or waiving
the open origin, recording, TV or mobile gates in [GOALS.md](../GOALS.md) and
[delivery-plan.md](delivery-plan.md).

## Baseline (`origin/main` at `bcc1085`)

- **Owned sans-IO transport and packaging:** `sapflow-srt` (AES-128/256-CTR),
  `sapflow-rtmp` (legacy FLV publish and client), `sapflow-dtls`, `sapflow-rtp`
  and `sapflow-whip` (ICE-lite, STUN, SDP, DTLS-SRTP and RTP for H.264 and
  Opus), `sapflow-hls` (LL-HLS playlists, Apple rules and muxing), and the Mio
  HTTP/1.1 viewer loop in `sapflow-server`.
- **Owned fMP4 writer:** `forgesworn/fmp4-kit` v0.1.0 is `no_std`, forbids
  `unsafe`, has zero third-party dependencies and writes H.264, AAC-LC and
  48 kHz Opus fragments with vectored or owned output. It is synced into
  `crates/sapflow-hls/src/fmp4_kit` via `scripts/sync-fmp4-kit.py` (PR #153,
  `f76e970`); see [fmp4-kit.md](fmp4-kit.md).
- **Remaining third-party parser dependencies and gaps:** `mpeg2ts` (0.6.1),
  `h264-reader` (0.10.0) and `adts-reader` (0.4.0) remain in normal
  dependencies of `sapflow-hls` and `sapflow-client`; `mp4-atom` remains in
  `sapflow-hls` dev-dependencies and in `sapflow-studio`'s `studio-stream`
  crate (`listen.rs`) for fMP4 decoding. Pipeline support does not yet cover
  HEVC, AV1 or Enhanced RTMP, and no head-to-head benchmark suite compares
  `sapflow` against FFmpeg on matched live remuxing.

## Non-goals and boundaries

- No general-purpose FFmpeg replacement: archival container breadth (MKV, WebM,
  AVI, MOV, Ogg), subtitle ecosystems and `libavfilter`-style filter graphs
  are out of scope.
- No software video encoders or decoders (`x264`, `dav1d`, `SVT-AV1`
  equivalents).
- Hardware-first zero-copy transcoding (VideoToolbox/Metal, MediaCodec/Vulkan,
  NVENC/NVDEC, VAAPI and Vulkan Video) is explicitly deferred to a separate
  Stage 2 in an isolated FFI crate after this goal completes and an ABR or
  desktop transcode requirement justifies it.
- Every kit must keep `#![forbid(unsafe_code)]`, and `sapflow` keeps
  `unsafe_code = "deny"` outside reviewed C ABI modules.
- No weakening or bypassing of existing origin, recording, TV or mobile
  acceptance gates.

## Kit design contract

Each kit follows the contract established by `forgesworn/fmp4-kit`:

1. Standalone MIT repository under `forgesworn/*`, Rust edition 2024, MSRV
   1.94, `no_std` with optional `alloc`, `#![forbid(unsafe_code)]`,
   `#![deny(missing_docs)]` and zero runtime, build or test dependencies in
   the core crate.
2. No panicking constructs outside tests (`unwrap`, `expect`, `panic!` and
   unchecked indexing denied by lint).
3. Explicit bounds on nesting, packet/box sizes, queues and sample counts;
   zero-copy or borrowed/vectored slices where sink I/O benefits alongside
   exact-sized owned allocation paths.
4. Synced into `sapflow` via reviewable pinned scripts (matching
   `scripts/sync-fmp4-kit.py`) and consumed by `sapflow-studio` via pinned
   revisions or tagged releases.
5. FFmpeg and existing third-party crates (`mp4-atom`, `mpeg2ts`,
   `h264-reader`, `adts-reader`) remain differential references in tests until
   each kit proves byte or decoded-frame parity and matches or beats them in
   paired benchmarks.

## Milestones

Measure first, then replace only proven bottlenecks or parser dependencies with
clean, bounded kits.

### M1: Head-to-head FFmpeg remux benchmark harness

Build a repeatable paired benchmark comparing `sapflow` and its packaging
hot paths against a pinned FFmpeg 8.x release on identical generated H.264+AAC
(and Opus where applicable) streams.

- **Workloads:**
  1. Single-stream live remux latency, CPU and peak RSS: MPEG-TS over SRT and
     FLV over RTMP into fMP4/LL-HLS versus `ffmpeg -c copy`.
  2. Multi-stream server density: 10 and 50 concurrent live streams on macOS
     Arm64 and Linux x86-64/Arm64.
  3. Isolated TS and bitstream framing throughput: microseconds and allocations
     per part to rank whether `mpeg2ts`, `h264-reader` or `adts-reader` is
     the primary bottleneck.
- **Method:** alternating A/B and B/A pairs, separate cold and warm windows,
  exact revisions and binary hashes recorded, independent FFmpeg
  `-v error -xerror -f framemd5` decode verification, generated fixtures only.
- **Test hosts:** use the Apple M4 Max test host as the repeatable macOS Arm64
  platform for paired Sapflow versus FFmpeg comparisons (matching
  [performance-exercise.md](performance-exercise.md)), alongside Linux x86-64
  and Arm64 runs. Transfer only the compiled ARM64 release binaries and
  benchmark script to the M4 (without copying source trees, toolchains or
  build directories), or reuse an existing checkout and `target/` if already
  present. Record M4 host load and existing unrelated workloads while leaving
  unrelated services and emulators untouched, verify binary SHA-256 hashes,
  and remove task-owned transferred binaries and scratch outputs on the M4 once
  scalar receipts are recorded.
- **Done when:** the harness runs cleanly from a fresh checkout on macOS and
  Linux, commits scalar medians, p99 values, win counts and caveats to `docs/`,
  and ranks M2 to M5 targets by measured impact.
- **Status (2026-12-20, done on Apple M4 Max and Linux Arm64):**
  [remux-hotpath-bench.rs](../crates/sapflow-hls/examples/remux-hotpath-bench.rs)
  and [bench-ffmpeg-remux.py](../scripts/bench-ffmpeg-remux.py) are in place,
  with paired results recorded in
  [ffmpeg-remux-benchmark-2026-12-20.md](ffmpeg-remux-benchmark-2026-12-20.md).
  All outputs passed independent `ffmpeg -v error -xerror -f framemd5` decode
  checks. Across M4 and Linux Arm64, `sapflow` won every SRT, RTMP and 10/50-stream
  density pair on latency, CPU and RSS; isolated profiling ranked
  `TsIngest`/`mpeg2ts` (`314.3` allocs/part, `76.17 us/part` on M4) and
  `h264-reader` (`30.4` allocs/part, `11.30 us/part` on M4) ahead of
  `fmp4-kit` (`2.0` allocs/part, `1.37 us/part`) and `adts-reader`
  (`0.11 us/part`). Native Linux x86-64 confirmation remains open.

### M2: `fmp4-kit` demux / read side

Extend `forgesworn/fmp4-kit` with a bounded, zero-copy `no_std` fMP4 parser
covering `ftyp`, `moov`/`trak`/`mdia`/`stsd`/`avcC`/`esds`/`dOps`,
`moof`/`mfhd`/`traf`/`tfhd`/`tfdt`/`trun` and `mdat`, feature-gated if needed
so writer-only callers keep their minimal footprint.

- Enforce strict box nesting, size and sample-count bounds; fuzz every parser
  entry point for 20 minutes clean with committed regression seeds.
- Replace `mp4-atom` in `sapflow-studio`'s `studio-stream` (`listen.rs`) and
  add differential tests against `mp4-atom` and FFmpeg in `sapflow-hls`.
- **Done when:** `fmp4-kit` parses all `sapflow` live parts/recordings and
  generated FFmpeg fMP4 fixtures identically to `mp4-atom`, passes 20-minute
  fuzzing cleanly, `mp4-atom` is removed from `studio-stream` normal
  dependencies, and paired benchmarks show no CPU or allocation regression.
- **Status (2026-12-20, done):** `fmp4-kit` (`v0.2.0`, `bd8bb6a`, parser
  source as `e5e06a3`) adds bounded, zero-copy `fmp4_kit::read` (`no_std`,
  `#![forbid(unsafe_code)]`, zero third-party dependencies), verified across 34
  builds on 13 targets. `sapflow-hls` syncs `read.rs` via
  `scripts/sync-fmp4-kit.py` and passes field-for-field and byte-for-byte
  differential tests against `mp4-atom` on Sapflow and FFmpeg 8.0.1 H.264+AAC/Opus
  fMP4 streams. Both `fmp4_kit_init` (`103,995,662` execs in `1,201 s`) and
  `fmp4_kit_fragment` (`121,531,757` execs in `1,201 s`) passed clean under ASan
  with overflow checks. `sapflow-studio` (`main` `d5c88b9`) replaces `mp4-atom`
  in `studio-stream` (`listen.rs`) using the tagged `fmp4-kit` `v0.2.0` release.
  Paired benchmarks in [fmp4-kit.md](fmp4-kit.md) show `0.0` heap allocations
  per parse on Linux Arm64 (`12`–`27` for `mp4-atom`) and `24/24` M4 Max wins
  (`5.83×`–`803.16×` faster).

### M3: `mpegts-kit` (replacing `mpeg2ts`)

Proceed when M1 profiling confirms the gain or priority of replacing
`mpeg2ts` in `sapflow-hls` and `sapflow-client`.

- **Demuxer:** sync recovery, PAT/PMT handling, bounded PES assembly
  preserving `MAX_PES_BYTES`/`MAX_PENDING_PES_BYTES` and startup caps, 33-bit
  PCR/PTS/DTS unwrapping, H.264/HEVC/AV1/AAC/Opus stream types, and
  corrupt-packet drop with clean resync.
- **Muxer:** pull-driven 7-packet (1,316-byte) chunk emission, direct
  continuation writes without full-PES staging, bounded metadata reuse and
  PAT/PMT/PCR cadence.
- Differential tests against `mpeg2ts` and FFmpeg across clean, truncated,
  lossy and multi-codec streams, plus clean 20-minute fuzz runs for demuxer
  and muxer.
- **Done when:** all `sapflow` tests and `scripts/smoke.sh` pass with
  independent FFmpeg decode parity, fuzzing is clean for 20 minutes per
  target, `cargo tree -e normal` has no `mpeg2ts` in `sapflow-hls` or
  `sapflow-client`, and M1 paired runs show equal or better CPU, RSS and tail
  latency.
- **Status (2026-12-21, done):** `forgesworn/mpegts-kit` (`474deb3`) is
  implemented (`#![no_std]` + optional `alloc`, `#![forbid(unsafe_code)]`,
  `#![deny(missing_docs)]`, zero third-party dependencies, 34 builds across 13
  targets) and embedded into `sapflow-hls` and `sapflow-client` via
  `scripts/sync-mpegts-kit.py`. `mpeg2ts` is absent from all normal dependencies
  and `THIRD_PARTY_LICENSES.txt`; differential tests, FFmpeg decode checks, all
  21/21 `sapflow-hls` golden digests, and all workspace tests pass (`scripts/smoke.sh`
  passed all SRT/RTMP/LL-HLS/recording gates; WHIP smoke requires FFmpeg 8.1+
  `-whip_flags` absent on local FFmpeg 8.0.1). ASan + overflow fuzzing passed
  clean across `mpegts_kit_demux` (`10,597,260` runs, `1,201 s`), `ts_ingest`
  (`20,711` runs, `61 s`), and `mpegts_kit_mux` (`110,273,227` runs, `1,201 s`).
  On Apple M4 Max against `origin/main`, `ts-demux` ran `8.302x` faster
  (`4.312` vs `35.794 us/part`, `6/6` wins), `ts-full` `3.296x` faster (`25.026`
  vs `82.491 us/part`, `6/6`), `ts-ingest-bench` `4.181x` faster (`78.949` vs
  `330.118 ms`, `10/10`), and `mpegts-mux-bench` `1.278x` to `1.703x` faster across
  all workloads (`10/10` wins on each); Linux Arm64 `LD_PRELOAD` allocs fell from
  `57.693` to `0.127` allocs/part on `ts-demux` (`454x`) and `314.347` to
  `61.320` on `ts-full` (`5.1x`). See [mpegts-kit.md](mpegts-kit.md).

### M4: `bitstream-kit` (replacing `h264-reader` and `adts-reader`)

Build `forgesworn/bitstream-kit` for zero-dependency framing and parameter-set
handling across modern live codecs:

- **H.264:** Annex-B to/from AVCC framing, bounded SPS/PPS parsing (profile,
  compatibility, level, dimensions, FPS, IDR detection) and `avcC` read/write.
- **HEVC:** Annex-B to/from HVCC framing, VPS/SPS/PPS extraction, `hvcC`
  read/write, IRAP/keyframe detection and RFC 6381 codec strings.
- **AV1:** OBU framing, sequence header parsing, `av1C` read/write, keyframe
  detection and RFC 6381 codec strings.
- **AAC:** ADTS split/write and `AudioSpecificConfig` (`esds`) read/write
  preserving Sapflow's LC and indexed-rate rules.
- **Opus:** TOC/duration inspection and `OpusHead`/`dOps` header handling
  matching `fmp4-kit` and `sapflow-rtp`.
- Extend `fmp4-kit` to write and parse `hvc1`/`hev1` (`hvcC`) and `av01`
  (`av1C`) alongside `avc1`, `mp4a` and `Opus`.
- Fuzz every parser for 20 minutes clean, retaining historical crash
  regressions (including truncated `avcC`).
- **Done when:** FFmpeg/`ffprobe` differential parity passes, all fuzz runs
  are clean for 20 minutes, `sapflow-hls` and `sapflow-client` have zero
  third-party container or bitstream parser crates in normal dependencies, and
  M1 paired runs show no regression.
- **Status (2026-12-21, done):** `forgesworn/bitstream-kit` v0.1.0 (`9125ddb`)
  and `forgesworn/fmp4-kit` v0.3.0 (`d830efd`, adding `hvc1`/`hev1` `hvcC` and
  `av01` `av1C`) are embedded via `scripts/sync-bitstream-kit.py` and
  `scripts/sync-fmp4-kit.py`, with both standalone crates passing 34 builds
  across 13 targets. `h264-reader` and `adts-reader` are removed from all normal
  dependencies across `sapflow-hls`, `sapflow-client` and `sapflow`, leaving
  zero third-party container or bitstream parser crates in normal runtime
  trees (`THIRD_PARTY_LICENSES.txt` regenerated cleanly). Differential tests
  (`400` random H.264 Annex-B cases, ADTS, HEVC `hvcC`, AV1 `av1C`, `framemd5`
  decode), all `21/21` `sapflow-hls` golden digests, `small_parsers` regression
  replay (`11` runs) and full workspace checks pass. Twenty-minute (`1,201 s`)
  ASan fuzz campaigns completed clean with zero findings on `bitstream_kit_h264`
  (`8,764,848` runs), `bitstream_kit_hevc` (`11,363,857`), `bitstream_kit_av1`
  (`34,102,681`), `bitstream_kit_audio` (`78,346,664`) and `fmp4_kit_init`
  (`63,699,719`). On Apple M4 Max (`6/6` alternating pairs), `h264-annexb`
  improved `3.34x` over `h264-reader` (`3.440` vs `11.505 us/part`, warm
  `ts-full` `14.689 us/part`) and `adts` improved `3.32x` over `adts-reader`
  (`0.034` vs `0.113 us/part`); Linux Arm64 `LD_PRELOAD` allocs dropped from
  `44.360` to `6.407` allocs/part on `h264-annexb` (`6.9x`) and `2.347` to
  `0.000` on `adts`. See [bitstream-kit.md](bitstream-kit.md).

### M5: Modern live ingest and remux parity

Wire the new codec and container capabilities end to end across ingest,
packaging, recording and verification:

- Extend `sapflow-rtmp` and `sapflow-hls` FLV ingest with Enhanced RTMP
  FourCC signalling (HEVC, AV1, Opus) while preserving legacy AVC/AAC paths.
- Wire HEVC and AV1 through `sapflow-hls` (TS, FLV, `fmp4-kit`, LL-HLS
  playlists and fragmented recording) with Apple/browser player checks and
  independent FFmpeg decode verification.
- Evaluate server-side RTMPS versus reverse-proxy TLS termination (preserving
  publisher-position and privacy defaults) and pull/client readers only when a
  concrete consumer requires them.
- Re-run the full M1 FFmpeg head-to-head suite across H.264+AAC, HEVC+AAC,
  AV1+Opus and 10/50-stream density on macOS and Linux.
- **Done when:** OBS and FFmpeg publish H.264, HEVC and AV1 over SRT and
  Enhanced RTMP into `sapflow`, outputs decode cleanly in FFmpeg and target
  players, every new parser has a clean 20-minute fuzz run, and the final
  FFmpeg scorecard is committed with reproducible commands and limitations.
- **Status (2026-12-21, done):** Enhanced RTMP (`fourCcList`, `hvc1`, `av01`,
  `Opus`, `avc1`, `mp4a`) and MPEG-TS (`StreamType::Hevc`, `StreamType::Av1`,
  `StreamType::Opus` `0xBD`) are wired end to end across `sapflow-rtmp`,
  `sapflow-hls` and `sapflow`, emitting RFC 6381 `CODECS` playlists, passing
  `RuleCheck`, supporting mid-stream `HEVC -> AV1` codec epoch transitions and
  recording clean fragmented MP4s. `modern_ingest_tests` and
  `modern_end_to_end_tests` verify real FFmpeg HEVC+AAC, AV1+Opus and
  H.264+Opus feeds over SRT and Enhanced RTMP with `framemd5` decode checks.
  Reverse-proxy TLS termination via `SAPFLOW_RTMP_PROXY_ADDR` is retained for
  RTMPS (preserving zero-TLS server deps and client IP throttling), and
  outbound pull readers remain deferred. Twenty-minute (`1,201 s`) ASan fuzz
  campaigns on `flv_ingest` (`1,530,872` runs), `ts_ingest` (`129,510` runs)
  and `rtmp_session` (`3,358,174` runs) passed with zero findings. Across
  paired alternating benchmarks on Apple M4 Max (`10` and `50` streams),
  Linux Arm64 (`10` streams) and native Linux x86-64 (`10` and `50` streams via
  CI run `50965976992`), `sapflow` achieved `5.24x` faster `ts-full` on M4 Max
  (`14.542` vs `76.169 us/part` M1), `20.9x` fewer Linux allocations
  (`15.040` vs `314.347` allocs/part) and `4.80x` lower 50-stream CPU / `5.32x`
  lower 50-stream RSS on Linux x86-64 (`14.04%` vs `67.44%`, `360.31` vs
  `1,917.34` MiB), beating FFmpeg 8.1 cold readiness and peak RSS across all six
  single-stream live codecs. Hosted WHIP muxer CI (`50947464221`) also exercised
  FFmpeg `8.1` `scripts/smoke.sh` end to end. See
  [modern-live-remux-m5.md](modern-live-remux-m5.md) and
  [ffmpeg-remux-scorecard-2026-12-21.md](ffmpeg-remux-scorecard-2026-12-21.md).

## Standing verification and delivery rules

- Verify output streams independently with FFmpeg (`-v error -xerror -f framemd5`)
  on generated fixtures; never commit real camera footage.
- Report paired alternating benchmark results with medians, p99, win counts,
  exact revisions, binary hashes, separate cold/warm windows and limitations.
- Run `python3 scripts/third-party-licences.py` whenever dependencies change,
  preserve local-first privacy defaults, clean temporary scratch after
  recording scalar receipts, and push or publish crates only on maintainer
  instruction.
- Keep real hostnames, IPs and personal names out of committed files, transfer
  only required binaries and scripts to remote test hosts such as the M4, and
  delete remote task-owned binaries and scratch after recording scalar receipts.

## Stage 2 hardware-first zero-copy transcoding

With M1 to M5 complete, Stage 2a delivers the isolated hardware-first FFI
boundary in `crates/sapflow-transcode-ffi` (`publish = false`, zero external
third-party dependencies) implementing Apple `VideoToolbox` + `IOSurface` +
`Metal`-compatible zero-copy ABR ladders (`720p` H.264 / `480p` H.264 / `720p`
HEVC) verified on Apple M4 Max against FFmpeg `8.1.2`. Linux VA-API/Vulkan and
Android MediaCodec/AHardwareBuffer backends remain planned next stages. See
[stage2-hardware-transcoding.md](stage2-hardware-transcoding.md).
