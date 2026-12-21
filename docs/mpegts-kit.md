# MPEG-TS demuxer and packet writer

Sapflow embeds [ForgeSworn mpegts-kit v0.1.0](https://github.com/forgesworn/mpegts-kit/releases/tag/v0.1.0)
(`474deb3`) in both `sapflow-hls` and `sapflow-client`, replacing
third-party `mpeg2ts` across normal dependencies. The standalone MIT Rust crate
is `#![no_std]` with optional `alloc`, `#![forbid(unsafe_code)]`,
`#![deny(missing_docs)]`, zero third-party dependencies, and lint-denied
panicking constructs (`unwrap`, `expect`, `panic!`, unchecked indexing) outside
tests. It passes 34 builds across 13 targets (including `thumbv7em-none-eabi`,
Apple iOS/macOS Arm64, Android ABIs, Linux/Windows, and `wasm32-unknown-unknown`
in Node).

## Source and updates

Both crates keep identical generated copies under
`crates/sapflow-hls/src/mpegts_kit/` and `crates/sapflow-client/src/mpegts_kit/`
so workspace builds remain offline and self-contained. To resync from a local
checkout of `forgesworn/mpegts-kit`:

```sh
python3 -B scripts/sync-mpegts-kit.py ../mpegts-kit
python3 scripts/third-party-licences.py
cargo fmt --all --check
cargo test --workspace
```

`cargo tree --locked -p {sapflow-hls,sapflow-client,sapflow} -e normal`
confirms zero normal references to `mpeg2ts` (retained only in `dev-dependencies`
for differential tests and benchmarks).

## Parity and resource guarantees

- **Demuxer (`sapflow-hls`):** synchronous push parser with 4-byte sync recovery,
  multi-packet PAT/PMT reassembly, per-PID MRU lookup, H.264/HEVC/AV1/AAC/Opus
  identification (including Opus and AV1 registration descriptors), 33-bit clock
  unwrapping, transport gap reset, exact duplicate packet suppression, bounded
  buffer pool reuse, strict single-PES (`MAX_PES_BYTES`) and aggregate
  (`MAX_PENDING_PES_BYTES`) limits checked transiently before replacement, and
  optional clean-close trailing audio trimming.
- **Deferred single-packet bounded flush:** `DemuxConfig::defer_bounded_pes_flush`
  defaults to `false` for standalone callers and is enabled in
  `TsIngest::new` (`true`) so complete single-packet bounded PES headers
  (`PUSI = 1`, typically trailing AAC) stay held until the next `PUSI = 1` on
  that PID or `Demuxer::finish()` while multi-packet bounded continuations flush
  immediately on completion. That preserves exact `origin/main` shutdown,
  continuity-loss, epoch-rollover and clean-close contracts across `sapflow-hls`
  and `sapflow-server`, including all 21/21 byte-identical `sapflow-hls` golden
  digests (`aac_golden_tests` and `budget_retention_tests`).
- **Writer (`sapflow-client`):** pull-driven 188-byte PAT, PMT, PCR (with
  ISO/IEC 13818-1 `0x7e` reserved bits), PES start, PES continuation, and null
  packet writers, including single-copy `push_pes_continuation` and
  `push_pes_start` `Vec<u8>` helpers that validate before reserving/appending and
  avoid stack zero-fill and intermediate packet copies on contiguous chunks.

## Differential parity and fuzzing

- `crates/sapflow-hls/src/mpegts_diff_tests.rs` verifies clean, partial-chunk,
  sync-loss, duplicate-packet and continuity-gap parity against `mpeg2ts` and
  round-trips generated PAT, PMT, PCR (`0x7e`-masked) and PES packets.
- `sapflow-client`'s `mpegts::tests::ffmpeg_generated_av_and_audio_only_decode`
  passes against FFmpeg and `ffprobe`, matching reference muxed packets across
  all payload extents and header flags.
- Local AddressSanitizer + overflow fuzz campaigns (`RUSTC_BOOTSTRAP=1 cargo fuzz run -O -a`):
  - `mpegts_kit_demux` (revision `474deb3`, `-max_total_time=1200 -max_len=16384`):
    `10,597,260` executions in `1,201 s` (`8,823` exec/s, `cov: 678`, `ft: 3,832`,
    peak RSS `535` MiB), `0` crashes, `0` leaks, `0` timeouts.
  - `ts_ingest` (revision `474deb3`, `-max_total_time=60 -max_len=16384`):
    `20,711` executions in `61 s` (`339` exec/s, `cov: 1,925`, `ft: 7,341`, peak
    RSS `419` MiB), `0` crashes, `0` leaks, `0` timeouts.
  - `mpegts_kit_mux` (writer `ts.rs` from `6f5ec15`, unchanged in `474deb3`,
    `-max_total_time=1200 -max_len=4096`): `110,273,227` executions in `1,201 s`
    (`91,817` exec/s, `cov: 523`, `ft: 665`, peak RSS `198` MiB), `0` crashes, `0`
    leaks, `0` timeouts.

## Paired benchmarks and allocation counts

All release benchmarks compiled with Rust 1.94.1 (`--locked --offline --release`,
thin LTO, `codegen-units = 1`, `panic = "unwind"`). Micro-benchmarks measure
in-memory generated streams and exclude disk/network I/O.

### Apple M4 Max paired `origin/main` (`c69152f`) versus `mpegts-kit`

Alternating A/B and B/A runs against `origin/main` (`c69152f`) binaries on the
M4 test host (16 CPUs, 64 GiB RAM, Darwin 27.2.0):

- **Demux & TS ingest (`474deb3`, load averages `3.78 3.27 3.14` before, `3.65 3.26 3.14` after):**
  `base` `remux-hotpath-bench` SHA-256 `da030f34`, `cand` `1b02e9ec`;
  `base` `ts-ingest-bench` SHA-256 `aca2e40e`, `cand` `8341ae52`. Matched
  generated 720p30 H.264 + 48 kHz AAC TS fixture (`10,590,604` B, `150` parts).
- **`sapflow-client` muxer (`6f5ec15`, `ts.rs` identical in `474deb3`, load averages `3.59 2.84 2.52` before/after):**
  `base` `mpegts-mux-bench` SHA-256 `66ababf4`, `cand` `08ca8a61`.

| Benchmark | Pairs | Baseline median (p99) | `mpegts-kit` median (p99) | Speedup | Lower wins |
| --- | ---: | ---: | ---: | ---: | ---: |
| `ts-demux` (us/part) | 6 | 35.794 (36.263) | 4.312 (4.330) | 8.302x | 6/6 |
| `ts-full` (us/part) | 6 | 82.491 (83.127) | 25.026 (25.481) | 3.296x | 6/6 |
| `ts-ingest-bench` 2,000 rounds (ms) | 10 | 330.118 (345.944) | 78.949 (85.340) | 4.181x | 10/10 |
| `mpegts-mux-bench` `aac-320` (ns/sample) | 10 | 165.238 (280.678) | 97.008 (182.168) | 1.703x | 10/10 |
| `mpegts-mux-bench` `h264-8500` (ns/sample) | 10 | 664.549 (688.652) | 476.909 (541.897) | 1.393x | 10/10 |
| `mpegts-mux-bench` `h264-idr-524288` (ns/sample) | 10 | 29,355.511 (29,974.041) | 22,968.730 (23,129.271) | 1.278x | 10/10 |

In-binary side-by-side control `--stage ts-demux-mpeg2ts` on `1b02e9ec`
measured `35.994` us/part vs `4.312` us/part for `mpegts-kit`.

### Linux Arm64 heap allocations per part (`474deb3`)

Measured in a 2 vCPU / 3.82 GiB Linux Arm64 container (`7.0.14-linuxkit`,
`remux-hotpath-bench` SHA-256 `3a907132`) using the `LD_PRELOAD` allocator
counter (`malloc`/`calloc`/`realloc`/`posix_memalign`/`aligned_alloc`) over 25
vs 5 rounds (20 differential rounds, 150 parts/round):

| Stage | Baseline (`mpeg2ts` / M1) | `mpegts-kit` (`474deb3`) | Allocation reduction | Bytes/part (`base` -> `kit`) |
| --- | ---: | ---: | ---: | ---: |
| `ts-demux` vs `ts-demux-mpeg2ts` | 57.693 allocs/part | 0.127 allocs/part | 454x | 153,661.9 -> 672.2 B |
| `ts-full` vs M1 baseline | 314.347 allocs/part | 61.320 allocs/part | 5.1x | 388,005.7 -> 279,033.4 B |

An earlier pre-`defer_bounded_pes_flush` `LD_PRELOAD` run at `6f5ec15`
(`b903287d`) also measured `0.127` allocs/part (`672.2` B/part) on `ts-demux` and
`41.460` allocs/part (`220,810.5` B/part) on `ts-full` (`28.803` us/part and
`188.275` us/part). Under elevated container load (`5.72 4.55 3.36` before,
`5.56 4.57 3.39` after) on `3a907132`, timing medians were noisy (`142.233` vs
`253.635` us/part on `ts-demux` vs `ts-demux-mpeg2ts`, `434.238` us/part on
`ts-full`), whereas heap allocation counts are deterministic. Note also that
`30.39` of the remaining `ts-full` allocations per part belong to `h264-reader`
and AVCC staging (Milestone 4).

### Paired FFmpeg 8.1 W1 + W3 comparison (pre-`defer_bounded_pes_flush` checkpoints)

Full end-to-end FFmpeg 8.1 paired comparisons ran cleanly via
`scripts/bench-ffmpeg-remux.py --workloads w1,w3 --count-allocs` with
independent `ffmpeg -v error -xerror -f framemd5` decode verification passing on
every checked stream:

- **Apple M4 Max** (`4885f48`, FFmpeg `8.1.2`, 6 pairs, `sapflow` `369bbf18`,
  load averages `1.75 3.01 3.05` before, `1.92 2.31 2.70` after):
  SRT live cold `0.808` (`0.818`) vs `5.035` (`5.048`) s (`6/6`), CPU `1.37` vs
  `2.24` % (`6/6`), RSS `8.175` vs `32.78` MiB (`6/6`); RTMP live cold `0.595` vs
  `0.977` s (`6/6`), CPU `0.85` vs `3.03` % (`6/6`), RSS `16.18` vs `23.98` MiB
  (`6/6`); Opus 10x wall `31.46` vs `339.205` ms (`6/6`), CPU `30.06` vs
  `321.01` ms (`6/6`), RSS `48.91` vs `19.745` MiB (`0/6`, 24-segment window
  retained in memory).
- **Linux Arm64 container** (`6f5ec15`, FFmpeg `n8.1.3-27-g8dca1586f4` with
  native `libsrt`, 4 pairs, `sapflow` `04540b34`, load averages `3.17 3.47 3.84`
  before, `5.13 3.28 3.47` after): SRT live cold `0.899` (`1.054`) vs `5.237`
  (`5.850`) s (`4/4`), CPU `3.065` vs `5.455` % (`4/4`), RSS `13.035` vs `41.96`
  MiB (`4/4`); RTMP live cold `0.836` vs `1.243` s (`4/4`), CPU `2.425` vs
  `3.655` % (`3/4`), RSS `12.68` vs `29.64` MiB (`4/4`); Opus 10x wall `255.10`
  vs `1,261.91` ms (`4/4`), CPU `239.66` vs `987.75` ms (`4/4`), RSS `41.38` vs
  `43.68` MiB (`4/4`).

## Limitations

- `defer_bounded_pes_flush: true` adds one audio frame of latency on
  single-packet bounded PES start frames until the next `PUSI = 1` on that PID
  or `finish()` so `TsIngest` preserves `origin/main` terminal and clean-close
  guarantees.
- Native Linux x86-64 hardware and M1 live end-to-end re-runs on final `474deb3`
  were not re-executed after `defer_bounded_pes_flush` affected only
  single-packet bounded `PesStart` flushing.
- On this macOS development host, Homebrew FFmpeg `8.0.1` lacks the
  `-whip_flags` flag introduced in FFmpeg `8.1`, so `scripts/smoke.sh` passed
  every SRT, RTMP, LL-HLS, recording, reconnect, packet-loss and SRT-encryption
  gate before stopping at the FFmpeg `8.1+` WHIP smoke invocation; FFmpeg `8.1.2`
  on M4 Max and `n8.1.3` on Linux Arm64 passed W1/W3 decode verification cleanly.
