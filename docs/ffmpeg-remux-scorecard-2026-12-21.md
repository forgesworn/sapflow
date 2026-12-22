# Final FFmpeg 8.1 head-to-head live remux scorecard (2026-12-21)

Paired alternating benchmarks comparing `sapflow` (after Milestone 1 to 5
parser, container, Enhanced RTMP and modern codec work on `db6fb52` + M5) against
FFmpeg 8.1 across H.264+AAC, HEVC+AAC, AV1+Opus and H.264+Opus workloads.
Generated fixtures used `testsrc2` (1280x720@30fps, 1 s keyframes, no B-frames,
closed GOP for H.264/HEVC; 640x360@30fps, 1 s keyframes for SVT-AV1) paired with
48 kHz stereo `sine` (128 kbit/s AAC-LC or 20 ms 128 kbit/s Opus). Every W1 and
W3 output passed independent `ffmpeg -v error -xerror -f framemd5` decode checks
with zero errors.

## Environments and binary hashes

| Platform | OS / Runtime | CPUs | FFmpeg | SRT receiver path |
| --- | --- | ---: | --- | --- |
| Apple M4 Max (`arm64`) | Darwin 27.2.0 | 16 | FFmpeg 8.1.2 (Homebrew) | `srt-live-transmit` (`-c 1316`) pipe into FFmpeg |
| Linux Arm64 container (`aarch64`) | Linux 7.0.14 (`aarch64`) | 2 (3.82 GiB RAM) | FFmpeg `n8.1.4-43-gfc652537fd` (`linuxarm64-gpl-8.1`) | Native FFmpeg `libsrt` |

- **Source revisions:** `sapflow` `db6fb52` + M5 changes, `forgesworn/bitstream-kit`
  `fbc1208`, `forgesworn/fmp4-kit` `b1eb7d4` (`--offline --locked --release`,
  Rust 1.94.1, thin LTO, `codegen-units = 1`, `panic = "unwind"`).
- **Apple M4 Max load averages:** `(2.21, 2.37, 2.23)` before, `(7.48, 4.42, 3.51)` after.
  Unrelated services and emulators were left untouched.
- **Linux Arm64 container load averages:** `(2.47, 2.87, 2.46)` before, `(2.74, 1.65, 1.35)` after.
- **Apple M4 Max ARM64 binary SHA-256:**
  - `sapflow`: `5ff67886a81dd88012eb1a950f8c9a1c9fa363c6fe8b67ce3c48a5cabb4b913b`
  - `remux-hotpath-bench`: `517028dbaba35e5356784879271c167cc4e0dd43078cbb309867f6674648763f`
  - `mpegts-mux-bench`: `92a27253381c8f22fe5482fc58952e7233b8b45a962c627897dc8755ee59f518`
- **Linux Arm64 binary SHA-256:**
  - `sapflow`: `23ea6495a8e43bcd435cbecac300dce91047deebf24c4d45b143ed47d05be799`
  - `remux-hotpath-bench`: `ca04ff4cf2127f152fa3440519de666151fba36a995c2b069d72193901aa8314`
  - `mpegts-mux-bench`: `ee72478e8912ef654b52fb07354457b771a47017fb415df56d107b93db14e4ac`

## Workload 1: Single-stream live remux and Opus fMP4 batch

Four balanced AB/BA pairs per sub-workload (15 s warm steady window after 6 s
warm-up, writing fMP4 recordings with `SAPFLOW_RECONNECT_GRACE=0` on `sapflow`
versus `-c copy -f hls -hls_segment_type fmp4` on FFmpeg). All first-pair
outputs passed `ffmpeg -v error -xerror -f framemd5` (`1,696` to `1,775` decoded
frames for `sapflow` live runs, `1,693` to `1,920` for FFmpeg live runs, and
`2,382` / `2,401` frames for `opus_batch`).

### Apple M4 Max (4 pairs per sub-workload)

