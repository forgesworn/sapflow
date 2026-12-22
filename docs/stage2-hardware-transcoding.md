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

## 3. Apple M4 Max benchmark against FFmpeg 8.1.2

`scripts/bench-hw-transcode.py` turns one generated source (`testsrc2` with noise, no B-frames, one keyframe a second) into two H.264 renditions as fragmented MP4, as fast as each program can. A 1080p source becomes 720p at 2.5 Mbps and 480p at 1.2 Mbps. A 4K or 8K source becomes 1080p at 6 Mbps and 720p at 2.5 Mbps.

FFmpeg runs twice, because it has two ways to scale. Both decode and encode with VideoToolbox, with the same profile, bitrates, keyframe interval and real-time setting as Sapflow:

- **FFmpeg GPU** keeps frames in GPU memory and scales with `scale_vt`.
- **FFmpeg CPU** copies them out and scales with `scale` at its default setting, bicubic.

VideoToolbox does much of its work in Apple's helper processes (`VTDecoderXPCService` and `VTEncoderXPCService`), so CPU and memory cover the program and its helpers together, read every 10 ms.

Each cell reads Sapflow / FFmpeg GPU / FFmpeg CPU. Lower is better. All but the last row use file mode.

| Source | Time (ms) | CPU time (ms) | CPU cycles (millions) | Peak memory (MiB) |
|---|---:|---:|---:|---:|
| 1080p30 H.264 | 778 / 858 / 852 | 562 / 547 / 1,896 | 1,277 / 1,595 / 5,009 | 211 / 306 / 336 |
| 1080p60 H.264 | 777 / 853 / 846 | 561 / 534 / 1,886 | 1,249 / 1,578 / 4,974 | 201 / 301 / 331 |
| 4K30 H.264 | 1,434 / 2,358 / 2,331 | 953 / 1,400 / 6,540 | 1,502 / 2,287 / 13,867 | 488 / 778 / 866 |
| 4K30 HEVC | 1,448 / 2,303 / 2,389 | 962 / 1,362 / 6,678 | 1,510 / 2,127 / 13,961 | 528 / 1,066 / 1,157 |
| 4K60 HEVC | 1,450 / 2,332 / 2,342 | 963 / 1,352 / 6,739 | 1,520 / 2,069 / 13,835 | 505 / 1,051 / 1,154 |
| 8K30 HEVC | 2,245 / 4,458 / 3,803 | 804 / 1,411 / 9,244 | 1,264 / 2,426 / 19,338 | 917 / 3,292 / 3,586 |
| 1080p30 H.264, four at once | 2,160 / 2,537 / 2,412 | 2,522 / 2,858 / 8,081 | 6,008 / 7,737 / 20,779 | 844 / 1,239 / 1,345 |
| 4K30 H.264, four at once | 2,188 / 3,287 / 2,531 | 2,440 / 3,760 / 10,286 | 4,291 / 7,258 / 27,086 | 1,758 / 3,113 / 3,641 |
| 1080p30 H.264, live mode | 1,291 / 1,410 / 1,000 | 885 / 1,034 / 2,316 | 1,394 / 1,770 / 5,185 | 122 / 217 / 251 |

Measured on 22 December 2026 on a `Mac16,5` with 16 cores. Each figure is the median of 5 shuffled rounds after a warm-up, or of 15 for one 1080p30 stream in either mode and for four 4K streams. Sources have 300 frames, or 150 for 8K and for four 4K streams. A separate check found the machine at least 88% idle before each case.

### Interpretation and caveats

- **In file mode Sapflow took the least time and memory in every case,** and in every round. The closest was four 4K streams, where FFmpeg's CPU path took 2,428 to 3,068 ms and Sapflow 2,148 to 2,222 ms.
- **In file mode one 1080p stream saves no CPU time against FFmpeg's GPU path.** It uses about 20% fewer CPU cycles, but macOS runs them at a lower clock speed. From 4K up both are lower.
- **In live mode FFmpeg's CPU path finished sooner,** for 2.6 times the CPU time and twice the memory. Times varied widely with the real-time setting on: 857 to 1,316 ms for Sapflow, 1,154 to 1,433 ms for FFmpeg GPU and 930 to 1,129 ms for FFmpeg CPU. This test sends frames as fast as they are accepted, so it does not measure the delay of a live stream.
- **FFmpeg's CPU path gives the better picture.** Sapflow and FFmpeg's GPU path both use Apple's scaler and score the same, to within 0.1 dB. FFmpeg's CPU path scores about 1 to 4 dB higher from 1080p and 4K, and 6 to 11 dB higher from 8K. The smallest rendition has the widest gap. These are luma PSNR figures over 120 frames of the same kind of source, measured apart from the script with FFmpeg's `psnr` filter against the source scaled three ways (bicubic, area and Lanczos). A cleaner source widens the gap.
- In a separate Time Profiler run of one 1080p30 stream in file mode, Sapflow's own code was under 1% of its process's CPU time. About half went to Apple's scaler, `VTPixelTransferSession`, and much of the rest to messages to and from the helpers.
- The script decodes every output with FFmpeg and counts the frames. Sapflow encodes every frame, but leaves the last LL-HLS part open, so its files end up to a fifth of a second early.
- The source is synthetic, so real footage may give different figures.
- `VTPixelTransferSessionTransferImage` blocks until it finishes, so each rendition scales on its own queue. An asynchronous decode on top of that made no measurable difference, so decoding stays synchronous.
- The tests also cover three renditions with mixed codecs (`1080p -> 720p H.264 + 480p H.264 + 720p HEVC`) into `sapflow-hls` playlists: `SAPFLOW_REQUIRE_FFMPEG=1 SAPFLOW_REQUIRE_HARDWARE=1 cargo test -p sapflow-transcode-ffi`. Without those two variables the hardware tests skip themselves when FFmpeg or the hardware is missing.
