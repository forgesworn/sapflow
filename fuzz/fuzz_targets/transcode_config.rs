//! Fuzz `sapflow-transcode-ffi` configuration parsing, ABR ladder bounds and C ABI guards.
#![no_main]

use std::ptr;

use libfuzzer_sys::fuzz_target;
use sapflow_transcode_ffi::{
    CodecKind, MAX_HEIGHT, MAX_RENDITIONS, MAX_WIDTH, MIN_HEIGHT, MIN_WIDTH, RenditionSpec,
    SapflowTranscodeRendition, SapflowTranscodeStatus, decode_wire_ladder,
    sapflow_transcode_probe, sapflow_transcode_session_create,
    sapflow_transcode_session_create_with_mode, sapflow_transcode_session_free, validate_ladder,
    validate_source_config,
};

fuzz_target!(|data: &[u8]| {
    if data.len() > 65_536 {
        return;
    }

    for codec in [CodecKind::H264, CodecKind::Hevc, CodecKind::Av1] {
        if let Ok(cfg) = validate_source_config(codec, data) {
            assert!(cfg.width >= MIN_WIDTH && cfg.width <= MAX_WIDTH);
            assert!(cfg.height >= MIN_HEIGHT && cfg.height <= MAX_HEIGHT);
            assert!((1..=4).contains(&cfg.nal_length_size));
            assert!(!cfg.sps.is_empty());
            assert!(!cfg.pps.is_empty());
        }
    }

    if let Ok((src, renditions)) = decode_wire_ladder(data) {
        assert!(!renditions.is_empty() && renditions.len() <= MAX_RENDITIONS);
        assert!(validate_ladder(src.width, src.height, &renditions).is_ok());
    }

    // Exercise pure ladder validator with fuzz-derived geometry.
    if data.len() >= 12 {
        let src_w = u16::from_be_bytes([data[0], data[1]]);
        let src_h = u16::from_be_bytes([data[2], data[3]]);
        let spec = RenditionSpec {
            id: data[4],
            codec: CodecKind::from_wire(data[5] % 4).unwrap_or(CodecKind::Av1),
            width: u16::from_be_bytes([data[6], data[7]]),
            height: u16::from_be_bytes([data[8], data[9]]),
            bitrate_bps: u32::from(data[10]) * 100_000,
            fps: u16::from(data[11]),
            keyframe_interval_frames: u16::from(data[4]).max(1),
            allow_b_frames: (data[5] & 0x80) != 0,
        };
        let _ = validate_ladder(src_w, src_h, &[spec]);
    }

    // Exercise C ABI guard paths without allocating host VideoToolbox codecs.
    let _ = sapflow_transcode_probe();
    let mut handle = ptr::null_mut();
    let bad_rendition = SapflowTranscodeRendition {
        id: 0,
        codec: 255,
        width: 1280,
        height: 720,
        bitrate_bps: 1_500_000,
        fps: 30,
        keyframe_interval_frames: 60,
        allow_b_frames: false,
    };
    let status = sapflow_transcode_session_create(
        0,
        data.as_ptr(),
        data.len(),
        &bad_rendition,
        1,
        &mut handle,
    );
    assert_ne!(status, SapflowTranscodeStatus::Ok);
    sapflow_transcode_session_free(handle);
    let status = sapflow_transcode_session_create_with_mode(
        data.first().copied().unwrap_or(0),
        0,
        data.as_ptr(),
        data.len(),
        &bad_rendition,
        1,
        &mut handle,
    );
    assert_ne!(status, SapflowTranscodeStatus::Ok);
    sapflow_transcode_session_free(handle);
});
