use std::ptr;

#[cfg(not(target_os = "macos"))]
use sapflow_transcode_ffi::TranscodeSession;
use sapflow_transcode_ffi::{
    CodecKind, MAX_CONFIG_BYTES, MAX_FRAME_BYTES, MAX_RENDITIONS, RenditionSpec,
    SapflowTranscodeBatch, SapflowTranscodeRendition, SapflowTranscodeStatus,
    SapflowTranscodeTelemetry, TranscodeError, decode_wire_ladder, probe_capabilities,
    sapflow_transcode_batch_free, sapflow_transcode_probe, sapflow_transcode_session_create,
    sapflow_transcode_session_create_with_mode, sapflow_transcode_session_free,
    sapflow_transcode_session_telemetry, validate_ladder, validate_source_config,
};

// Build a valid H.264 `avcC` record via sapflow-hls without hardcoding byte counts.
fn sample_avcc_320p() -> (Vec<u8>, u16, u16) {
    let sps: &[u8] = &[
        0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00,
        0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
    ];
    let pps: &[u8] = &[0x68, 0xef, 0xbc, 0x80];
    let need = sapflow_hls::bitstream_kit::h264::avcc_encoded_len(sps, pps).expect("avcc len");
    let mut out = vec![0u8; need];
    sapflow_hls::bitstream_kit::h264::write_avcc(sps, pps, &mut out).expect("write avcc");
    let cfg = sapflow_hls::codec::H264Config::new(sps, pps).expect("valid sps/pps");
    (out, cfg.width, cfg.height)
}

fn sample_rendition(id: u8, codec: CodecKind, width: u16, height: u16) -> RenditionSpec {
    RenditionSpec {
        id,
        codec,
        width,
        height,
        bitrate_bps: 1_500_000,
        fps: 30,
        keyframe_interval_frames: 60,
        allow_b_frames: false,
    }
}

#[test]
fn validates_source_and_ladder_bounds() {
    assert_eq!(
        validate_source_config(CodecKind::H264, &[]),
        Err(TranscodeError::EmptyConfig)
    );
    let oversized = vec![0u8; MAX_CONFIG_BYTES + 1];
    assert_eq!(
        validate_source_config(CodecKind::H264, &oversized),
        Err(TranscodeError::ConfigTooLarge)
    );
    assert_eq!(
        validate_source_config(CodecKind::H264, &[1, 2, 3]),
        Err(TranscodeError::InvalidConfig)
    );
    let (avcc, w, h) = sample_avcc_320p();
    assert_eq!(
        validate_source_config(CodecKind::Av1, &avcc),
        Err(TranscodeError::UnsupportedCodec)
    );

    let src = validate_source_config(CodecKind::H264, &avcc).expect("valid sample avcC");
    assert_eq!((src.width, src.height), (w, h));

    assert_eq!(
        validate_ladder(w, h, &[]),
        Err(TranscodeError::InvalidLadder)
    );

    let too_many: Vec<_> = (0..=MAX_RENDITIONS)
        .map(|i| sample_rendition(i as u8, CodecKind::H264, w, h))
        .collect();
    assert_eq!(
        validate_ladder(w, h, &too_many),
        Err(TranscodeError::InvalidLadder)
    );

    // Upscaling above source dimensions is rejected.
    assert_eq!(
        validate_ladder(w, h, &[sample_rendition(0, CodecKind::H264, 1920, 1080)]),
        Err(TranscodeError::InvalidLadder)
    );
    // Odd heights are rejected.
    assert_eq!(
        validate_ladder(w, h, &[sample_rendition(0, CodecKind::H264, w, h + 1)]),
        Err(TranscodeError::InvalidLadder)
    );
    // Duplicate IDs are rejected.
    assert_eq!(
        validate_ladder(
            w,
            h,
            &[
                sample_rendition(1, CodecKind::H264, w, h),
                sample_rendition(1, CodecKind::H264, 160, 120),
            ]
        ),
        Err(TranscodeError::InvalidLadder)
    );

    // Valid mixed-codec ladder passes.
    assert_eq!(
        validate_ladder(
            w,
            h,
            &[
                sample_rendition(0, CodecKind::H264, w, h),
                sample_rendition(1, CodecKind::Hevc, 160, 120),
            ]
        ),
        Ok(())
    );
}

#[test]
fn decodes_wire_ladder_descriptor() {
    let (avcc, w, h) = sample_avcc_320p();
    let mut wire = Vec::new();
    wire.push(CodecKind::H264.to_wire());
    wire.extend_from_slice(&(avcc.len() as u16).to_be_bytes());
    wire.push(2);
    wire.extend_from_slice(&avcc);

    // Rendition 0: full res H.264 2.5 Mbps 30 fps kf 60.
    wire.push(0);
    wire.push(CodecKind::H264.to_wire());
    wire.extend_from_slice(&w.to_be_bytes());
    wire.extend_from_slice(&h.to_be_bytes());
    wire.extend_from_slice(&2_500_000u32.to_be_bytes());
    wire.push(30);
    wire.push(60);

    // Rendition 1: scaled HEVC 1.2 Mbps 30 fps kf 60.
    wire.push(1);
    wire.push(CodecKind::Hevc.to_wire());
    wire.extend_from_slice(&160u16.to_be_bytes());
    wire.extend_from_slice(&120u16.to_be_bytes());
    wire.extend_from_slice(&1_200_000u32.to_be_bytes());
    wire.push(30);
    wire.push(60);

    let (src, renditions) = decode_wire_ladder(&wire).expect("wire ladder valid");
    assert_eq!((src.width, src.height), (w, h));
    assert_eq!(renditions.len(), 2);
    assert_eq!(renditions[0].codec, CodecKind::H264);
    assert_eq!(renditions[1].codec, CodecKind::Hevc);
}