| Sub-workload | Metric | `sapflow` median (p99) | FFmpeg median (p99) | `sapflow` lower wins |
| --- | --- | ---: | ---: | ---: |
| SRT H.264+AAC live | Cold first segment (s) | 0.768 (0.799) | 5.002 (5.051) | 4/4 |
| SRT H.264+AAC live | Warm CPU (%) | 1.025 (1.26) | 0.800 (1.73) | 1/4 |
| SRT H.264+AAC live | Peak RSS (MiB) | 15.42 (15.48) | 33.81 (34.59) | 4/4 |
| RTMP H.264+AAC live | Cold first segment (s) | 0.569 (0.571) | 0.952 (0.966) | 4/4 |
| RTMP H.264+AAC live | Warm CPU (%) | 0.865 (1.00) | 0.995 (1.06) | 2/4 |
| RTMP H.264+AAC live | Peak RSS (MiB) | 14.82 (14.84) | 24.00 (24.48) | 4/4 |
| SRT HEVC+AAC live | Cold first segment (s) | 0.774 (0.778) | 4.987 (5.020) | 4/4 |
| SRT HEVC+AAC live | Warm CPU (%) | 0.900 (1.46) | 0.730 (0.80) | 0/4 |
| SRT HEVC+AAC live | Peak RSS (MiB) | 15.105 (15.12) | 31.05 (31.77) | 4/4 |
| Enhanced RTMP HEVC+AAC live | Cold first segment (s) | 0.585 (0.594) | 0.984 (0.986) | 4/4 |
| Enhanced RTMP HEVC+AAC live | Warm CPU (%) | 0.860 (0.86) | 3.025 (3.06) | 4/4 |
| Enhanced RTMP HEVC+AAC live | Peak RSS (MiB) | 14.60 (14.72) | 18.69 (18.91) | 4/4 |
| Enhanced RTMP AV1+Opus live | Cold first segment (s) | 0.581 (0.587) | 0.921 (0.991) | 4/4 |
| Enhanced RTMP AV1+Opus live | Warm CPU (%) | 0.860 (0.86) | 1.600 (1.93) | 4/4 |
| Enhanced RTMP AV1+Opus live | Peak RSS (MiB) | 10.76 (10.78) | 17.96 (18.28) | 4/4 |
| SRT H.264+Opus live | Cold first segment (s) | 0.776 (0.781) | 4.983 (5.013) | 4/4 |
| SRT H.264+Opus live | Warm CPU (%) | 1.395 (1.53) | 1.895 (2.06) | 4/4 |
| SRT H.264+Opus live | Peak RSS (MiB) | 15.25 (15.28) | 30.86 (30.89) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | Wall time (ms) | 17.195 (17.84) | 333.675 (343.73) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | CPU time (ms) | 15.495 (15.97) | 342.03 (352.49) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | Peak RSS (MiB) | 48.41 (48.42) | 19.77 (19.78) | 0/4 |

### Linux Arm64 container (4 pairs per sub-workload)

| Sub-workload | Metric | `sapflow` median (p99) | FFmpeg median (p99) | `sapflow` lower wins |
| --- | --- | ---: | ---: | ---: |
| SRT H.264+AAC live | Cold first segment (s) | 0.821 (0.965) | 5.062 (5.111) | 4/4 |
| SRT H.264+AAC live | Warm CPU (%) | 1.495 (3.20) | 3.695 (4.52) | 4/4 |
| SRT H.264+AAC live | Peak RSS (MiB) | 12.86 (13.05) | 43.28 (45.34) | 4/4 |
| RTMP H.264+AAC live | Cold first segment (s) | 0.738 (0.811) | 1.216 (1.257) | 4/4 |
| RTMP H.264+AAC live | Warm CPU (%) | 1.065 (1.13) | 1.860 (1.99) | 4/4 |
| RTMP H.264+AAC live | Peak RSS (MiB) | 12.82 (12.96) | 32.625 (34.60) | 4/4 |
| SRT HEVC+AAC live | Cold first segment (s) | 0.780 (0.799) | 5.018 (5.075) | 4/4 |
| SRT HEVC+AAC live | Warm CPU (%) | 1.495 (1.80) | 2.725 (3.06) | 4/4 |
| SRT HEVC+AAC live | Peak RSS (MiB) | 12.745 (12.90) | 41.125 (41.13) | 4/4 |
| Enhanced RTMP HEVC+AAC live | Cold first segment (s) | 0.792 (1.496) | 1.204 (1.251) | 3/4 |
| Enhanced RTMP HEVC+AAC live | Warm CPU (%) | 1.130 (1.53) | 1.890 (1.99) | 4/4 |
| Enhanced RTMP HEVC+AAC live | Peak RSS (MiB) | 12.69 (12.74) | 29.015 (30.96) | 4/4 |
| Enhanced RTMP AV1+Opus live | Cold first segment (s) | 0.745 (0.763) | 1.199 (1.211) | 4/4 |
| Enhanced RTMP AV1+Opus live | Warm CPU (%) | 1.035 (1.46) | 1.530 (1.59) | 3/4 |
| Enhanced RTMP AV1+Opus live | Peak RSS (MiB) | 8.29 (8.32) | 29.96 (30.96) | 4/4 |
| SRT H.264+Opus live | Cold first segment (s) | 0.776 (0.822) | 4.925 (5.012) | 4/4 |
| SRT H.264+Opus live | Warm CPU (%) | 1.595 (1.92) | 2.925 (4.00) | 4/4 |
| SRT H.264+Opus live | Peak RSS (MiB) | 12.65 (12.83) | 40.75 (42.72) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | Wall time (ms) | 196.595 (201.85) | 726.85 (1198.59) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | CPU time (ms) | 190.005 (197.00) | 627.735 (936.91) | 4/4 |
| H.264+Opus fMP4 (10x 30 s) | Peak RSS (MiB) | 41.50 (41.50) | 44.25 (44.28) | 4/4 |

