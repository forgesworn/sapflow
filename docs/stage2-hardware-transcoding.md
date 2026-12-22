# Stage 2a: Hardware-first zero-copy live ABR transcoding

Status: Stage 2a delivered for Apple VideoToolbox (`IOSurface` + `Metal`-compatible NV12 surfaces) behind an isolated FFI crate, `crates/sapflow-transcode-ffi`.

## 1. Architecture and isolation

`sapflow-transcode-ffi` (`publish = false`, zero external third-party runtime dependencies) sits strictly outside the Stage 1 remuxing hot path (`sapflow-server`, `sapflow-hls`, `sapflow-rtmp`, `sapflow-srt`, `sapflow-whip`). Streams that do not require an ABR ladder never link or initialise transcode sessions.

```text
compressed H.264/HEVC in (avcC / hvcC + 4-byte length-prefixed AU)
  -> [safe Rust: validate_source_config + validate_ladder (1..=8 rungs, <=16 MiB AU)]
  -> [Apple macOS native bridge: vt_metal_bridge.m]
       VTDecompressionSession (HW required, NV12 IOSurface + Metal-compatible)
         -> [safe Rust: ReorderQueue puts B-frames back in presentation order]
         -> one serial queue per rung (at most 4 decoded surfaces waiting)
              |-- same size rung --> direct CVImageBuffer (zero copy, zero scale)
              +-- downscale rung --> VTPixelTransferSession -> IOSurface CVPixelBufferPool
              -> VTCompressionSession (HW required, live or file mode, closed groups, no B-frames by default)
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

Decoding finishes before a submit returns; scaling and encoding do not. A submit can therefore return samples from earlier frames, and a scaling or encoding failure is reported by a later submit or by the flush. That failure discards the samples that were ready, so samples already on their way may not decode until the next keyframe, which is the next frame encoded. A source frame that does not decode loses none of those samples, but the decoder may refuse the frames after it until the source's next keyframe.

A submit waits about five seconds in all for encoders that have stopped, however many there are. A flush, and freeing a session, wait for the work already queued however long it takes.

### Frame order

Frames go in decode order and every rendition comes out in presentation order. A decoded frame is held only until the source's decode time reaches its presentation time, so a source whose two times are equal gains no delay. No more than 16 frames are held.

- **Caller's part:** decode times must rise from frame to frame and be no later than presentation times, nor more than a minute earlier. fMP4 with negative composition offsets needs its decode times moved earlier first.
- **Late frames:** a frame is left out of every rendition, and counted in `SessionTelemetry::frames_dropped_late`, when its presentation time has already passed, repeats a held frame's, leaps ahead by more than a minute without its decode time, or is over 198 years from zero. A wrong time less than a minute ahead is not recognised: its frame is held and shown when the stream reaches that time.
- **New timelines:** when the times jump back by more than half a second, or ahead by more than a minute, the session finishes every earlier frame, and the first frame shown in the new timeline is a keyframe. A smaller step back counts as a late frame. VideoToolbox requires times that rise for the whole session, so the encoders run on a clock of their own and the output carries the source's times.
- **Flushing:** a flush also ends the timeline, so the next frame may have any timestamp and the first one shown is a keyframe.
- **Forced keyframes:** a keyframe asked for on a frame that cannot be encoded moves to the next frame that is.

HEVC renditions use closed groups, so every keyframe is an IDR picture and each segment decodes on its own. A session is refused if an HEVC encoder with B-frames will not close its groups.

`allow_b_frames` is not ready for use. VideoToolbox then gives some samples a decode time later than their presentation time, and the session does not correct it.

### Live and file modes

`TranscodeSession::new` opens a live session. `TranscodeSession::with_mode`, or `sapflow_transcode_session_create_with_mode` in C, can open one in file mode instead.

- **Live** is for frames that arrive as they are captured. Every encoder sets `kVTCompressionPropertyKey_RealTime`.
- **File** is for a source that is already complete. The encoders are told not to pace themselves for real time, so the job finishes sooner. When several streams share the encoder, the slowest frames can take longer to come out than in live mode.

`SessionTelemetry::real_time_encoding` reports what the encoders say they are doing.

### Keyframes

The session schedules keyframes itself, one every `keyframe_interval_frames` for each rendition, and counts again from any forced keyframe. The encoder's own limit is twice that many frames and is only a fallback. A busy encoder in file mode can add keyframes of its own, and it counts its interval from those, so without the schedule each size would have its keyframes on different frames.

- In live mode, keyframes fall exactly on the schedule.
- In file mode, every scheduled keyframe is present in every rendition with the same interval, and a rendition may have a few more.

## 2. Boundary safety, privacy and fuzzing

- **`unsafe` confinement:** Workspace `unsafe_code = "deny"` holds across `src/lib.rs`, `src/ladder.rs`, `src/pipeline.rs`, `src/probe.rs` and `src/reorder.rs`. `unsafe` is confined to `crates/sapflow-transcode-ffi/src/capi.rs` (C ABI entry points with `catch_unwind` + null/bounds guards and `vt_metal_bridge.m` ARC-managed FFI wrappers) and `crates/sapflow-transcode-ffi/native/vt_metal_bridge.m` (compiled only on macOS with `-Wall -Wextra -Werror`).
- **Bounds:** `1..=8` renditions per session, `<= 64 KiB` decoder configuration records, `<= 16 MiB` input frames, even dimensions `16..=7680` x `16..=4320` without upscaling above source geometry, `64 kbps..=200 Mbps`, `1..=240` fps and `1..=600` keyframe intervals.
- **Privacy and distribution:** All processing is local in-process; zero network sockets, zero telemetry uploads, zero persistence and no third-party dependencies added to `THIRD_PARTY_LICENSES.txt` (`101` workspace crates unchanged).
- **Fuzzing:** `fuzz/fuzz_targets/transcode_config.rs` fuzzes `validate_source_config`, `decode_wire_ladder`, `validate_ladder` and C ABI invalid/bounds guards, achieving `74,448` executions in `61` s under ASan + overflow (`cov: 1462`, `ft: 1881`, `0` crashes/leaks/timeouts). Synthetic scalar seeds under `fuzz/seeds/transcode_config/` are replayed on every `cargo test` run.

## 3. Paired Apple M4 Max benchmark (VideoToolbox vs FFmpeg 8.1.2)

Workload: generated synthetic `1920x1080` H.264 High fMP4 (`testsrc2`, `300` frames at `30` fps, `g=30`, `bf=0`, `300/300` source frames verified by `ffmpeg -v error -xerror -f framemd5 -`) transcoded into two live H.264 rungs (`1280x720 @ 2.5 Mbps` and `854x480 @ 1.2 Mbps`, `g=30`, `bf=0`) packaged as fragmented MP4.

Peer command: `ffmpeg -hwaccel videotoolbox ... -filter_complex "[0:v]split=2[v0][v1];[v0]scale=1280:720[s0];[v1]scale=854:480[s1]" -c:v h264_videotoolbox -allow_sw 0 ...`

Environment: `Mac16,5` (16-core Apple Silicon arm64), FFmpeg `8.1.2`, `hw-transcode-bench` `sha256:577a1d8...`, one-minute load average `2.9` to `9.1` (a shared machine). Four runs of `scripts/bench-hw-transcode.py`, each 1 cold + 4 warm balanced `AB`/`BA` pairs. The table gives the range of the four warm medians.

| Metric | Sapflow VT+IOSurface | FFmpeg 8.1.2 VT | Comparison (per run) |
|---|---:|---:|---|
| Wall time | `1,116.6` to `1,309.9` ms | `836.5` to `847.5` ms | FFmpeg `1.32x` to `1.55x` faster wall |
| Process CPU time (`user + sys`) | `297.6` to `447.0` ms | `1,362.0` to `1,559.0` ms | Sapflow `3.0x` to `4.6x` less in its own process |
| Peak RSS | `67.0` to `68.6` MiB | `220.1` to `221.7` MiB | Sapflow `3.2x` to `3.3x` lower in its own process |

Before each rung had its own queue, the same workload took Sapflow `2,251.5` ms wall, `749.4` ms CPU and `65.5` MiB (FFmpeg `2.67x` faster wall). Decoded output is unchanged: `framemd5` of both renditions matches the earlier build in three runs out of three.

Verified hardware telemetry per Sapflow run (`frames_decoded = 300`, `frames_encoded = 600`):
- `hardware_accelerated = true`, `zero_copy_surface = true`, `metal_compatible_surfaces = true`
- `gpu_surface_transfers = 600` (`IOSurface`-backed `VTPixelTransferSession` scalings, `0` CPU readbacks)
- `EsIngest` sealed LL-HLS parts decoded cleanly (`294/294` frames via `ffmpeg -v error -xerror -f framemd5 -`; remaining `6` frames in open trailing LL-HLS part; `300/300` FFmpeg output frames verified).

### Interpretation and caveats

- **CPU and memory cover each program's own process only.** VideoToolbox does part of its work in Apple's helper processes (`VTDecoderXPCService` and `VTEncoderXPCService`), which these figures leave out for both programs. The whole-system difference is smaller than the table shows.
- **The FFmpeg command scales on the CPU.** FFmpeg can also scale on the GPU with `scale_vt`, which uses much less CPU than this command. The CPU comparison does not apply to that path.
- Decoded NV12 surfaces stay in `IOSurface` memory, which avoids the CPU `split`/`scale` pixel transfers in the FFmpeg command.
- Scaling was the bottleneck, not decoding. `VTPixelTransferSessionTransferImage` blocks until it finishes, and one shared session scaled the rungs one after another: about `1,400` of `2,200` ms. An asynchronous decode was also tried on top of the per-rung queues and made no measurable difference, so decoding stays synchronous.
- The encoders set `kVTCompressionPropertyKey_RealTime`, which Apple recommends for live work. FFmpeg leaves it off by default. In a separate shuffled comparison (medians of 7 to 9 runs), FFmpeg with `-realtime 1` took `1,047` to `1,065` ms against `1,226` ms for Sapflow, and a prototype of this bridge with the hint off took `818` ms against `887` ms for FFmpeg's default.
- The benchmark source has no B-frames. A `bf=2` version of the same workload also yields `294` decodable frames in both renditions.
- On M4 Max, end-to-end 3-rung mixed-codec transcoding (`1080p -> 720p H.264 + 480p H.264 + 720p HEVC`) is also verified into `sapflow-hls` playlists (`RuleCheck` + `framemd5`) via `SAPFLOW_REQUIRE_FFMPEG=1 SAPFLOW_REQUIRE_HARDWARE=1 cargo test -p sapflow-transcode-ffi`. Without those two variables the hardware tests skip themselves when FFmpeg or the hardware is missing.
