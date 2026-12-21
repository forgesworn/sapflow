# Milestone 1: Head-to-head FFmpeg live remux benchmark (2026-12-20)

Paired alternating benchmarks comparing `sapflow` and its packaging hot paths
against FFmpeg 8.1 on generated 720p30 H.264 (2.5 Mbit/s, 1 s keyframes, no
B-frames) with 48 kHz stereo AAC-LC (128 kbit/s) and 48 kHz stereo Opus
(128 kbit/s, 20 ms frames). All outputs passed independent
`ffmpeg -v error -xerror -f framemd5` decode checks with zero errors.

## Test environments and binaries

| Platform | OS / Runtime | CPUs | FFmpeg | SRT receiver path |
| --- | --- | ---: | --- | --- |
| Apple M4 Max (`arm64`) | Darwin 27.2.0 | 16 | FFmpeg 8.1.2 (Homebrew) | `srt-live-transmit` pipe into FFmpeg |
| Linux Arm64 container (`aarch64`) | Debian 12 / Rust 1.94.1 | 2 (3.82 GiB RAM) | FFmpeg `n8.1.3-27-g8dca1586f4` (`linuxarm64-gpl-8.1`) | Native FFmpeg `libsrt` |

- **Compiler:** Rust 1.94.1 (`--locked --release`, thin LTO, `codegen-units = 1`, `panic = "unwind"`).
- **M4 host load averages:** `(3.51, 3.83, 5.48)` before, `(2.13, 3.09, 3.54)` after. Unrelated services and emulators were left untouched.
- **Linux Arm64 container load averages:** `(1.88, 1.65, 1.75)` before, `(0.95, 0.97, 1.26)` after.
- **M4 binary SHA-256:**
  - `sapflow`: `7abe2e2ad863060319c190684669025b63077d7bb57138f83edc9e998be580c5`
  - `remux-hotpath-bench`: `d7aab195142596da24f0c2dc8691b60b2378888e009e39f14a5f908420f12946`
  - `mpegts-mux-bench`: `3abc3c195b4b14c8f6d752fb819345613fbf53e19f773ed61c0ea216ac196c85`
- **Linux Arm64 binary SHA-256:**
  - `sapflow`: `b5170f5dbe0878fc2cd2915718ff317cacb2099e3a01d666e4de9c9cc4fa1352`
  - `remux-hotpath-bench`: `3b21333944247486b25b02532bab32b95151ca78002a7eee1b4040a58835decf`
  - `mpegts-mux-bench`: `5dede5b40be98b5cc720f3100c3a228cc98346761ecd8de17150c57f9cf8131e`

## Workload 1: Single-stream live remux and Opus fMP4 batch

Cold readiness (time from publisher start to first `#EXTINF:` segment) and
warm steady-state CPU and peak RSS (after a 6 s warm-up, over 20 s on M4 and
15 s on Linux Arm64) were measured in alternating AB/BA pairs. Both servers
wrote fMP4 output to disk (`SAPFLOW_RECORDINGS` enabled with
`SAPFLOW_RECONNECT_GRACE=0` on `sapflow`; `-f hls -hls_segment_type fmp4` on
FFmpeg).

### Apple M4 Max (6 pairs per sub-workload)

| Sub-workload | Metric | `sapflow` median (p99) | FFmpeg median (p99) | `sapflow` lower wins |
| --- | --- | ---: | ---: | ---: |
| SRT live (TS to fMP4/HLS) | Cold first segment (s) | 0.806 (0.812) | 5.030 (5.054) | 6/6 |
| SRT live (TS to fMP4/HLS) | Warm CPU (%) | 1.57 (1.80) | 1.92 (2.28) | 6/6 |
| SRT live (TS to fMP4/HLS) | Peak RSS (MiB) | 7.82 (7.89) | 32.83 (33.44) | 6/6 |
| RTMP live (FLV to fMP4/HLS) | Cold first segment (s) | 0.596 (0.604) | 0.941 (0.989) | 6/6 |
| RTMP live (FLV to fMP4/HLS) | Warm CPU (%) | 0.85 (0.94) | 3.045 (3.09) | 6/6 |
| RTMP live (FLV to fMP4/HLS) | Peak RSS (MiB) | 16.18 (16.53) | 23.99 (24.14) | 6/6 |
| H.264+Opus fMP4 (10x 30 s) | Wall time (ms) | 31.15 (31.59) | 307.55 (315.47) | 6/6 |
| H.264+Opus fMP4 (10x 30 s) | CPU time (ms) | 29.715 (30.33) | 317.575 (325.12) | 6/6 |
| H.264+Opus fMP4 (10x 30 s) | Peak RSS (MiB) | 45.085 (45.11) | 19.77 (19.77) | 0/6 |