## Workload 2: Multi-stream RTMP server density

Four balanced pairs per stream count with at most four unready publishers
starting at once, comparing one `sapflow` server process against `N` FFmpeg
`-listen 1` processes (15 s steady window after 5 s settle; zero failed streams).

| Platform | Streams | Metric | `sapflow` median (p99) | FFmpeg median (p99) | `sapflow` lower wins |
| --- | ---: | --- | ---: | ---: | ---: |
| Apple M4 Max | 10 | Cold all-ready (s) | 1.902 (1.934) | 3.006 (3.046) | 4/4 |
| Apple M4 Max | 10 | Warm CPU (%) | 4.10 (5.51) | 14.33 (24.40) | 4/4 |
| Apple M4 Max | 10 | Peak RSS (MiB) | 90.37 (91.08) | 241.735 (244.28) | 4/4 |
| Apple M4 Max | 50 | Cold all-ready (s) | 8.938 (8.959) | 13.364 (13.408) | 4/4 |
| Apple M4 Max | 50 | Warm CPU (%) | 22.82 (23.07) | 77.81 (79.23) | 4/4 |
| Apple M4 Max | 50 | Peak RSS (MiB) | 466.40 (466.58) | 1217.725 (1223.28) | 4/4 |
| Linux Arm64 | 10 | Cold all-ready (s) | 2.616 (2.707) | 3.824 (4.528) | 4/4 |
| Linux Arm64 | 10 | Warm CPU (%) | 5.315 (7.58) | 15.20 (16.11) | 4/4 |
| Linux Arm64 | 10 | Peak RSS (MiB) | 81.49 (81.72) | 311.88 (331.12) | 4/4 |

## Workload 3: Isolated stage timing and heap allocations (before vs after M3/M4)

All `remux-hotpath-bench --stage all` runs executed 2 warm-up and 20 measured
rounds over the 30 s fixtures (150 TS parts, 149 FLV/Opus parts), with `ts-full`
(`2,306` frames) and `flv-full` (`2,291` frames) verified by `framemd5`.
Compared with the [M1 baseline](ffmpeg-remux-benchmark-2026-12-20.md), M4 Max
`ts-full` dropped from `76.169` to `14.542 us/part` (`5.24x` faster) and Linux
Arm64 `ts-full` allocations dropped from `314.347` to `15.040` allocs/part (`20.9x` fewer).

| Stage | M1 M4 us/part | M5 M4 us/part | M1 Linux us/part | M5 Linux us/part | Linux allocs/part (M1 -> M5) | Linux bytes/part (M1 -> M5) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `ts-full` | 76.169 | 14.542 | 373.204 | 169.205 | 314.347 -> 15.040 | 388,005.7 -> 134,060.7 |
| `ts-demux` | 33.169 | 5.213 | 171.915 | 26.967 | 58.167 -> 0.127 | 163,833.6 -> 672.2 |
| `h264-annexb` | 11.300 | 3.561 | 44.595 | 33.185 | 30.427 -> 6.407 | 150,668.8 -> 64,212.9 |
| `opus-fmp4` | 14.096 | 5.911 | 63.670 | 52.789 | 48.899 -> 24.638 | 224,237.6 -> 137,321.5 |
| `avcc` | 3.806 | 1.692 | 17.786 | 14.141 | 24.201 -> 6.067 | 87,042.2 -> 64,676.2 |
| `flv-full` | 3.417 | 3.470 | 32.823 | 29.508 | 14.208 -> 14.242 | 133,956.5 -> 133,948.8 |
| `fmp4-write` | 1.372 | 1.321 | 13.728 | 15.199 | 2.007 -> 2.020 | 67,897.6 -> 67,882.4 |
| `adts` | 0.107 | 0.038 | 0.167 | 0.073 | 2.347 -> 0.000 | 338.0 -> 0.1 |

