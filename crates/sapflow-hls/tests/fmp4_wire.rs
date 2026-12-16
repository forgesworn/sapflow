//! Frozen against the direct-mdat release build at 3e751a1530081ea6004f40fda3eb64b64933dd00.
//! Hash complete, length-prefixed headers so a change to any box is visible.
//! The indexed fields exercise signalling, not decoder support for every profile.

use sapflow_hls::{
    codec::{AacConfig, H264Config},
    fmp4::{init_segment, init_segment_for_native_recording, init_segment_for_tracks},
    recording_timing::RecordingPresentation,
};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn video() -> H264Config {
    H264Config::new(
        &[
            0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03,
            0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
        ],
        &[0x68, 0xef, 0xbc, 0x80],
    )
    .expect("valid SPS")
}

#[test]
fn init_headers_match_pre_kit_sapflow() {
    let mut digest = Sha256::new();
    let mut add = |header: &[u8]| {
        assert!(!header.is_empty());
        digest.update((header.len() as u64).to_be_bytes());
        digest.update(header);
    };
    let video = video();
    add(&init_segment(&video, None));
    let rates = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    for (index, sample_rate) in rates.into_iter().enumerate() {
        for object_type in 1..=30 {
            for channels in 0..=15 {
                let audio = AacConfig {
                    object_type,
                    sample_rate_index: index as u8,
                    sample_rate,
                    channels,
                };
                add(&init_segment(&video, Some(&audio)));
                add(&init_segment_for_tracks(None, Some(&audio), Duration::ZERO)
                    .expect("audio init"));
            }
        }
    }
    let audio = AacConfig::from_audio_specific_config(&[0x11, 0x88]).expect("mono 48 kHz");
    for ms in [0, 12345, u64::from(u32::MAX) + 1, u64::MAX] {
        for track in [None, Some(&audio)] {
            add(
                &init_segment_for_tracks(Some(&video), track, Duration::from_millis(ms))
                    .expect("file"),
            );
        }
    }
    for audio_start in [0, 37, 1 << 35] {
        for video_start in [None, Some(0), Some(999), Some(1 << 34)] {
            let presentation = RecordingPresentation {
                audio_start,
                audio_frames: 97 * 1024,
                leading_frames: 2112,
                trailing_frames: 860,
                video_start,
                video_end: video_start.map(|start| start + 180000),
            };
            add(&init_segment_for_native_recording(
                video_start.map(|_| &video),
                &audio,
                &presentation,
            )
            .expect("edited"));
        }
    }
    assert_eq!(
        <[u8; 32]>::from(digest.finalize()),
        [
            81, 99, 151, 91, 138, 9, 162, 18, 164, 60, 65, 35, 37, 173, 14, 65, 141, 114, 143, 152,
            91, 210, 189, 249, 53, 98, 200, 23, 22, 188, 95, 129
        ]
    );
}

#[test]
fn invalid_config_does_not_create_an_unusable_codec_epoch() {
    let video = video();
    for bad in [&[0x67][..], &[0xe8], &vec![0x68; 65536]] {
        assert!(H264Config::new(&video.sps, bad).is_none());
    }
    let mut sps = video.sps.clone();
    sps[0] = 0x68;
    assert!(H264Config::new(&sps, &video.pps).is_none());
    sps[0] = 0x67;
    sps.resize(65536, 0);
    assert!(H264Config::new(&sps, &video.pps).is_none());
    let mut config = AacConfig::from_audio_specific_config(&[0x11, 0x88]).expect("mono 48 kHz");
    config.sample_rate = 44100;
    assert!(init_segment_for_tracks(Some(&video), Some(&config), Duration::ZERO).is_none());
}