### Linux Arm64 container (4 pairs per sub-workload)

| Sub-workload | Metric | `sapflow` median (p99) | FFmpeg median (p99) | `sapflow` lower wins |
| --- | --- | ---: | ---: | ---: |
| SRT live (TS to fMP4/HLS) | Cold first segment (s) | 0.829 (0.868) | 5.012 (5.068) | 4/4 |
| SRT live (TS to fMP4/HLS) | Warm CPU (%) | 1.86 (1.93) | 2.69 (2.93) | 4/4 |
| SRT live (TS to fMP4/HLS) | Peak RSS (MiB) | 13.15 (13.21) | 40.115 (43.06) | 4/4 |
| RTMP live (FLV to fMP4/HLS) | Cold first segment (s) | 0.728 (0.800) | 1.211 (1.256) | 4/4 |
| RTMP live (FLV to fMP4/HLS) | Warm CPU (%) | 1.03 (1.06) | 1.86 (1.86) | 4/4 |
| RTMP live (FLV to fMP4/HLS) | Peak RSS (MiB) | 12.655 (12.84) | 31.65 (33.67) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | Wall time (ms) | 155.675 (167.73) | 516.675 (532.22) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | CPU time (ms) | 154.505 (164.57) | 462.07 (467.14) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | Peak RSS (MiB) | 41.48 (41.48) | 43.68 (43.68) | 4/4 |

In the Opus batch test, `remux-hotpath-bench` reads the 10 MiB fixture into
memory and retains a 24-segment `Muxer` window across rounds, whereas FFmpeg
streams file-to-file (`10x` fresh process spawns), which explains FFmpeg's
lower RSS on macOS and higher wall/CPU overhead.

## Workload 2: Multi-stream RTMP server density

Publishers were staggered with at most four unready streams in flight at once
so both treatments ramped cleanly without tripping Sapflow's eight-stream
simultaneous-startup admission cap (`MAX_STARTING_STREAMS = 8`). After all
streams became servable and a 5 s settle window elapsed, receiver CPU (%) and
peak RSS (MiB) were measured over 15 s (1 `sapflow` process vs `N` FFmpeg
processes). Zero streams failed or dropped across all pairs.

| Platform | Streams | Metric | `sapflow` median (p99) | FFmpeg median (p99) | `sapflow` lower wins |
| --- | ---: | --- | ---: | ---: | ---: |
| Apple M4 Max | 10 (4 pairs) | Cold all-ready (s) | 1.933 (2.016) | 3.014 (3.045) | 4/4 |
| Apple M4 Max | 10 (4 pairs) | Warm CPU (%) | 5.415 (5.50) | 24.54 (24.90) | 4/4 |
| Apple M4 Max | 10 (4 pairs) | Peak RSS (MiB) | 89.475 (89.66) | 241.195 (242.03) | 4/4 |
| Apple M4 Max | 50 (4 pairs) | Cold all-ready (s) | 8.966 (9.018) | 13.420 (13.464) | 4/4 |
| Apple M4 Max | 50 (4 pairs) | Warm CPU (%) | 22.94 (23.43) | 76.89 (78.33) | 4/4 |
| Apple M4 Max | 50 (4 pairs) | Peak RSS (MiB) | 466.145 (466.22) | 1218.31 (1223.42) | 4/4 |
| Linux Arm64 | 10 (4 pairs) | Cold all-ready (s) | 2.278 (2.296) | 3.834 (3.892) | 4/4 |
| Linux Arm64 | 10 (4 pairs) | Warm CPU (%) | 5.42 (5.85) | 15.71 (16.11) | 4/4 |
| Linux Arm64 | 10 (4 pairs) | Peak RSS (MiB) | 80.755 (80.86) | 314.205 (316.88) | 4/4 |

## Workload 3: Isolated stage timing and heap allocations per part

`remux-hotpath-bench` ran 2 warm-up and 20 measured rounds over the 30 s
fixtures (150 LL-HLS parts for TS, 149 for FLV and Opus). On Linux Arm64, an
`LD_PRELOAD` allocator interposer (`malloc`, `calloc`, `realloc`,
`posix_memalign`, `aligned_alloc`) ran each stage for 5 and 25 rounds to
measure steady-state heap allocations and allocated bytes per part by
subtraction.