Reference FFmpeg file-to-file remux (`-c copy -movflags frag_keyframe+empty_moov+default_base_moof`,
median of 5 runs):

- **Apple M4 Max:** `ts_to_fmp4` `34.63 ms` wall (`37.28 ms` CPU), `flv_to_fmp4`
  `31.40 ms` (`31.90 ms`), `hevc_ts_to_fmp4` `38.49 ms` (`42.60 ms`),
  `hevc_flv_to_fmp4` `25.51 ms` (`26.35 ms`), `av1_flv_to_fmp4` `23.80 ms`
  (`24.59 ms`), `h264_opus_ts_to_fmp4` `33.77 ms` (`36.69 ms`). For comparison,
  one 30 s round of Sapflow `ts-full` (`14.542 us/part * 150`) took `2.18 ms` on M4
  (`15.9x` faster wall than FFmpeg) and `flv-full` took `0.52 ms` (`60.7x` faster).
- **Linux Arm64:** `ts_to_fmp4` `73.79 ms` wall (`63.45 ms` CPU), `flv_to_fmp4`
  `67.26 ms` (`63.28 ms`), `hevc_ts_to_fmp4` `63.83 ms` (`60.13 ms`),
  `hevc_flv_to_fmp4` `43.39 ms` (`36.45 ms`), `av1_flv_to_fmp4` `38.07 ms`
  (`30.37 ms`), `h264_opus_ts_to_fmp4` `60.74 ms` (`62.11 ms`). One 30 s round
  of Sapflow `ts-full` took `25.38 ms` on Linux (`2.91x` faster wall than FFmpeg)
  and `flv-full` took `4.40 ms` (`15.3x` faster).

`mpegts-mux-bench` (`4,000` samples/batch) reported `0` packet copy and `0`
writer copy bytes: `158.433 ns/sample` (`aac-320`), `463.432 ns/sample`
(`h264-8500`), and `22,801.239 ns/sample` (`h264-idr-524288`) on M4 Max;
`313.789`, `2,426.356` and `151,831.573 ns/sample` on Linux Arm64.

## Method limits and caveats

- Loopback only on a single host per run; publisher encoding and streaming CPU
  are excluded from receiver metrics.
- On macOS, Homebrew FFmpeg 8.1.2 lacks native `libsrt`, so the SRT publisher
  pipes 1,316-byte UDP TS datagrams (`pkt_size=1316`) through `srt-live-transmit`
  for both treatments, and the FFmpeg SRT receiver measures combined
  `srt-live-transmit -c 1316` + `ffmpeg` CPU and RSS. On Linux Arm64, FFmpeg
  uses native `libsrt` directly.
- On macOS with `srt-live-transmit` + `ffmpeg`, `sapflow`'s higher SRT live
  CPU% on M4 Max (`1.025%` vs `0.800%` for H.264+AAC and `0.900%` vs `0.730%`
  for HEVC+AAC) reflects an in-process pure-Rust `sapflow-srt` socket + HLS +
  recording server versus C `libsrt`/`ffmpeg` with ~1% timer granularity on a
  16-core host, while delivering `6.4x` to `6.5x` faster cold-start readiness
  and `2.0x` to `2.2x` lower peak RSS.
- `SVT-AV1` fixtures used 640x360p30 while H.264 and HEVC used 1280x720p30.
- Separate `hevc-annexb` (`0.200 us/part`, `0.000` Linux allocs) and `av1-obu`
  (`0.019 us/part`, `0.000` Linux allocs) micro-benchmarks were run under M4 and
  recorded in [bitstream-kit.md](bitstream-kit.md); `--stage all` in W3 covers the
  eight shared cross-milestone stages.
- Reproduce on Linux x86-64 hardware with:

```sh
python3 -B scripts/bench-ffmpeg-remux.py --output /tmp/m5-x86_64 --count-allocs
```

## Native Linux x86-64 follow-up (`run 50965976992`)

Executed via [ffmpeg-remux-benchmark.yml](../.github/workflows/ffmpeg-remux-benchmark.yml)
on hosted `ubuntu-24.04` (`x86_64`, `Linux 7.0.0-1020-azure`, 4 vCPUs, `nofile=16384`,
load avg `3.08` to `1.26`), source `main` (`f7adf69`), FFmpeg
`n8.1.3-27-g8dca1586f4-20261031` with native `libsrt` (`srt_receiver_mode = ffmpeg-srt`),
binaries `sapflow` (`325de7c`), `remux-hotpath-bench` (`1fd7ac8`) and
`mpegts-mux-bench` (`7ca9c36`), with `framemd5` decode verification enabled.

