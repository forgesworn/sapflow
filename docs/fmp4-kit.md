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