#[test]
fn replays_committed_transcode_config_fuzz_seeds() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let seed_dir = manifest_dir.join("../../fuzz/seeds/transcode_config");
    let entries: Vec<_> = std::fs::read_dir(&seed_dir)
        .expect("read transcode_config seed dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("list seed entries");
    assert!(!entries.is_empty(), "expected transcode_config seeds");
    for entry in entries {
        let path = entry.path();
        let data = std::fs::read(&path).expect("read seed");
        for codec in [CodecKind::H264, CodecKind::Hevc, CodecKind::Av1] {
            let _ = validate_source_config(codec, &data);
        }
        if let Ok((src, renditions)) = decode_wire_ladder(&data) {
            assert!(validate_ladder(src.width, src.height, &renditions).is_ok());
        }
    }
}

#[test]
fn capi_checks_null_pointers_and_bounds() {
    let mut handle = ptr::dangling_mut();
    assert_eq!(
        sapflow_transcode_session_create(
            CodecKind::H264.to_wire(),
            ptr::null(),
            0,
            ptr::null(),
            0,
            &mut handle,
        ),
        SapflowTranscodeStatus::NullPointer
    );
    assert!(handle.is_null(), "a failure leaves no session to free");

    let r = SapflowTranscodeRendition {
        id: 0,
        codec: CodecKind::H264.to_wire(),
        width: 1280,
        height: 720,
        bitrate_bps: 2_000_000,
        fps: 30,
        keyframe_interval_frames: 60,
        allow_b_frames: false,
    };
    assert_eq!(
        sapflow_transcode_session_create(
            CodecKind::H264.to_wire(),
            [1u8; 4].as_ptr(),
            4,
            &r,
            1,
            &mut handle,
        ),
        SapflowTranscodeStatus::InvalidConfig
    );

    // An unknown mode is refused even when everything else is valid.
    let (avcc, w, h) = sample_avcc_320p();
    let valid = SapflowTranscodeRendition {
        width: w,
        height: h,
        ..r
    };
    handle = ptr::dangling_mut();
    assert_eq!(
        sapflow_transcode_session_create_with_mode(
            2,
            CodecKind::H264.to_wire(),
            avcc.as_ptr(),
            avcc.len(),
            &valid,
            1,
            &mut handle,
        ),
        SapflowTranscodeStatus::InvalidConfig
    );
    assert!(handle.is_null());

    let mut telemetry = SapflowTranscodeTelemetry::default();
    assert_eq!(
        sapflow_transcode_session_telemetry(ptr::null(), &mut telemetry),
        SapflowTranscodeStatus::NullPointer
    );

    // Freeing null handle and empty batch are safe no-ops.
    sapflow_transcode_session_free(ptr::null_mut());
    sapflow_transcode_batch_free(SapflowTranscodeBatch {
        packets_ptr: ptr::null_mut(),
        packets_len: 0,
    });

    let c_caps = sapflow_transcode_probe();
    let r_caps = probe_capabilities();
    assert_eq!(c_caps.backend, r_caps.backend.to_wire());
    assert_eq!(
        c_caps.metal_compatible_surfaces,
        r_caps.metal_compatible_surfaces
    );
    const { assert!(MAX_FRAME_BYTES >= 16 * 1024 * 1024) };
}

#[cfg(not(target_os = "macos"))]
#[test]
fn non_macos_returns_unsupported_backend_without_fallback() {
    let (avcc, w, h) = sample_avcc_320p();
    let ladder = [sample_rendition(0, CodecKind::H264, w, h)];
    let err = match TranscodeSession::new(CodecKind::H264, &avcc, &ladder) {
        Ok(_) => panic!("expected UnsupportedBackend on non-macOS host"),
        Err(e) => e,
    };
    assert_eq!(err, TranscodeError::UnsupportedBackend);
}

#[cfg(target_os = "macos")]
mod macos_hw_tests {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::{Duration, SystemTime};

    use sapflow_hls::codec::{H264Config, HevcConfig, access_unit_avcc, hevc_access_unit_hvcc};
    use sapflow_hls::fmp4_kit::read::{TrackCodec, parse_fragment_prefix, parse_init_prefix};
    use sapflow_hls::playlist::{self, RuleCheck};
    use sapflow_hls::{EsIngest, MuxerConfig, PartLookup};
    use sapflow_transcode_ffi::{
        BackendKind, CodecKind, RenditionSpec, SessionMode, TranscodeError, TranscodeSession,
        TranscodedSample, probe_capabilities,
    };

