# Bitstream parsers (`bitstream-kit`) and `fmp4-kit` v0.3.0

Sapflow embeds [ForgeSworn bitstream-kit v0.1.0](https://github.com/forgesworn/bitstream-kit/releases/tag/v0.1.0) (`9125ddb`) for live H.264, HEVC, AV1, AAC and Opus framing and parameter-set parsing, alongside [ForgeSworn fmp4-kit v0.3.0](https://github.com/forgesworn/fmp4-kit/releases/tag/v0.3.0) (`d830efd`) extending init segment writing and reading to `hvc1`/`hev1` (`hvcC`) and `av01` (`av1C`). Both standalone crates are `#![no_std]` with optional `alloc`, `#![forbid(unsafe_code)]`, `#![deny(missing_docs)]`, zero third-party dependencies, and no panicking constructs outside tests.

`h264-reader` and `adts-reader` are removed from all normal runtime dependency trees across `sapflow-hls`, `sapflow-client` and `sapflow`. `crates/sapflow-hls/Cargo.toml` retains `h264-reader` and `adts-reader` solely under `[dev-dependencies]` for differential tests and paired micro-benchmarks alongside `mp4-atom` and `mpeg2ts`.

## Source and updates

Both kits are vendored directly into the workspace via Python sync scripts so published crates need no Git path dependencies:

```sh
python3 -B scripts/sync-bitstream-kit.py ../bitstream-kit
python3 -B scripts/sync-fmp4-kit.py ../fmp4-kit
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo test --offline --locked -p sapflow-hls -p sapflow-client
cargo tree --locked -p sapflow-hls -p sapflow-client -p sapflow -e normal
```

## Parser scope and hot-path design

- **Annex-B (`bitstream_kit::annexb`):** `AnnexBNals` uses 32-byte chunked zero-pair scanning (`find_zero_pair`) in safe Rust, keeping isolated `0x00` bytes and `00 00 03` emulation-prevention triples inside the `InUnit` loop without per-zero state-machine transitions.
- **Single-pass NAL packing (`crates/sapflow-hls/src/codec.rs`):** `NalList` caches up to 32 NAL slice references on the stack and spills into a `Vec` only when an access unit exceeds 32 slices, avoiding second-pass re-scans on multi-slice keyframes while performing one exact output `Vec` allocation per frame.
- **HEVC (`bitstream_kit::hevc`):** bounded RBSP/Exp-Golomb VPS/SPS/PPS parsers (capped `st_ref_pic_set` loops), `hvcC` wire read/write (including `numTemporalLayers` in configuration byte 21), IRAP detection and RFC 6381 `hvc1`/`hev1` codec strings.
- **AV1 (`bitstream_kit::av1`):** bounded LEB128 OBU iterator, Sequence Header parser, `av1C` read/write, Temporal Delimiter OBU stripping, keyframe inspection and `av01` RFC 6381 codec strings.
- **AAC and Opus (`bitstream_kit::aac`, `bitstream_kit::opus`):** zero-allocation `AdtsFrames` iterator, indexed `AudioSpecificConfig` round-trip (`esds`), Opus TOC/frame inspection, `OpusHead`/`dOps` conversion and ETSI TS 103 428 MPEG-TS `OpusTsAus` access-unit extraction.

## Cross-target and differential verification

- `bitstream-kit` (`fbc1208`) and `fmp4-kit` (`b1eb7d4`) each passed `cargo test --offline --locked` with default `alloc` and `--no-default-features`, plus `python3 -B scripts/check-targets.py --installed` (`34` builds across `13` targets including `thumbv7em-none-eabi` and WebAssembly `wasm32-unknown-unknown` in Node).
- `crates/sapflow-hls/src/bitstream_diff_tests.rs` passes `400` pseudo-random H.264 Annex-B differential cases against `h264-reader`, `ADTS` differential parity against `adts-reader`, and `ffmpeg` / `ffprobe` (`-v error -xerror -f framemd5`) round-trip parity across H.264, HEVC (`hvcC`), AV1 (`av1C`), AAC and Opus.
- All `21/21` `sapflow-hls` golden initialisation and fragment digests remain identical, `sapflow-client` passes all `81` active unit tests, and the full `sapflow` workspace test suite and `clippy --all-targets -- -D warnings` pass with `0` failures.

## Fuzzing receipts (20-minute ASan runs)

All five Milestone 4 fuzz targets ran for `1,201 s` under `libFuzzer` + AddressSanitizer on Apple Arm64 (`target/aarch64-apple-darwin/release`), seeded under `fuzz/seeds/`, with `0` crashes, leaks, OOMs or timeouts:

| Target | Duration (s) | Executions | Edges (`cov`) | Features (`ft`) | Peak RSS | Result |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `bitstream_kit_h264` | 1,201 | 8,764,848 | 2,455 | 14,795 | 480 MiB | 0 findings |
| `bitstream_kit_hevc` | 1,201 | 11,363,857 | 2,452 | 14,564 | 388 MiB | 0 findings |
| `bitstream_kit_av1` | 1,201 | 34,102,681 | 569 | 2,833 | 342 MiB | 0 findings |
| `bitstream_kit_audio` | 1,201 | 78,346,664 | 290 | 890 | 414 MiB | 0 findings |
| `fmp4_kit_init` | 1,201 | 63,699,719 | 1,005 | 2,688 | 467 MiB | 0 findings |

`small_parsers` regression replay (`fuzz/regressions/small_parsers`, including historical truncated `avcC` inputs, plus `fuzz/seeds/small_parsers`) also passed (`11` runs, `cov: 534`, `ft: 684`, `0` findings).

## Paired micro-benchmark and allocation results (2026-12-21)

### Test environment and binaries

- **Sapflow revision:** `a88cda8` with M4 changes (`bitstream-kit` `fbc1208`, `fmp4-kit` `b1eb7d4`), Rust `1.94.1` (`--release --offline --locked`).
- **Apple M4 Max (`arm64`, 16 CPUs, Darwin 27.2.0):** FFmpeg `8.1.2` (`framemd5` verified `2,306` TS frames and `2,291` FLV frames cleanly), host load averages `3.19 2.38 3.04` before -> `3.77 2.54 3.09` after, `remux-hotpath-bench` binary SHA-256 `f2afd19876b028f9f9c9bc662903065fa31a6152385641be902278ce685f88e5`.
- **Linux Arm64 (`aarch64` container `sapflow-m1-linux:local`):** allocation counts measured by `LD_PRELOAD` interposer (`malloc`, `calloc`, `realloc`, `posix_memalign`, `aligned_alloc`) subtracting `rounds=5` from `rounds=25` after `warmup=1`.

### Paired alternating A/B and B/A comparisons on Apple M4 Max (`warmup=2`, `rounds=30`, 6 pairs)

| Pair | Stage (`bitstream-kit`) | Legacy baseline | `bitstream-kit` median us/part | Legacy median us/part | Ratio (`bitstream-kit` faster) | Wins |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| H.264 Annex-B (TS, 150 parts) | `h264-annexb` | `h264-annexb-legacy` (`h264-reader`) | 3.440 (3.326 to 3.485) | 11.505 (11.440 to 11.868) | 3.34x | 6/6 |
| AAC ADTS (TS, 150 parts) | `adts` | `adts-legacy` (`adts-reader`) | 0.034 (0.033 to 0.037) | 0.113 (0.113 to 0.114) | 3.32x | 6/6 |

Cold first-round (`warmup=0`, `rounds=1`) on Apple M4 Max measured `12.104 us/part` (`h264-annexb`), `0.189 us/part` (`adts`), `0.328 us/part` (`hevc-annexb`), and `0.048 us/part` (`av1-obu`).

### Warm stage throughput (M4 Max `warmup=3`, `rounds=40`) and Linux Arm64 allocations

| Stage | Parts / round | M4 warm median us/part | Linux median us/part | Linux allocs/part | Linux bytes/part |
| --- | ---: | ---: | ---: | ---: | ---: |
| `ts-demux` (`mpegts-kit`) | 150 | 4.253 | 29.441 | 0.127 | 672.2 |
| `ts-demux-mpeg2ts` (`mpeg2ts` baseline) | 150 | 34.303 | 228.954 | 57.693 | 153,661.9 |
| `h264-annexb` (`bitstream-kit`) | 150 | 3.445 | 29.842 | 6.407 | 64,150.4 |
| `h264-annexb-legacy` (`h264-reader`) | 150 | 11.505 | 37.816 | 44.360 | 208,767.2 |
| `adts` (`bitstream-kit`) | 150 | 0.034 | 0.081 | 0.000 | 0.1 |
| `adts-legacy` (`adts-reader`) | 150 | 0.113 | 0.341 | 2.347 | 338.0 |
| `avcc` | 149 | 1.810 | 21.410 | 6.067 | 64,656.3 |
| `fmp4-write` (`fmp4-kit`) | 150 | 1.372 | 15.751 | 2.007 | 67,819.7 |
| `ts-full` | 150 | 14.689 | 142.911 | 15.013 | 133,934.6 |
| `flv-full` | 149 | 3.632 | 59.787 | 14.215 | 133,915.2 |
| `hevc-annexb` (`bitstream-kit`) | 899 | 0.200 | 2.666 | 0.000 | 0.0 |
| `av1-obu` (`bitstream-kit`) | 902 | 0.019 | 0.033 | 0.000 | 0.0 |

### Scope and limitations

- These micro-benchmarks run in-memory over generated 30 s synthetic `1280x720@30` fixtures and exclude socket I/O, TLS, live RTMP/SRT framing, HTTP serving and disk writes. Full live server head-to-head runs against FFmpeg 8.x across H.264, HEVC and AV1 belong to Milestone 5.
- Linux Arm64 measurements run inside a resource-bounded local Docker VM container; absolute microseconds differ from bare-metal hardware, while exact `LD_PRELOAD` allocation counts and byte deltas are deterministic per stage.