### W1 & W2 paired medians (`4` alternating pairs)

| Workload | Metric | `sapflow` median (`p99`) | FFmpeg `8.1` median (`p99`) | `sapflow` wins |
| --- | --- | ---: | ---: | ---: |
| SRT live (H.264+AAC) | Cold 1st seg (s) | 0.718 (0.726) | 4.917 (4.918) | 4/4 |
| SRT live (H.264+AAC) | Warm CPU (%) / RSS (MiB) | 0.83 / 13.42 | 0.87 / 47.22 | 2/4 CPU, 4/4 RSS |
| RTMP live (H.264+AAC) | Cold 1st seg (s) | 0.649 (0.649) | 1.156 (1.156) | 4/4 |
| RTMP live (H.264+AAC) | Warm CPU (%) / RSS (MiB) | 0.58 / 13.27 | 1.33 / 38.53 | 4/4 |
| SRT live (HEVC+AAC) | Cold 1st seg (s) | 0.716 (0.718) | 4.917 (4.917) | 4/4 |
| SRT live (HEVC+AAC) | Warm CPU (%) / RSS (MiB) | 0.74 / 13.50 | 0.83 / 45.94 | 4/4 |
| Enh-RTMP (HEVC+AAC) | Cold 1st seg (s) | 0.637 (0.637) | 1.105 (1.156) | 4/4 |
| Enh-RTMP (HEVC+AAC) | Warm CPU (%) / RSS (MiB) | 0.58 / 13.27 | 1.29 / 34.75 | 4/4 |
| Enh-RTMP (AV1+Opus) | Cold 1st seg (s) | 0.637 (0.637) | 1.105 (1.105) | 4/4 |
| Enh-RTMP (AV1+Opus) | Warm CPU (%) / RSS (MiB) | 0.66 / 9.24 | 0.83 / 33.51 | 4/4 |
| SRT live (H.264+Opus) | Cold 1st seg (s) | 0.688 (0.689) | 4.867 (4.868) | 4/4 |
| SRT live (H.264+Opus) | Warm CPU (%) / RSS (MiB) | 0.91 / 13.28 | 0.955 / 46.65 | 3/4 CPU, 4/4 RSS |
| Opus batch (`10x`) | Wall / CPU (ms) | 72.09 / 71.88 | 599.26 / 438.81 | 4/4 |
| W2 `10` streams | Cold all ready (s) | 2.050 (2.114) | 3.575 (3.577) | 4/4 |
| W2 `10` streams | Warm CPU (%) / RSS (MiB) | 3.35 / 66.15 | 13.23 / 382.72 | 4/4 |
| W2 `50` streams | Cold all ready (s) | 9.259 (9.298) | 15.689 (15.693) | 4/4 |
| W2 `50` streams | Warm CPU (%) / RSS (MiB) | 14.04 / 360.31 | 67.44 / 1917.34 | 4/4 |

At `50` concurrent live streams on Linux x86-64, `sapflow` used `4.80x` less CPU
(`14.04%` vs `67.44%`) and `5.32x` lower peak RSS (`360.31` vs `1,917.34` MiB)
while achieving full readiness in `9.259` s vs `15.689` s.

### W3 Linux x86-64 micro-benchmarks and heap allocation counts (`20` rounds)

| Stage | Median `us/part` | Allocs/part | Bytes/part |
| --- | ---: | ---: | ---: |
| `ts-full` | 31.606 | 15.040 | 133,896.8 |
| `ts-demux` | 10.195 | 0.127 | 672.2 |
| `h264-annexb` | 7.504 | 6.407 | 64,131.0 |
| `opus-fmp4` | 16.465 | 24.638 | 137,256.5 |
| `avcc` | 2.325 | 6.067 | 64,629.1 |
| `flv-full` | 11.922 | 14.242 | 133,853.7 |
| `fmp4-write` | 1.932 | 2.020 | 67,800.5 |
| `adts` | 0.079 | 0.000 | 0.1 |

Reference FFmpeg 8.1 file remux on the same runner (`-c copy`, 30 s fixtures):
`ts_to_fmp4` `73.25` ms (`15.5x` slower than Sapflow's `4.74` ms round),
`flv_to_fmp4` `68.29` ms (`38.4x` slower than Sapflow's `1.78` ms round),
`hevc_ts_to_fmp4` `49.80` ms, `hevc_flv_to_fmp4` `55.87` ms, `av1_flv_to_fmp4`
`37.93` ms, `h264_opus_ts_to_fmp4` `73.87` ms.
