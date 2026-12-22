# Stage 2a: Hardware-first zero-copy live ABR transcoding

Status: Stage 2a delivered for Apple VideoToolbox (`IOSurface` + `Metal`-compatible NV12 surfaces) behind an isolated FFI crate, `crates/sapflow-transcode-ffi`.

## 1. Architecture and isolation

`sapflow-transcode-ffi` (`publish = false`, zero external third-party runtime dependencies) sits strictly outside the Stage 1 remuxing hot path (`sapflow-server`, `sapflow-hls`, `sapflow-rtmp`, `sapflow-srt`, `sapflow-whip`). Streams that do not require an ABR ladder never link or initialise transcode sessions.

```text
compressed H.264/HEVC in (avcC / hvcC + 4-byte length-prefixed AU)
  -> [safe Rust: validate_source_config + validate_ladder (1..=8 rungs, <=16 MiB AU)]
  -> [Apple macOS native bridge: vt_metal_bridge.m]
       VTDecompressionSession (HW required, NV12 IOSurface + Metal-compatible)
         |-- same size rung --> direct CVImageBuffer (zero copy, zero scale)
         +-- downscale rung --> VTPixelTransferSession -> IOSurface CVPixelBufferPool
         -> N x VTCompressionSession (HW required, RealTime, no B-frames)
  -> compressed H.264/HEVC out (canonical avcC/hvcC + AVCC/HVCC sample)
  -> [sapflow-hls EsIngest + RuleCheck + LL-HLS fMP4]
```

Platform boundary targets:

| Platform | Target backend | Status in Stage 2a |
|---|---|---|
| Apple macOS / Apple Silicon | `VideoToolbox` + `IOSurface` + `Metal`-compatible surfaces | Implemented, verified on Apple Silicon |
| Linux x86-64 / Arm64 | VA-API / Vulkan Video (`DMA-BUF`) | Planned Stage 2b (`BackendKind::VaapiVulkan` probe slot, returns `UnsupportedBackend`) |
| Android | `AMediaCodec` + `AHardwareBuffer` (`Surface`) | Planned Stage 2c (`BackendKind::MediaCodecSurface` probe slot, returns `UnsupportedBackend`) |

There is intentionally no silent software transcoding fallback: when a host lacks verified hardware acceleration, `TranscodeSession::new` returns `TranscodeError::UnsupportedBackend`.

## 2. Boundary safety, privacy and fuzzing

- **`unsafe` confinement:** Workspace `unsafe_code = "deny"` holds across `src/lib.rs`, `src/ladder.rs` and `src/probe.rs`. `unsafe` is confined to `crates/sapflow-transcode-ffi/src/capi.rs` (C ABI entry points with `catch_unwind` + null/bounds guards and `vt_metal_bridge.m` ARC-managed FFI wrappers) and `crates/sapflow-transcode-ffi/native/vt_metal_bridge.m` (compiled only on macOS with `-Wall -Wextra -Werror`).
- **Bounds:** `1..=8` renditions per session, `<= 64 KiB` decoder configuration records, `<= 16 MiB` input frames, even dimensions `16..=7680` x `16..=4320` without upscaling above source geometry, `64 kbps..=200 Mbps`, `1..=240` fps and `1..=600` keyframe intervals.
- **Privacy and distribution:** All processing is local in-process; zero network sockets, zero telemetry uploads, zero persistence and no third-party dependencies added to `THIRD_PARTY_LICENSES.txt` (`101` workspace crates unchanged).
- **Fuzzing:** `fuzz/fuzz_targets/transcode_config.rs` fuzzes `validate_source_config`, `decode_wire_ladder`, `validate_ladder` and C ABI invalid/bounds guards, achieving `74,448` executions in `61` s under ASan + overflow (`cov: 1462`, `ft: 1881`, `0` crashes/leaks/timeouts). Synthetic scalar seeds under `fuzz/seeds/transcode_config/` are replayed on every `cargo test` run.

## 3. Paired Apple M4 Max benchmark (VideoToolbox vs FFmpeg 8.1.2)

Workload: generated synthetic `1920x1080` H.264 High fMP4 (`testsrc2`, `300` frames at `30` fps, `g=30`, `bf=0`, `300/300` source frames verified by `ffmpeg -v error -xerror -f framemd5 -`) transcoded into two live H.264 rungs (`1280x720 @ 2.5 Mbps` and `854x480 @ 1.2 Mbps`, `g=30`, `bf=0`) packaged as fragmented MP4.

Peer command: `ffmpeg -hwaccel videotoolbox ... -filter_complex "[0:v]split=2[v0][v1];[v0]scale=1280:720[s0];[v1]scale=854:480[s1]" -c:v h264_videotoolbox -allow_sw 0 ...`

Environment: `Mac16,5` (16-core Apple Silicon arm64), load avg `1.36` to `1.76`, FFmpeg `8.1.2`, source revision `f7adf69` + Stage 2a `hw-transcode-bench` (`sha256:0eb4d57...`), balanced 1 cold + 4 warm `AB`/`BA` pairs, run cleanly via `scripts/bench-hw-transcode.py`.

| Metric | Sapflow VT+IOSurface (warm median) | FFmpeg 8.1.2 VT (warm median) | Comparison |
|---|---:|---:|---|
| Wall time | `2,251.5` ms | `842.8` ms | FFmpeg `2.67x` faster wall |
| Process CPU time (`user + sys`) | `749.4` ms | `1,625.2` ms | Sapflow `2.17x` less CPU |
| Peak RSS | `65.5` MiB (`67,024` KiB) | `222.0` MiB (`227,296` KiB) | Sapflow `3.39x` lower RSS |

Measured cold run: Sapflow `2,471.3` ms wall / `760.4` ms CPU / `65.8` MiB (`67,408` KiB) RSS; FFmpeg `846.1` ms wall / `1,386.6` ms CPU / `221.7` MiB (`226,992` KiB) RSS.

Verified hardware telemetry per Sapflow run (`frames_decoded = 300`, `frames_encoded = 600`):
- `hardware_accelerated = true`, `zero_copy_surface = true`, `metal_compatible_surfaces = true`
- `gpu_surface_transfers = 600` (`IOSurface`-backed `VTPixelTransferSession` scalings, `0` CPU readbacks)
- `EsIngest` sealed LL-HLS parts decoded cleanly (`294/294` frames via `ffmpeg -v error -xerror -f framemd5 -`; remaining `6` frames in open trailing LL-HLS part; `300/300` FFmpeg output frames verified).

### Interpretation and caveats

- Keeping decoded NV12 surfaces in `IOSurface` memory directly cuts process CPU time by `2.17x` (`749` ms vs `1,625` ms, avoiding FFmpeg's CPU `split`/`scale` pixel transfers) and peak resident memory by `3.39x` (`65.5` MiB vs `222.0` MiB).
- Sapflow's current Stage 2a bridge decodes frames synchronously inside `sapflow_vt_submit`, serialising decode and multi-rung encode turnaround per frame (`2.25` s wall, `133` fps input / `266` fps total encoded across 2 rungs). Moving `VTDecompressionSessionDecodeFrame` to pipelined asynchronous submission is the next wall-time optimisation for Stage 2b when multi-stream transcoding concurrency is needed.
- On M4 Max, end-to-end 3-rung mixed-codec transcoding (`1080p -> 720p H.264 + 480p H.264 + 720p HEVC`) is also verified into `sapflow-hls` playlists (`RuleCheck` + `framemd5`) via `SAPFLOW_REQUIRE_FFMPEG=1 cargo test -p sapflow-transcode-ffi`.
