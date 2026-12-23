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

VideoToolbox does much of its work in Apple's helper processes (`VTDecoderXPCService` and `VTEncoderXPCService`), so CPU and memory cover the program and its helpers together, read about every 10 ms.

Each cell reads Sapflow / FFmpeg GPU / FFmpeg CPU. Lower is better. All but the last row use file mode.

| Source | Time (ms) | CPU time (ms) | CPU cycles (millions) | Peak memory (MiB) |
|---|---:|---:|---:|---:|
| 1080p30 H.264 | 766 / 853 / 849 | 476 / 544 / 1,758 | 1,369 / 1,632 / 4,947 | 210 / 307 / 336 |
| 1080p60 H.264 | 778 / 855 / 851 | 548 / 551 / 1,877 | 1,256 / 1,573 / 5,016 | 201 / 302 / 330 |
| 4K30 H.264 | 1,432 / 2,360 / 2,378 | 948 / 1,404 / 6,401 | 1,546 / 2,346 / 14,023 | 490 / 780 / 861 |
| 4K30 HEVC | 1,438 / 2,254 / 2,319 | 677 / 1,166 / 5,862 | 1,796 / 2,334 / 13,722 | 529 / 1,071 / 1,161 |
| 4K60 HEVC | 1,454 / 2,350 / 2,307 | 945 / 1,366 / 6,488 | 1,498 / 2,164 / 13,547 | 504 / 1,058 / 1,160 |
| 8K30 HEVC | 2,173 / 4,390 / 3,400 | 580 / 1,112 / 6,904 | 1,391 / 2,608 / 17,787 | 918 / 3,295 / 3,586 |
| 1080p30 H.264, four at once | 2,170 / 2,595 / 2,966 | 2,411 / 3,079 / 9,032 | 6,040 / 7,715 / 21,095 | 844 / 1,248 / 1,342 |
| 4K30 H.264, four at once | 2,188 / 3,291 / 2,519 | 2,486 / 3,814 / 10,139 | 4,343 / 7,390 / 27,082 | 1,745 / 3,118 / 3,650 |
| 1080p30 H.264, live mode | 1,309 / 1,338 / 988 | 900 / 1,015 / 2,247 | 1,386 / 1,768 / 5,300 | 123 / 218 / 251 |

Measured on 23 December 2026 on a `Mac16,5` with 16 cores. Each figure is the median of 5 shuffled rounds after a warm-up, or of 15 for one 1080p30 stream in either mode and for four 4K streams. Sources have 300 frames, or 150 for 8K and for four 4K streams. A separate check found the machine at least 88% idle before each case. Two cases (4K60 and 8K30) ended with it busy, so they were run again and the second run is given.

### Interpretation and caveats

- **In file mode Sapflow took the least time and memory in every case,** and in every round.
- **In file mode one 1080p stream saves little CPU time against FFmpeg's GPU path:** about 12% at 30 fps and none at 60 fps. It uses 16 to 20% fewer CPU cycles. From 4K up both are clearly lower.
- **CPU time depends on the clock speed macOS picks,** so compare it only within a row. Over three runs that began on a quiet machine, one 4K30 stream took Sapflow 480 to 953 ms of CPU time but 1,502 to 1,784 million cycles. Sapflow stayed below both FFmpeg paths each time.
- **In live mode FFmpeg's CPU path finished sooner in every round,** for 2.5 times the CPU time and twice the memory. Times vary widely with the real-time setting on: 947 to 1,340 ms for Sapflow, 1,183 to 1,427 ms for FFmpeg GPU and 906 to 1,124 ms for FFmpeg CPU. In a shorter run the same day the order was different, with medians of 805, 904 and 899 ms. This test sends frames as fast as they are accepted, so it does not measure the delay of a live stream.
- **FFmpeg's CPU path gives the better picture.** Sapflow and FFmpeg's GPU path both use Apple's scaler and score the same, to within 0.1 dB. FFmpeg's CPU path scores about 1 to 4 dB higher from 1080p and 4K, and 6 to 11 dB higher from 8K. The smallest rendition has the widest gap. These are luma PSNR figures over the 114 to 120 frames each program had written of the same kind of source, measured apart from the script with FFmpeg's `psnr` filter against the source scaled three ways (bicubic, area and Lanczos). A cleaner source widens the gap.
- In a separate Time Profiler run of one 1080p30 stream in file mode, Sapflow's own code was under 1% of its process's CPU time. About half went to Apple's scaler, `VTPixelTransferSession`, and much of the rest to messages to and from the helpers.
- The script decodes every output with FFmpeg and counts the frames. Sapflow encodes every frame, but leaves the last LL-HLS part open, so its files end up to a fifth of a second early.
- The source is synthetic, so real footage may give different figures.
- `VTPixelTransferSessionTransferImage` blocks until it finishes, so each rendition scales on its own queue. An asynchronous decode on top of that made no measurable difference, so decoding stays synchronous.
- The tests also cover three renditions with mixed codecs (`1080p -> 720p H.264 + 480p H.264 + 720p HEVC`) into `sapflow-hls` playlists: `SAPFLOW_REQUIRE_FFMPEG=1 SAPFLOW_REQUIRE_HARDWARE=1 cargo test -p sapflow-transcode-ffi`. Without those two variables the hardware tests skip themselves when FFmpeg or the hardware is missing.
