# Fragmented MP4 writer

Sapflow uses [ForgeSworn fmp4-kit v0.1.0](https://github.com/forgesworn/fmp4-kit/releases/tag/v0.1.0)
for live and recorded H.264, AAC and Opus. The standalone MIT Rust writer
has no third-party dependencies. It accepts media already encoded by the
publisher. Sapflow owns the sample clocks, admission, playlists and recorder.
The test suite keeps mp4-atom as an independent reader and reference encoder.

## Source and updates

The sapflow-hls package includes the tagged writer so downstream Cargo builds
can use the published crate without a Git checkout. The embedded version uses
the standard library's Vec and resolves module paths relative to its parent.
It includes the original licence. For an update, review the new upstream
revision, change REV in the script, regenerate and check the diff.

```sh
python3 -B scripts/sync-fmp4-kit.py ../fmp4-kit
cargo fmt --all --check
cargo test --locked -p sapflow-hls
cargo tree --locked -p sapflow -e normal
```

## Live output

The muxer seals one contiguous allocation per part. Every clone and slice
keeps its allocation charged until the final holder releases it. Segments
continue to share those parts. This preserves the live and retention budgets
and the server's existing HTTP and recording contracts.

The RTMP server moves complete messages into `FlvIngest::video_owned`.
A compact vector with four-byte AVC lengths and up to 32 slices or SEI
units including at least one slice goes straight to the muxer. Its five-byte
FLV prefix stays in the backing allocation. Sealing the part still copies
the samples into the charged output. The chunk reader caps its last growth
at the message length, after admitting the incoming chunk. It does not
reserve a whole message on the strength of its header.

Parameter sets, filtering, other length widths and malformed input still
go through the normal AVC converter. Vectors with spare capacity use the
borrowed path to avoid retaining unused storage. Small borrowed samples
use two 64 KiB buffers per muxer on demand. Each FLV ingest can hold one
additional reusable buffer of up to 128 KiB for borrowed keyframes larger
than 16 KiB. Held prefixes stay immutable until their samples are released.
Larger keyframes get individual allocations. These are input buffers,
outside the sealed fragment budget.

Callers with compact, independently budgeted buffers can instead use
`fmp4::encode_live_part`. It can return a header and the original mixed
payloads as up to 23 chunks, with a contiguous fallback for small,
single-track or highly fragmented parts. Allow for the full allocation
behind each supplied slice. Each part accepts one active run per track,
video 1 and audio 2. Unknown or repeated active tracks return empty output.

## Reproduction

Compare release builds using the same mixed-ingest-bench example in both
revisions. Alternate the order and check the part count, retained byte count
and SHA-256 before comparing elapsed time per part. The harness warms up
for 28 simulated seconds. Use `--cuts` separately to time keyframe calls.
These measurements cover in-process ingest, packing and window eviction.

The default uses the borrowed `video` API. Use `--owned` to model dispatch
after RTMP reassembly. The harness makes a fresh message for each frame.
That allocation counts towards throughput, and the cut timer starts once
the message is available. To run this harness against f76e970, change the
owned call to `self.ingest.video(ms, black_box(&data), NOW)` to reproduce
the old dispatch. These tests omit socket I/O and chunk assembly.

The comparison covers borrowed input, owned input and owned input with
`--budget`. The last mode uses the server's `with_fragment_budget` path,
with separate 64 MiB live and retention pools for one generated stream.
It checks that both pools are in use after warm-up and that every charge
is released when the stream drops. The limits are benchmark settings.

```sh
cargo build --locked --release -p sapflow-hls --example mixed-ingest-bench
target/release/examples/mixed-ingest-bench variable 1200
target/release/examples/mixed-ingest-bench fixed 1200
target/release/examples/mixed-ingest-bench variable 2400 --owned --budget --cuts
cargo build --locked --release -p sapflow
python3 -B scripts/check-mixed-rtmp.py target/release/sapflow --rate 44100
python3 -B scripts/check-mixed-rtmp.py target/release/sapflow --rate 48000
```

On Apple M1 with Rust 1.94.1, the 44.1 kHz generated four-second RTMP
recording on b6c5b5f retained 172 of 174 AAC packets. The new version kept
174 of 174, and 189 of 189 at 48 kHz. Both tests verified all 120 H.264
frames, packet hashes, continuous decode times, decoded PCM and an HTTP
segment assembled from five served parts. The steady retention fixtures
charged 885 fewer bytes per initialisation segment with exact sizing.
These synthetic checks do not establish show-length playback or fleet CPU use.

## Mixed ingest measurements on 16 December 2026

Apple M1, macOS, Rust 1.94.1, standard release profile. The same harness
ran on b6c5b5f and the writer in d0e8d74. Each of 20 alternating pairs per
profile simulated 3,600 seconds and sealed 18,000 parts. Part counts,
window byte counts and hashes agreed in every pair.

| Sample sizes | Previous median µs/part | New median µs/part | Ratio of medians | Faster pairs |
| --- | ---: | ---: | ---: | ---: |
| Variable | 10.80 | 7.10 | 1.52× | 18/20 |
| Fixed | 11.16 | 8.05 | 1.39× | 17/20 |

A shorter 16-pair pass at 1,800 seconds gave 1.37× variable and 1.49× fixed.
On this shared host the slowest individual variable run took 21.72 µs/part
versus 20.48 µs/part previously. Keyframe latency was also variable.
Across 12 separate pairs of 1,800-second runs with `--cuts`, median per-run
p99 went from 81.7 to 98.3 µs for variable sizes and 60.7 to 53.6 µs for
fixed sizes. The throughput improvement does not establish a tail latency
improvement. The measurements exclude networking, encoding and disk I/O.

## Mixed keyframe follow-up

The Mixed ingest comparison workflow uses Linux x86-64 and Arm64 runners.
Supply a full ancestor SHA from f76e970 onwards, or use two release
binaries locally with the adapter above.

```sh
python3 -B scripts/compare-mixed-ingest.py path/to/baseline path/to/candidate \
  --seconds 2400 --pairs 16
```

The script alternates the run order, checks retained output across all
three modes and reports the median of each per-run metric. It measures
throughput and cut latency in separate processes. Timings are observations.
A different part count, byte count or digest fails the comparison.

On a heavily loaded Apple M1 with Rust 1.94.1 the owned dispatch comparison
against f76e970 used 16 pairs of 2,400 simulated seconds with `--owned --cuts`.
Each run sealed 12,000 parts. All retained output matched. The median
variable-size keyframe call fell from 24.38 to 16.50 µs, and the fixed-size
call from 21.98 to 17.06 µs. Both won 15 of 16 pairs. The p99 results were
mixed. Variable sizes went from 441.75 to 435.04 µs (8 wins), and fixed
sizes from 492.31 to 633.60 µs (5 wins). These figures do not establish
a general tail latency improvement.

A generated 44.1 kHz RTMP check with 64 viewers reached 62 in a ten-second
run and failed the existing reach check. With the same viewer binary and `--secs 30`,
the checks at 44.1 and 48 kHz reached all 64 viewers with
zero errors across 46,384 measured requests. All 3,600 AAC and 2,400 video
packets and the decoded audio matched the sources. Each checked HTTP segment
matched its five parts and was present in the recording.

Two Linux x86-64 runs compared f76e970 with the changes in 4d604b6 on
Ubuntu 24.04 and Rust 1.94.1. Each used 16 alternating pairs per profile
and mode at 2,400 simulated seconds. The table covers owned RTMP dispatch
without fragment quotas. The hosts differed in speed, so compare within each pair
of builds. Retained output matched across both APIs and all runs.

| Run | Sizes | µs/part | Keyframe p50 µs | Keyframe p99 µs | p99 wins |
| --- | --- | ---: | ---: | ---: | ---: |
| [1](https://github.com/forgesworn/sapflow/actions/runs/49935093090/attempts/1) | Variable | 4.979 → 4.216 | 6.434 → 5.753 | 21.553 → 20.271 | 15/16 |
| 1 | Fixed | 4.298 → 3.569 | 6.075 → 5.674 | 13.095 → 13.520 | 5/16 |
| [2](https://github.com/forgesworn/sapflow/actions/runs/49935093090/attempts/2) | Variable | 10.907 → 8.998 | 12.519 → 10.264 | 41.067 → 32.305 | 16/16 |
| 2 | Fixed | 8.456 → 7.283 | 10.995 → 9.763 | 23.759 → 23.389 | 10/16 |

Every owned throughput pair improved. Fixed-size p99 moved in both
directions. These results cover generated in-process workloads only.

A [cross-platform repeat](https://github.com/forgesworn/sapflow/actions/runs/49936896265)
at 8dc0232 used the same unbudgeted dispatch. Arm64 reduced time per part
by 16.2% for variable sizes and 13.5% for fixed sizes. Variable p99 fell
9.0%, while fixed p99 rose 6.2%. On x86-64, time per part fell 14.0%
and 15.2% respectively. Variable p99 fell 2.8% and fixed p99 rose 4.3%.

## Read-side parser and verification (`fmp4-kit::read`, 20 December 2026)

`scripts/sync-fmp4-kit.py` now syncs upstream `fmp4-kit` (`feat/fmp4-demux`
`e5e06a3`) including `read.rs`, a bounded, zero-copy `no_std` fMP4 parser with
`#![forbid(unsafe_code)]`, zero third-party dependencies, and lint-denied
panicking constructs (`unwrap`, `expect`, `panic!`, unchecked indexing) outside
tests. It covers `ftyp`, `moov` (`mvhd`, `mvex`/`mehd`/`trex`,
`trak`/`tkhd`/`mdia`/`mdhd`/`hdlr`/`minf`/`stbl`/`stsd` with `avcC`, `esds`,
and `dOps`), and `moof` (`mfhd`, `traf`/`tfhd`/`tfdt`/`trun`) + `mdat` with
`MAX_BOX_DEPTH = 8`, `MAX_BOXES_PER_CONTAINER = 128`, `MAX_INIT_BYTES = 256 KiB`,
`MAX_FRAGMENT_BYTES = 64 MiB`, `MAX_TRACKS = 16`, `MAX_TRAFS = 16`,
`MAX_TRUNS_PER_TRAF = 8`, and `MAX_SAMPLES_PER_TRUN = 65_536`.

`crates/sapflow-hls/src/fmp4_read_tests.rs` verifies field-for-field and
sample-byte parity against `mp4-atom` across all Sapflow init presentations,
fragment/rebased modes, and FFmpeg 8.0.1 generated H.264+AAC and H.264+Opus
fMP4 streams. Upstream `fmp4-kit` passes 34 builds across 13 targets (including
bare-metal `thumbv7em-none-eabi` and `wasm32-unknown-unknown` in Node). An
initial `fmp4_kit_init` fuzz campaign found an Opus `dOps` zero-channel case
at execution 360,562; `e5e06a3` added RFC 7845 §5.1.1 `dOps` channel-count and
channel-mapping validation plus `size = 0` init-window checks, archived
`fuzz/regressions/fmp4_kit_init/dops-zero-channels`, and then completed clean
20-minute (1,201 s) AddressSanitizer + overflow fuzz runs on both `fmp4_kit_init`
(103,995,662 executions, 0 crashes) and `fmp4_kit_fragment` (121,531,757
executions, 0 crashes).

### Paired parse benchmark (`fmp4-kit::read` vs `mp4-atom`)

Generated synthetic init and fragment fixtures checked for identical field walks
and sample payload digests before timing (`crates/sapflow-hls/examples/fmp4-parse-bench.rs`,
`--pairs 24` warm alternating A/B and B/A batches on Apple M4 Max, 16 CPUs,
64 GiB RAM, Darwin 27.2.0, load averages `1.48 1.77 2.32`, binary SHA-256
`e2950ea8`, Rust 1.94.1; Linux Arm64 2 vCPU / 3.82 GiB Docker container, kernel
`7.0.14-linuxkit`, binary SHA-256 `afc689b9`, measuring net heap allocations
over 2,000 parses via `LD_PRELOAD` `malloc`/`calloc`/`realloc` counters):

| Workload | M4 `fmp4-kit` p50 (ns) | M4 `mp4-atom` p50 (ns) | M4 speedup | M4 wins | Linux allocs/parse (`kit` vs `mp4-atom`) | Linux bytes/parse (`kit` vs `mp4-atom`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `init_h264_aac` (1,146 B) | 180.71 | 2,170.26 | 12.01× | 24/24 | 0.0 vs 22.0 | 0 vs 7,778 |
| `init_h264_opus` (1,146 B) | 170.28 | 2,154.07 | 12.65× | 24/24 | 0.0 vs 21.0 | 0 vs 7,770 |
| `init_edited` (1,320 B) | 177.93 | 2,487.40 | 13.98× | 24/24 | 0.0 vs 27.0 | 0 vs 8,274 |
| `frag_audio_only` (2,256 B) | 207.93 | 1,211.22 | 5.83× | 24/24 | 0.0 vs 12.0 | 0 vs 6,440 |
| `frag_mixed_720p` (76,704 B) | 236.75 | 25,052.62 | 105.82× | 24/24 | 0.0 vs 20.0 | 0 vs 264,856 |
| `frag_large_idr` (609,184 B) | 245.00 | 196,774.79 | 803.16× | 24/24 | 0.0 vs 23.0 | 0 vs 2,099,864 |

Cold M4 single-call timings matched the same pattern (`875`–`5,459 ns` for
`fmp4-kit::read` vs `5,667`–`225,833 ns` for `mp4-atom`), and Linux Arm64 timed
runs (20 pairs) likewise gave `fmp4-kit::read` 20/20 wins on every workload
(`1.03×`–`73.56×`). These synthetic micro-benchmarks omit disk/network I/O and
video decoding.
