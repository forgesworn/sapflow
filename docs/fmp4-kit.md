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
and the server's existing HTTP and recording contracts. Input staging uses
two 64 KiB buffers per active muxer, allocated on demand. Frozen prefixes
stay immutable until their samples are released. Samples over 16 KiB use
their own allocation.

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

```sh
cargo build --locked --release -p sapflow-hls --example mixed-ingest-bench
target/release/examples/mixed-ingest-bench variable 1200
target/release/examples/mixed-ingest-bench fixed 1200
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