| Stage | Component measured | M4 median us/part | Linux median us/part | Linux allocs/part | Linux bytes/part |
| --- | --- | ---: | ---: | ---: | ---: |
| `ts-full` | `TsIngest` + `Muxer` (7-pkt chunks) | 76.169 | 373.204 | 314.347 | 388,005.7 |
| `ts-demux` | `mpeg2ts` TS + PES reader alone | 33.169 | 171.915 | 58.167 | 163,833.6 |
| `h264-annexb` | `h264-reader` + `AccessUnit` framing | 11.300 | 44.595 | 30.427 | 150,668.8 |
| `opus-fmp4` | `EsIngest` H.264+Opus muxing | 14.096 | 63.670 | 48.899 | 224,237.6 |
| `avcc` | `access_unit_avcc` + `avc_decoder_config` | 3.806 | 17.786 | 24.201 | 87,042.2 |
| `flv-full` | `FlvIngest::video_owned` + `Muxer` | 3.417 | 32.823 | 14.208 | 133,956.5 |
| `fmp4-write` | `fmp4-kit` `encode_part` + `init` | 1.372 | 13.728 | 2.007 | 67,897.6 |
| `adts` | `adts-reader` ADTS split | 0.107 | 0.167 | 2.347 | 338.0 |

Reference FFmpeg file-to-file remux (`-c copy -movflags frag_keyframe+empty_moov+default_base_moof`,
median of 5 runs):

- **M4 Max:** TS to fMP4 `34.47 ms` wall (`37.19 ms` CPU), FLV to fMP4 `33.26 ms` wall (`34.02 ms` CPU).
- **Linux Arm64:** TS to fMP4 `67.19 ms` wall (`59.65 ms` CPU), FLV to fMP4 `55.78 ms` wall (`50.82 ms` CPU).
- For comparison, one 30 s round of Sapflow `flv-full` took `0.509 ms` on M4 (`65x` faster than FFmpeg's `33.26 ms`), while `ts-full` took `11.43 ms` on M4 (`3.0x` faster than FFmpeg) and `55.98 ms` on Linux Arm64 (almost matching FFmpeg's `59.65 ms` CPU).

## Ranked bottlenecks (informing M3 and M4)

1. **`TsIngest` + `mpeg2ts` (`ts-full` / `ts-demux`, highest priority for M3):**
   Accounts for 314.3 allocations/part (`388 KB/part`) in `ts-full`, vs 14.2
   allocations/part (`134 KB/part`) in `flv-full`, making MPEG-TS ingest 22.3x
   slower per part on M4 (`76.17` vs `3.42 us/part`) and 11.4x slower on Linux
   Arm64 (`373.20` vs `32.82 us/part`). Replacing `mpeg2ts` and `SlotReader`
   plus per-PES `Vec` staging with a zero-copy `mpegts-kit` targets the single
   largest remux bottleneck.
2. **`h264-reader` (`h264-annexb`, second priority for M4):**
   Takes `11.30 us/part` on M4 (`44.60 us/part` and `30.4` allocations/part on
   Linux) due to Annex-B fragment callbacks and per-NAL `Vec` assembly.
3. **`fmp4-kit` (`fmp4-write`) and `adts-reader` (`adts`), not bottlenecks:**
   `fmp4-kit` takes `1.37 us/part` and 2.0 allocations/part (`init` + `Bytes`
   output). `adts-reader` takes `0.11 us/part` and 2.3 allocations/part (still
   worth folding into `bitstream-kit` in M4 to remove external parser
   dependencies cleanly).

## Method limits and caveats

- Loopback only on a single host per run; publisher CPU is excluded from server
  measurements, and results reflect local remuxing cost rather than WAN or
  viewer-delivery capacity.
- On macOS, Homebrew FFmpeg 8.1.2 lacks `libsrt`, so the FFmpeg SRT treatment
  pipes `srt-live-transmit` into `ffmpeg` (combined CPU and RSS of both
  processes). On Linux Arm64, FFmpeg `n8.1.3-27-g8dca1586f4` uses native
  `libsrt` directly and shows the same cold-start and resource advantage for
  `sapflow`.
- The Linux container was capped at 2 vCPUs and 3.82 GiB RAM, so the 50-stream
  density workload ran on the 16-core M4 Max only.
- Native Linux x86-64 hardware was not attached locally; reproduce on an
  x86-64 Linux host with:

```sh
python3 -B scripts/bench-ffmpeg-remux.py --output /tmp/m1-x86_64 --count-allocs
```