    /// Whether to run a hardware test. `SAPFLOW_REQUIRE_HARDWARE` turns a skip
    /// into a failure, so a gate cannot pass without testing anything.
    fn has_hardware() -> bool {
        let found = probe_capabilities().backend == BackendKind::VideoToolboxMetal;
        assert!(
            found || std::env::var_os("SAPFLOW_REQUIRE_HARDWARE").is_none(),
            "SAPFLOW_REQUIRE_HARDWARE set but hardware transcoding is unavailable"
        );
        found
    }

    fn find_ffmpeg() -> Option<&'static str> {
        let ok = Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            return Some("ffmpeg");
        }
        if std::env::var_os("SAPFLOW_REQUIRE_FFMPEG").is_some() {
            panic!("SAPFLOW_REQUIRE_FFMPEG set but ffmpeg is missing");
        }
        None
    }

    const TEST_PICTURE: &str = "testsrc2=size=1920x1080:rate=30";

    fn generate_1080p_fmp4(ffmpeg: &str, frames: u32) -> Vec<u8> {
        let encoder = ["-c:v", "libx264", "-profile:v", "high", "-bf", "0"];
        generate_fmp4(ffmpeg, TEST_PICTURE, frames, &encoder)
    }

    /// A source whose B-frames are also used as references, so frames are
    /// decoded two places away from where they are shown.
    fn generate_b_pyramid_fmp4(ffmpeg: &str, frames: u32, codec: CodecKind) -> Vec<u8> {
        generate_b_pyramid_of(ffmpeg, TEST_PICTURE, frames, codec)
    }

    fn generate_b_pyramid_of(
        ffmpeg: &str,
        picture: &str,
        frames: u32,
        codec: CodecKind,
    ) -> Vec<u8> {
        let encoder: &[&str] = match codec {
            CodecKind::H264 => &[
                "-c:v",
                "libx264",
                "-profile:v",
                "high",
                "-bf",
                "3",
                "-b_strategy",
                "0",
                "-x264-params",
                "b-pyramid=normal",
            ],
            CodecKind::Hevc => &[
                "-c:v",
                "libx265",
                "-tag:v",
                "hvc1",
                "-x265-params",
                "log-level=error:bframes=3:b-adapt=0:b-pyramid=1:open-gop=0",
            ],
            CodecKind::Av1 => unreachable!(),
        };
        generate_fmp4(ffmpeg, picture, frames, encoder)
    }

    fn generate_fmp4(ffmpeg: &str, picture: &str, frames: u32, encoder: &[&str]) -> Vec<u8> {
        let out = Command::new(ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                picture,
                "-frames:v",
                &frames.to_string(),
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-keyint_min",
                "30",
            ])
            .args(encoder)
            .args([
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
                "pipe:1",
            ])
            .output()
            .expect("run ffmpeg testsrc2");
        assert!(
            out.status.success(),
            "ffmpeg testsrc2 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn decode_framemd5_count(ffmpeg: &str, mp4: &[u8]) -> usize {
        String::from_utf8_lossy(&decode(ffmpeg, mp4, &["-f", "framemd5"]))
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .count()
    }

    /// The brightness of each frame shown, for a source of plain frames.
    fn decode_brightness(ffmpeg: &str, mp4: &[u8]) -> Vec<u8> {
        let output = ["-vf", "scale=2:2", "-pix_fmt", "yuv420p", "-f", "rawvideo"];
        // Four brightness bytes, then one of each colour.
        decode(ffmpeg, mp4, &output)
            .chunks(6)
            .map(|frame| frame[0])
            .collect()
    }

    fn decode(ffmpeg: &str, mp4: &[u8], output: &[&str]) -> Vec<u8> {
        let mut child = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-xerror", "-i", "pipe:0"])
            .args(output)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ffmpeg");
        let mut stdin = child.stdin.take().expect("stdin");
        let mp4 = mp4.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&mp4).expect("write mp4"));
        let out = child.wait_with_output().expect("wait ffmpeg");
        writer.join().expect("write mp4");
        assert!(
            out.status.success(),
            "ffmpeg decode failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    struct SourceFrame {
        data: Vec<u8>,
        pts_90k: i64,
        dts_90k: i64,
    }

    /// Reads the `avcC` or `hvcC` record and every video sample from a generated fMP4.
    fn read_source(mp4: &[u8]) -> (Vec<u8>, Vec<SourceFrame>) {
        let (init, mut rest) = parse_init_prefix(mp4).expect("parse generated init");
        let track = init.tracks().next().expect("video track");
        let config = match track.codec {
            TrackCodec::Avc(avc) => avc.raw.to_vec(),
            TrackCodec::Hevc(hevc) => hevc.raw.to_vec(),
            other => panic!("unexpected source codec {other:?}"),
        };
        let defaults = init.track_defaults(track.track_id);
        let fallback_duration = defaults.map_or(3_000, |d| d.default_sample_duration);
        let fallback_size = defaults.map(|d| d.default_sample_size);
        let timescale = i128::from(track.timescale.max(1));
        let to_90k = |ticks: i128| (ticks.max(0) * 90_000 / timescale) as i64;

        let mut frames = Vec::new();
        while !rest.is_empty() && rest.get(4..8) != Some(b"mfra") {
            let (frag, next) = parse_fragment_prefix(rest).expect("parse fragment");
            rest = next;
            let Some(traf) = frag.track(track.track_id) else {
                continue;
            };
            let mut cursor = traf.base_media_decode_time.unwrap_or(0);
            for trun in traf.truns() {
                let slices = frag
                    .sample_slices(traf, trun, fallback_size)
                    .expect("sample slices");
                for (sample, payload) in slices {
                    let duration = sample
                        .duration
                        .or(traf.tfhd.default_sample_duration)
                        .unwrap_or(fallback_duration);
                    let dts = i128::from(cursor);
                    frames.push(SourceFrame {
                        data: payload.to_vec(),
                        pts_90k: to_90k(dts + i128::from(sample.cts.unwrap_or(0))),
                        dts_90k: to_90k(dts),
                    });
                    cursor = cursor.saturating_add(u64::from(duration));
                }
            }
        }
        (config, frames)
    }

    fn rung(id: u8, codec: CodecKind, width: u16, height: u16, bitrate_bps: u32) -> RenditionSpec {
        RenditionSpec {
            id,
            codec,
            width,
            height,
            bitrate_bps,
            fps: 30,
            keyframe_interval_frames: 30,
            allow_b_frames: false,
        }
    }

    fn two_rungs() -> [RenditionSpec; 2] {
        [
            rung(0, CodecKind::H264, 1280, 720, 2_500_000),
            rung(1, CodecKind::H264, 854, 480, 1_200_000),
        ]
    }

    /// Runs `work` on another thread and fails if it has not finished in a minute.
    fn finishes<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(value) => value,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("transcoder hung"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::panic::resume_unwind(worker.join().expect_err("worker panicked"))
            }
        }
    }

    #[test]
    fn macos_session_survives_being_dropped_mid_stream() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 12));
        finishes(move || {
            for count in 1..=frames.len() {
                let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &two_rungs())
                    .expect("create VideoToolbox session");
                for frame in &frames[..count] {
                    session
                        .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                        .expect("submit hardware frame");
                }
            }
        });
    }

    #[test]
    fn macos_session_reports_corrupt_frames_and_recovers() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 12));
        finishes(move || {
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &two_rungs())
                .expect("create VideoToolbox session");
            // An IDR slice NAL unit whose contents are not a slice.
            let mut corrupt = vec![0, 0, 0, 64, 0x65];
            corrupt.resize(4 + 64, 0xff);
            let mut errors = 0;
            for frame in &frames {
                let sent = session.submit_frame(&corrupt, frame.pts_90k, frame.dts_90k, false);
                errors += usize::from(sent.is_err());
            }
            errors += usize::from(session.flush().is_err());
            assert!(errors > 0, "corrupt frames were not reported");

            // The same session still accepts a clean stream, twice, and each
            // flush returns every frame sent before it.
            for _ in 0..2 {
                let mut out = Vec::new();
                for frame in &frames {
                    out.extend(
                        session
                            .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                            .expect("submit after corrupt frames"),
                    );
                }
                out.extend(session.flush().expect("flush after corrupt frames"));
                assert_eq!(out.len(), frames.len() * 2);
            }
        });
    }

    #[test]
    fn macos_probe_reports_videotoolbox_and_metal() {
        if !has_hardware() {
            return;
        }
        let caps = probe_capabilities();
        assert_eq!(caps.backend, BackendKind::VideoToolboxMetal);
        assert!(caps.iosurface_zero_copy);
        assert!(caps.metal_compatible_surfaces);
        assert!(caps.h264_hw_decode);
        assert!(caps.hevc_hw_decode);
        assert!(caps.h264_hw_encode);
        assert!(caps.hevc_hw_encode);
    }

    #[test]
    fn macos_hardware_videotoolbox_transcode_ladder_to_llhls() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }

        let mp4 = generate_1080p_fmp4(ffmpeg, 90);
        let (avcc, frames) = read_source(&mp4);
        assert_eq!(frames.len(), 90);
        let renditions = [
            rung(0, CodecKind::H264, 1280, 720, 2_500_000),
            rung(1, CodecKind::H264, 854, 480, 1_200_000),
            rung(2, CodecKind::Hevc, 1280, 720, 1_800_000),
        ];

        for mode in [SessionMode::Live, SessionMode::File] {
            let mut session =
                TranscodeSession::with_mode(mode, CodecKind::H264, &avcc, &renditions)
                    .expect("create VideoToolbox session");

            let mut all_samples = Vec::new();
            for (index, frame) in frames.iter().enumerate() {
                let batch = session
                    .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, index == 0)
                    .expect("submit hardware frame");
                all_samples.extend(batch);
            }
            all_samples.extend(session.flush().expect("flush hardware session"));

            // Renditions encode in parallel, but each keeps the source order.
            let source_pts: Vec<i64> = frames.iter().map(|f| f.pts_90k).collect();
            for rendition in 0..3 {
                let pts: Vec<i64> = all_samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition)
                    .map(|s| s.pts_90khz)
                    .collect();
                assert_eq!(pts, source_pts, "rendition {rendition} order");
            }

            let telemetry = session.telemetry();
            assert_eq!(telemetry.frames_decoded, 90);
            assert_eq!(telemetry.frames_encoded, 90 * 3);
            assert!(telemetry.hardware_accelerated);
            assert!(telemetry.zero_copy_surface);
            assert!(telemetry.metal_compatible_surfaces);
            assert_eq!(telemetry.gpu_surface_transfers, 90 * 3);
            assert_eq!(telemetry.real_time_encoding, mode == SessionMode::Live);

            // Every rendition has the scheduled keyframes on the same frames. A busy
            // encoder in file mode may add others, which moves where the open part
            // starts.
            for rendition in 0..3u16 {
                let keyframes: Vec<i64> = all_samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition && s.keyframe)
                    .map(|s| s.pts_90khz)
                    .collect();
                let scheduled = [source_pts[0], source_pts[30], source_pts[60]];
                match mode {
                    SessionMode::Live => assert_eq!(keyframes, scheduled),
                    SessionMode::File => {
                        assert!(scheduled.iter().all(|pts| keyframes.contains(pts)));
                    }
                }
            }
            let decoded = package_and_decode(ffmpeg, &all_samples, 3);
            match mode {
                SessionMode::Live => assert_eq!(decoded, [84, 84, 84]),
                SessionMode::File => assert!(decoded.iter().all(|n| (84..90).contains(n))),
            }
        }
    }

    /// Packages every rendition as LL-HLS, checks the playlists and returns how
    /// many packaged frames FFmpeg decodes from each. The newest part is still
    /// open, so its frames are not counted.
    fn package_and_decode(
        ffmpeg: &str,
        all_samples: &[TranscodedSample],
        renditions: usize,
    ) -> Vec<usize> {
        package(all_samples, renditions)
            .iter()
            .map(|mp4| decode_framemd5_count(ffmpeg, mp4))
            .collect()
    }

    /// Packages each rendition as LL-HLS and returns its sealed parts as one fMP4.
    fn package(all_samples: &[TranscodedSample], renditions: usize) -> Vec<Vec<u8>> {
        let cfg = MuxerConfig {
            part_min: Duration::from_millis(200),
            segment_min: Duration::from_secs(1),
            ..MuxerConfig::default()
        };
        let mut ingests: Vec<EsIngest> = (0..renditions)
            .map(|_| {
                let mut ingest = EsIngest::new(cfg);
                ingest.set_expect_audio(false);
                ingest
            })
            .collect();

        let now = SystemTime::UNIX_EPOCH;
        for pkt in all_samples {
            let idx = usize::from(pkt.rendition_index);
            match pkt.codec {
                CodecKind::H264 => {
                    let mut au = access_unit_avcc(&pkt.sample_data, 4);
                    au.idr = au.idr || pkt.keyframe;
                    if let Some(ref cfg_bytes) = pkt.config_record {
                        let h264 = sapflow_hls::codec::avc_decoder_config(cfg_bytes)
                            .and_then(|(s, p, _)| H264Config::new(&s, &p).map(|_| (s, p)))
                            .expect("valid output avcC");
                        au.sps = Some(h264.0);
                        au.pps = Some(h264.1);
                    }
                    ingests[idx]
                        .video(pkt.dts_90khz, pkt.pts_90khz, au, now)
                        .expect("ingest H.264 transcoded frame");
                }
                CodecKind::Hevc => {
                    let mut au = hevc_access_unit_hvcc(&pkt.sample_data, 4);
                    au.idr = au.idr || pkt.keyframe;
                    if let Some(ref cfg_bytes) = pkt.config_record {
                        let parsed_hevc =
                            HevcConfig::from_hvcc(cfg_bytes).expect("valid output hvcC");
                        let raw = sapflow_hls::bitstream_kit::hevc::parse_hvcc(&parsed_hevc.hvcc)
                            .expect("parse output hvcC");
                        au.vps = Some(raw.vps.to_vec());
                        au.sps = Some(raw.sps.to_vec());
                        au.pps = Some(raw.pps.to_vec());
                    }
                    ingests[idx]
                        .hevc_video(pkt.dts_90khz, pkt.pts_90khz, au, now)
                        .expect("ingest HEVC transcoded frame");
                }
                CodecKind::Av1 => unreachable!(),
            }
        }

        let mut packaged = Vec::new();
        for (idx, ing) in ingests.iter().enumerate() {
            let muxer = ing.muxer().expect("muxer created");
            assert!(muxer.has_content(), "rendition {idx} has content");
            let pl = playlist::media(muxer, "v");
            let check = RuleCheck::default().check_with_byte_cap(&pl, muxer.window_byte_capped());
            assert!(
                check.is_ok(),
                "RuleCheck failed for rendition {idx}: {check:?}"
            );

            let mut fmp4 = muxer.init().to_vec();
            for id in muxer.epoch_first_part_id()..muxer.next_part_id() {
                if let PartLookup::Found(p) = muxer.part(id) {
                    fmp4.extend_from_slice(&p.data);
                }
            }
            packaged.push(fmp4);
        }
        packaged
    }

    #[test]
    fn macos_scheduled_keyframes_line_up_across_renditions() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (config, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 150));

        // Left to its own interval, the encoder places keyframes differently in each
        // size once B-frames are on.
        let ladder = [
            rung(0, CodecKind::H264, 1280, 720, 2_500_000),
            rung(1, CodecKind::H264, 854, 480, 1_200_000),
            rung(2, CodecKind::Hevc, 1280, 720, 1_800_000),
        ]
        .map(|r| RenditionSpec {
            keyframe_interval_frames: 60,
            allow_b_frames: true,
            ..r
        });
        let scheduled = [0, 60, 120].map(|i: usize| frames[i].pts_90k);
        for mode in [SessionMode::Live, SessionMode::File] {
            let mut session = TranscodeSession::with_mode(mode, CodecKind::H264, &config, &ladder)
                .expect("open session");
            let mut samples = Vec::new();
            for f in &frames {
                samples.extend(
                    session
                        .submit_frame(&f.data, f.pts_90k, f.dts_90k, false)
                        .expect("submit frame"),
                );
            }
            samples.extend(session.flush().expect("flush session"));
            for rendition in 0..3u16 {
                let keyframes: Vec<i64> = samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition && s.keyframe)
                    .map(|s| s.pts_90khz)
                    .collect();
                match mode {
                    SessionMode::Live => assert_eq!(keyframes, scheduled, "{rendition}"),
                    SessionMode::File => assert!(
                        scheduled.iter().all(|pts| keyframes.contains(pts)),
                        "rendition {rendition}: {keyframes:?}"
                    ),
                }
            }
        }
    }

    #[test]
    fn macos_a_slow_source_keeps_its_keyframe_schedule() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (config, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 150));
        // The ladder says 30 fps, but the frames arrive at 10 fps.
        let ladder = two_rungs().map(|r| RenditionSpec {
            keyframe_interval_frames: 60,
            ..r
        });
        let mut session =
            TranscodeSession::new(CodecKind::H264, &config, &ladder).expect("open session");
        let mut samples = Vec::new();
        for f in &frames {
            samples.extend(
                session
                    .submit_frame(&f.data, 3 * f.pts_90k, 3 * f.dts_90k, false)
                    .expect("submit frame"),
            );
        }
        samples.extend(session.flush().expect("flush session"));
        let scheduled = [0, 60, 120].map(|i: usize| 3 * frames[i].pts_90k);
        for rendition in 0..2 {
            let keyframes: Vec<i64> = samples
                .iter()
                .filter(|s| s.rendition_index == rendition && s.keyframe)
                .map(|s| s.pts_90khz)
                .collect();
            assert_eq!(keyframes, scheduled, "rendition {rendition}");
        }
    }

    #[test]
    fn macos_b_frame_sources_come_out_in_presentation_order() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        for codec in [CodecKind::H264, CodecKind::Hevc] {
            let (config, frames) = read_source(&generate_b_pyramid_fmp4(ffmpeg, 90, codec));
            assert_eq!(frames.len(), 90);
            let decode_order: Vec<i64> = frames.iter().map(|f| f.pts_90k).collect();
            let mut shown_order = decode_order.clone();
            shown_order.sort_unstable();
            assert_ne!(
                decode_order, shown_order,
                "{codec:?} source has no B-frames"
            );

            let samples = finishes(move || {
                let mut session = TranscodeSession::new(codec, &config, &two_rungs())
                    .expect("create VideoToolbox session");
                let mut samples = Vec::new();
                for frame in &frames {
                    samples.extend(
                        session
                            .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                            .expect("submit hardware frame"),
                    );
                }
                samples.extend(session.flush().expect("flush hardware session"));
                samples
            });
            for rendition in 0..2 {
                let pts: Vec<i64> = samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition)
                    .map(|s| s.pts_90khz)
                    .collect();
                assert_eq!(pts, shown_order, "{codec:?} rendition {rendition} order");
            }
            assert_eq!(package_and_decode(ffmpeg, &samples, 2), [84, 84]);
        }
    }

    #[test]
    fn macos_session_survives_being_dropped_with_b_frames_held() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_b_pyramid_fmp4(ffmpeg, 12, CodecKind::H264));
        finishes(move || {
            for count in 1..=frames.len() {
                let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &two_rungs())
                    .expect("create VideoToolbox session");
                for frame in &frames[..count] {
                    session
                        .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                        .expect("submit hardware frame");
                }
            }
        });
    }

    #[test]
    fn macos_each_time_keeps_its_own_picture() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        // Each frame is four steps brighter than the one before it.
        let picture = "color=size=32x18:rate=30,format=yuv420p,\
            geq=lum='16+4*N':cb=128:cr=128,scale=1920:1080";
        for codec in [CodecKind::H264, CodecKind::Hevc] {
            let source = generate_b_pyramid_of(ffmpeg, picture, 48, codec);
            let (config, frames) = read_source(&source);
            let samples = finishes(move || {
                let mut session = TranscodeSession::new(codec, &config, &two_rungs())
                    .expect("create VideoToolbox session");
                let mut samples = Vec::new();
                for frame in &frames {
                    samples.extend(
                        session
                            .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                            .expect("submit hardware frame"),
                    );
                }
                samples.extend(session.flush().expect("flush hardware session"));
                samples
            });
            for (rendition, mp4) in package(&samples, 2).iter().enumerate() {
                let shown = decode_brightness(ffmpeg, mp4);
                assert!(shown.len() >= 40, "{codec:?} {rendition}: {shown:?}");
                assert!(
                    shown
                        .iter()
                        .enumerate()
                        .all(|(i, &level)| usize::from(level).abs_diff(16 + 4 * i) <= 1),
                    "{codec:?} {rendition}: {shown:?}"
                );
            }
        }
    }

    #[test]
    fn macos_a_source_with_late_presentation_times_loses_nothing() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        // Two seconds between the two times keeps as many surfaces held as the
        // session allows.
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 60));
        finishes(move || {
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &two_rungs())
                .expect("create VideoToolbox session");
            let mut samples = Vec::new();
            for frame in &frames {
                samples.extend(
                    session
                        .submit_frame(&frame.data, frame.pts_90k + 180_000, frame.dts_90k, false)
                        .expect("submit hardware frame"),
                );
            }
            samples.extend(session.flush().expect("flush hardware session"));
            assert_eq!(samples.len(), frames.len() * 2);
            assert_eq!(session.telemetry().frames_dropped_late, 0);
        });
    }

    #[test]
    fn macos_session_continues_when_timestamps_start_again() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        // The restart falls inside the encoders' own keyframe interval.
        let (avcc, frames) = read_source(&generate_b_pyramid_fmp4(ffmpeg, 24, CodecKind::H264));
        finishes(move || {
            let [plain, mut with_b_frames] = two_rungs();
            with_b_frames.allow_b_frames = true;
            let ladder = [plain, with_b_frames];
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &ladder)
                .expect("create VideoToolbox session");
            let mut samples = Vec::new();
            for _ in 0..2 {
                for frame in &frames {
                    samples.extend(
                        session
                            .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                            .expect("submit hardware frame"),
                    );
                }
            }
            samples.extend(session.flush().expect("flush hardware session"));

            let mut shown_order: Vec<i64> = frames.iter().map(|f| f.pts_90k).collect();
            shown_order.sort_unstable();
            for rendition in 0..2 {
                let out: Vec<_> = samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition)
                    .collect();
                assert_eq!(out.len(), frames.len() * 2, "rendition {rendition}");
                // The first timeline is finished before the second begins.
                for timeline in out.chunks(frames.len()) {
                    assert!(timeline[0].keyframe, "rendition {rendition}");
                    let mut pts: Vec<i64> = timeline.iter().map(|s| s.pts_90khz).collect();
                    pts.sort_unstable();
                    assert_eq!(pts, shown_order, "rendition {rendition} order");
                }
            }
            assert_eq!(session.telemetry().frames_dropped_late, 0);
        });
    }

    #[test]
    fn macos_a_corrupt_frame_costs_no_other_samples() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        // The source has keyframes at 0 and 30.
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 40));
        finishes(move || {
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &two_rungs())
                .expect("create VideoToolbox session");
            let mut corrupt = vec![0, 0, 0, 64, 0x65];
            corrupt.resize(4 + 64, 0xff);
            let mut samples = Vec::new();
            let mut decoded = Vec::new();
            for (i, frame) in frames.iter().enumerate() {
                let data = if i == 12 { &corrupt } else { &frame.data };
                match session.submit_frame(data, frame.pts_90k, frame.dts_90k, false) {
                    Ok(ready) => {
                        samples.extend(ready);
                        decoded.push(frame.pts_90k);
                    }
                    Err(e) => assert_eq!(e, TranscodeError::BackendExecutionFailed),
                }
            }
            samples.extend(session.flush().expect("flush after a corrupt frame"));

            // The decoder may refuse frames until the next keyframe, but not past it.
            assert!(!decoded.contains(&frames[12].pts_90k));
            assert!(frames[..12].iter().all(|f| decoded.contains(&f.pts_90k)));
            assert!(frames[30..].iter().all(|f| decoded.contains(&f.pts_90k)));
            for rendition in 0..2 {
                let out: Vec<i64> = samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition)
                    .map(|s| s.pts_90khz)
                    .collect();
                assert_eq!(out, decoded, "rendition {rendition}");
            }
        });
    }

    #[test]
    fn macos_hevc_sessions_continue_when_timestamps_start_again() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 24));
        finishes(move || {
            let mut ladder = [
                rung(0, CodecKind::Hevc, 1280, 720, 2_500_000),
                rung(1, CodecKind::Hevc, 854, 480, 1_200_000),
            ];
            ladder[1].allow_b_frames = true;
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &ladder)
                .expect("create VideoToolbox session");
            let mut samples = Vec::new();
            for timeline in 0..3 {
                for (i, frame) in frames.iter().enumerate() {
                    // From the second timeline on, the first frame decoded is shown
                    // after the next two. The source has no B-frames, so its
                    // presentation times can be given in any order.
                    let shown = match (timeline, i % 3) {
                        (0, _) => i,
                        (_, 0) => i + 2,
                        _ => i - 1,
                    };
                    samples.extend(
                        session
                            .submit_frame(&frame.data, frames[shown].pts_90k, frame.dts_90k, false)
                            .expect("submit hardware frame"),
                    );
                }
            }
            samples.extend(session.flush().expect("flush hardware session"));

            let shown_order: Vec<i64> = frames.iter().map(|f| f.pts_90k).collect();
            for rendition in 0..2 {
                let out: Vec<_> = samples
                    .iter()
                    .filter(|s| s.rendition_index == rendition)
                    .collect();
                assert_eq!(out.len(), frames.len() * 3, "rendition {rendition}");
                for timeline in out.chunks(frames.len()) {
                    assert!(timeline[0].keyframe, "rendition {rendition}");
                    assert_eq!(timeline[0].pts_90khz, shown_order[0]);
                    let mut pts: Vec<i64> = timeline.iter().map(|s| s.pts_90khz).collect();
                    pts.sort_unstable();
                    assert_eq!(pts, shown_order, "rendition {rendition} order");
                    assert!(
                        timeline.windows(2).all(|w| w[0].dts_90khz < w[1].dts_90khz),
                        "rendition {rendition} decode times"
                    );
                    assert!(timeline[0].dts_90khz <= timeline[0].pts_90khz);
                }
            }
            assert_eq!(session.telemetry().frames_dropped_late, 0);
        });
    }

    #[test]
    fn macos_forced_keyframe_stays_on_its_own_frame() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_b_pyramid_fmp4(ffmpeg, 24, CodecKind::H264));
        // A P-frame: it is decoded before the B-frames that are shown first.
        let forced = (8..frames.len())
            .find(|&i| frames[i + 1].pts_90k < frames[i].pts_90k)
            .expect("a frame shown after the next one decoded");
        let forced_pts = frames[forced].pts_90k;
        let samples = finishes(move || {
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &two_rungs())
                .expect("create VideoToolbox session");
            let mut samples = Vec::new();
            for (index, frame) in frames.iter().enumerate() {
                samples.extend(
                    session
                        .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, index == forced)
                        .expect("submit hardware frame"),
                );
            }
            samples.extend(session.flush().expect("flush hardware session"));
            samples
        });
        for rendition in 0..2 {
            let keyframes: Vec<i64> = samples
                .iter()
                .filter(|s| s.rendition_index == rendition && s.keyframe)
                .map(|s| s.pts_90khz)
                .collect();
            assert_eq!(keyframes.len(), 2, "rendition {rendition}: {keyframes:?}");
            assert_eq!(keyframes[1], forced_pts, "rendition {rendition}");
        }
    }

    #[test]
    fn macos_decode_times_rise_when_the_source_leaps_ahead() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 60));
        let mut hevc = rung(0, CodecKind::Hevc, 1280, 720, 1_800_000);
        hevc.allow_b_frames = true;
        let samples = finishes(move || {
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &[hevc])
                .expect("create VideoToolbox session");
            let mut samples = Vec::new();
            for (i, frame) in frames.iter().enumerate() {
                // Two minutes are missing after the first 32 frames.
                let gap = if i < 32 { 0 } else { 2 * 60 * 90_000 };
                let (pts, dts) = (frame.pts_90k + gap, frame.dts_90k + gap);
                samples.extend(
                    session
                        .submit_frame(&frame.data, pts, dts, false)
                        .expect("submit hardware frame"),
                );
            }
            samples.extend(session.flush().expect("flush hardware session"));
            samples
        });
        assert_eq!(samples.len(), 60);
        let times: Vec<_> = samples.iter().map(|s| (s.dts_90khz, s.pts_90khz)).collect();
        assert!(
            times.windows(2).any(|w| w[1].1 < w[0].1),
            "the encoder made no B-frames"
        );
        assert!(times.windows(2).all(|w| w[0].0 < w[1].0), "{times:?}");
        let first = samples.iter().find(|s| s.pts_90khz > 60 * 90_000);
        assert!(first.is_some_and(|s| s.keyframe));
    }

    #[test]
    fn macos_hevc_keyframes_never_open_a_group() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        if !has_hardware() {
            return;
        }
        let (avcc, frames) = read_source(&generate_1080p_fmp4(ffmpeg, 90));
        let mut hevc = rung(0, CodecKind::Hevc, 1280, 720, 1_800_000);
        hevc.allow_b_frames = true;
        let samples = finishes(move || {
            let mut session = TranscodeSession::new(CodecKind::H264, &avcc, &[hevc])
                .expect("create VideoToolbox session");
            let mut samples = Vec::new();
            for frame in &frames {
                samples.extend(
                    session
                        .submit_frame(&frame.data, frame.pts_90k, frame.dts_90k, false)
                        .expect("submit hardware frame"),
                );
            }
            samples.extend(session.flush().expect("flush hardware session"));
            samples
        });
        assert!(
            samples.windows(2).any(|w| w[1].pts_90khz < w[0].pts_90khz),
            "the encoder made no B-frames"
        );
        let mut intra = Vec::new();
        for sample in &samples {
            let mut rest = sample.sample_data.as_slice();
            while let Some((len, tail)) = rest.split_first_chunk::<4>() {
                let (nal, next) = tail.split_at(u32::from_be_bytes(*len) as usize);
                let kind = (nal[0] >> 1) & 0x3f;
                if (16..=21).contains(&kind) {
                    intra.push((sample.pts_90khz, kind));
                }
                rest = next;
            }
        }
        // 19 and 20 are IDR pictures; 21 (CRA) lets later frames use earlier ones.
        assert!(intra.len() >= 3, "{intra:?}");
        assert!(
            intra.iter().all(|&(_, kind)| kind == 19 || kind == 20),
            "{intra:?}"
        );
    }
}
