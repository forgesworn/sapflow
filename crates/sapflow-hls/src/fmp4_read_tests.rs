//! Differential parity tests comparing `crate::fmp4_kit::read` against
//! `mp4_atom` across Sapflow-generated and FFmpeg-generated fMP4 streams.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use mp4_atom::{Codec, Decode, Ftyp, Mdat, Moof, Moov};

use crate::codec::{AacConfig, AudioConfig, H264Config, OpusConfig};
use crate::fmp4::{
    AUDIO_TRACK, Sample, TrackRun, VIDEO_TRACK, encode_native_recording_part,
    encode_native_recording_part_with_final_audio_duration, encode_part, init_segment,
    init_segment_for_audio_tracks, init_segment_for_file, init_segment_for_native_recording,
    init_segment_for_programme_recording, init_segment_for_tracks, rebase_part_for_file,
};
use crate::fmp4_kit::read::{
    ParsedFragment, ParsedInit, TrackCodec, parse_fragment, parse_fragment_prefix, parse_init,
    parse_init_prefix,
};
use crate::fmp4_kit::{Av1, Hevc, HevcSampleEntry, Presentation, VideoConfig};
use crate::recording_programme::{
    ObservedProgrammeSpan, ProgrammeGenerationEnd, ProgrammeWindowLedger, ProgrammeWindowStart,
    QueuedProgrammeFrames,
};
use crate::recording_timing::RecordingPresentation;

fn sample_h264() -> H264Config {
    H264Config {
        width: 1280,
        height: 720,
        sps: vec![0x67, 0x4d, 0x40, 0x1f, 0x9a, 0x64, 0x05, 0x01],
        pps: vec![0x68, 0xef, 0xbc, 0x80],
        fps: Some(30.0),
    }
}

fn sample_aac(rate: u32, channels: u8) -> AacConfig {
    let idx = match rate {
        48_000 => 3,
        44_100 => 4,
        _ => panic!("unexpected test sample rate {rate}"),
    };
    AacConfig {
        object_type: 2,
        sample_rate_index: idx,
        sample_rate: rate,
        channels,
    }
}

fn decode_mp4_atom_init(bytes: &[u8]) -> (Ftyp, Moov, usize) {
    let mut cur = bytes;
    let ftyp = Ftyp::decode(&mut cur).expect("mp4_atom ftyp");
    let moov = Moov::decode(&mut cur).expect("mp4_atom moov");
    let consumed = bytes.len() - cur.len();
    (ftyp, moov, consumed)
}

fn assert_init_parity(bytes: &[u8], expect_prefix_only: bool) -> (ParsedInit<'_>, usize) {
    let (parsed, rest) = if expect_prefix_only {
        parse_init_prefix(bytes).expect("kit parse_init_prefix")
    } else {
        let exact = parse_init(bytes).expect("kit parse_init");
        let (pref, rem) = parse_init_prefix(bytes).expect("kit parse_init_prefix");
        assert!(rem.is_empty());
        assert_eq!(exact, pref);
        (exact, rem)
    };
    let (ftyp, moov, consumed) = decode_mp4_atom_init(bytes);
    assert_eq!(consumed, bytes.len() - rest.len());

    assert_eq!(&parsed.ftyp.major_brand, ftyp.major_brand.as_ref());
    assert_eq!(parsed.ftyp.minor_version, ftyp.minor_version);
    assert_eq!(
        parsed.ftyp.compatible_brands.len(),
        ftyp.compatible_brands.len() * 4
    );
    for (chunk, brand) in parsed
        .ftyp
        .compatible_brands
        .chunks_exact(4)
        .zip(&ftyp.compatible_brands)
    {
        assert_eq!(chunk, brand.as_ref());
    }

    assert_eq!(parsed.timescale, moov.mvhd.timescale);
    assert_eq!(parsed.duration, moov.mvhd.duration);
    assert_eq!(
        parsed.mehd_duration,
        moov.mvex
            .as_ref()
            .and_then(|m| m.mehd.as_ref())
            .map(|m| m.fragment_duration)
    );

    if let Some(mvex) = &moov.mvex {
        let kit_defs: Vec<_> = parsed.defaults().copied().collect();
        assert_eq!(kit_defs.len(), mvex.trex.len());
        for (kd, td) in kit_defs.iter().zip(&mvex.trex) {
            assert_eq!(kd.track_id, td.track_id);
            assert_eq!(
                kd.default_sample_description_index,
                td.default_sample_description_index
            );
            assert_eq!(kd.default_sample_duration, td.default_sample_duration);
            assert_eq!(kd.default_sample_size, td.default_sample_size);
            assert_eq!(kd.default_sample_flags, td.default_sample_flags);
        }
    }

    assert_eq!(parsed.track_count(), moov.trak.len());
    for (kt, mt) in parsed.tracks().zip(&moov.trak) {
        assert_eq!(kt.track_id, mt.tkhd.track_id);
        assert_eq!(kt.duration, mt.tkhd.duration);
        assert_eq!(kt.timescale, mt.mdia.mdhd.timescale);
        assert_eq!(kt.media_duration, mt.mdia.mdhd.duration);
        assert_eq!(&kt.handler, mt.mdia.hdlr.handler.as_ref());
        assert_eq!(kt.width, mt.tkhd.width.integer());
        assert_eq!(kt.height, mt.tkhd.height.integer());

        let codec = mt.mdia.minf.stbl.stsd.codecs.first().expect("stsd codec");
        match (&kt.codec, codec) {
            (TrackCodec::Avc(k), Codec::Avc1(m)) => {
                assert_eq!(k.configuration_version, m.avcc.configuration_version);
                assert_eq!(k.profile_idc, m.avcc.avc_profile_indication);
                assert_eq!(k.profile_compatibility, m.avcc.profile_compatibility);
                assert_eq!(k.level_idc, m.avcc.avc_level_indication);
                assert_eq!(k.nal_length_size, m.avcc.length_size);
                assert_eq!(k.width, m.visual.width);
                assert_eq!(k.height, m.visual.height);
                assert_eq!(
                    k.sps,
                    m.avcc
                        .sequence_parameter_sets
                        .first()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                );
                assert_eq!(
                    k.pps,
                    m.avcc
                        .picture_parameter_sets
                        .first()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                );
            }
            (TrackCodec::Hevc(k), Codec::Hvc1(m)) => {
                assert_eq!(k.configuration_version, m.hvcc.configuration_version);
                assert_eq!(k.profile_idc, m.hvcc.general_profile_idc);
                assert_eq!(k.level_idc, m.hvcc.general_level_idc);
                assert_eq!(k.width, m.visual.width);
                assert_eq!(k.height, m.visual.height);
                assert!(!k.sps.is_empty() && !k.pps.is_empty());
            }
            (TrackCodec::Hevc(k), Codec::Hev1(m)) => {
                assert_eq!(k.configuration_version, m.hvcc.configuration_version);
                assert_eq!(k.profile_idc, m.hvcc.general_profile_idc);
                assert_eq!(k.level_idc, m.hvcc.general_level_idc);
                assert_eq!(k.width, m.visual.width);
                assert_eq!(k.height, m.visual.height);
                assert!(!k.sps.is_empty() && !k.pps.is_empty());
            }
            (TrackCodec::Av1(k), Codec::Av01(m)) => {
                assert_eq!(k.seq_profile, m.av1c.seq_profile);
                assert_eq!(k.seq_level_idx_0, m.av1c.seq_level_idx_0);
                assert_eq!(k.width, m.visual.width);
                assert_eq!(k.height, m.visual.height);
                assert_eq!(k.config_obus, m.av1c.config_obus.as_slice());
            }
            (TrackCodec::Aac(k), Codec::Mp4a(m)) => {
                assert_eq!(k.channels, m.audio.channel_count);
                assert_eq!(
                    k.sample_rate_entry,
                    u32::from(m.audio.sample_rate.integer())
                );
                let dec = &m.esds.es_desc.dec_config;
                assert_eq!(k.object_type_indication, dec.object_type_indication);
                assert_eq!(
                    k.audio_specific_config,
                    dec.dec_specific
                        .as_ref()
                        .map(|d| d.raw.as_slice())
                        .unwrap_or_default()
                );
            }
            (TrackCodec::Opus(k), Codec::Opus(m)) => {
                assert_eq!(k.channels, m.dops.output_channel_count);
                assert_eq!(k.pre_skip, m.dops.pre_skip);
                assert_eq!(k.input_sample_rate, m.dops.input_sample_rate);
                assert_eq!(k.output_gain, m.dops.output_gain);
                let expected_family = m.dops.channel_mapping.as_ref().map_or(0, |cm| cm.family);
                assert_eq!(k.channel_mapping_family, expected_family);
            }
            (other_kit, other_atom) => {
                panic!("codec mismatch: kit={other_kit:?} atom={other_atom:?}");
            }
        }
        assert_eq!(parsed.track(kt.track_id), Some(kt));
    }

    (parsed, consumed)
}

fn next_box_header(buf: &[u8]) -> Option<([u8; 4], usize)> {
    let size32 = u32::from_be_bytes(buf.get(0..4)?.try_into().ok()?);
    let kind: [u8; 4] = buf.get(4..8)?.try_into().ok()?;
    let size = match size32 {
        0 => buf.len(),
        1 => usize::try_from(u64::from_be_bytes(buf.get(8..16)?.try_into().ok()?)).ok()?,
        n => n as usize,
    };
    Some((kind, size))
}

fn decode_mp4_atom_fragment_prefix(bytes: &[u8]) -> (Moof, Mdat, usize, usize) {
    let mut cur = bytes;
    let mut skipped_before_moof = 0usize;
    loop {
        let (kind, size) = next_box_header(cur).expect("header before moof");
        if matches!(
            &kind,
            b"styp" | b"sidx" | b"free" | b"skip" | b"prft" | b"emsg"
        ) {
            cur = &cur[size..];
            skipped_before_moof += size;
            continue;
        }
        assert_eq!(&kind, b"moof", "expected moof box, found {kind:?}");
        break;
    }
    let moof_start = cur;
    let moof = Moof::decode(&mut cur).expect("mp4_atom moof");
    let moof_len = moof_start.len() - cur.len();

    let mut trailing_before_mdat = 0usize;
    loop {
        let (kind, size) = next_box_header(cur).expect("header before mdat");
        if matches!(&kind, b"free" | b"skip") {
            cur = &cur[size..];
            trailing_before_mdat += size;
            continue;
        }
        assert_eq!(&kind, b"mdat", "expected mdat box, found {kind:?}");
        break;
    }
    let mdat_header_len = if u32::from_be_bytes(cur[0..4].try_into().expect("4-byte box size")) == 1
    {
        16
    } else {
        8
    };
    let mdat_offset = moof_len + trailing_before_mdat + mdat_header_len;
    let mdat = Mdat::decode(&mut cur).expect("mp4_atom mdat");
    let consumed = bytes.len() - cur.len();
    assert_eq!(
        consumed - skipped_before_moof,
        moof_len + trailing_before_mdat + mdat_header_len + mdat.data.len()
    );
    (moof, mdat, mdat_offset, consumed)
}

fn assert_fragment_parity<'a>(
    bytes: &'a [u8],
    init: &ParsedInit<'_>,
    expect_exact: bool,
) -> (ParsedFragment<'a>, usize) {
    let (frag, rest) = if expect_exact {
        let exact = parse_fragment(bytes).expect("kit parse_fragment");
        let (pref, rem) = parse_fragment_prefix(bytes).expect("kit parse_fragment_prefix");
        assert!(rem.is_empty());
        assert_eq!(exact, pref);
        (exact, rem)
    } else {
        parse_fragment_prefix(bytes).expect("kit parse_fragment_prefix")
    };
    let (moof, mdat, mdat_offset, consumed) = decode_mp4_atom_fragment_prefix(bytes);
    assert_eq!(consumed, bytes.len() - rest.len());
    assert_eq!(frag.sequence_number, moof.mfhd.sequence_number);
    assert_eq!(frag.mdat_offset, mdat_offset);
    assert_eq!(frag.mdat, mdat.data.as_slice());
    assert_eq!(frag.track_count(), moof.traf.len());

    for (ktraf, mtraf) in frag.tracks().zip(&moof.traf) {
        assert_eq!(ktraf.tfhd.track_id, mtraf.tfhd.track_id);
        assert_eq!(ktraf.tfhd.base_data_offset, mtraf.tfhd.base_data_offset);
        assert_eq!(
            ktraf.tfhd.default_sample_description_index,
            mtraf.tfhd.sample_description_index
        );
        assert_eq!(
            ktraf.tfhd.default_sample_duration,
            mtraf.tfhd.default_sample_duration
        );
        assert_eq!(
            ktraf.tfhd.default_sample_size,
            mtraf.tfhd.default_sample_size
        );
        assert_eq!(
            ktraf.tfhd.default_sample_flags,
            mtraf.tfhd.default_sample_flags
        );
        assert_eq!(
            ktraf.base_media_decode_time,
            mtraf.tfdt.as_ref().map(|t| t.base_media_decode_time)
        );
        assert_eq!(ktraf.trun_count(), mtraf.trun.len());

        let fallback_size = init
            .track_defaults(ktraf.tfhd.track_id)
            .map(|d| d.default_sample_size);

        for (ktrun, mtrun) in ktraf.truns().zip(&mtraf.trun) {
            assert_eq!(ktrun.sample_count as usize, mtrun.samples.len());
            assert_eq!(ktrun.data_offset, mtrun.data_offset);

            let slices = frag
                .sample_slices(ktraf, ktrun, fallback_size)
                .expect("sample_slices");
            let collected: Vec<_> = slices.collect();
            assert_eq!(collected.len(), mtrun.samples.len());

            let default_size = ktraf.tfhd.default_sample_size.or(fallback_size);
            let mut offset = usize::try_from(mtrun.data_offset.unwrap_or(mdat_offset as i32))
                .expect("non-negative data_offset")
                - mdat_offset;

            for (index, ((ksamp, kbytes), msamp)) in
                collected.iter().zip(&mtrun.samples).enumerate()
            {
                assert_eq!(ksamp.duration, msamp.duration);
                assert_eq!(ksamp.size, msamp.size);
                let expected_flags = if index == 0 {
                    ktrun.first_sample_flags.or(ksamp.flags)
                } else {
                    ksamp.flags
                };
                assert_eq!(expected_flags, msamp.flags);
                assert_eq!(ksamp.cts, msamp.cts);
                let sz = msamp.size.or(default_size).expect("sample size") as usize;
                assert_eq!(*kbytes, &mdat.data[offset..offset + sz]);
                offset += sz;
            }
        }
    }

    (frag, consumed)
}

#[test]
fn parity_across_all_sapflow_init_modes() {
    let video = sample_h264();
    let aac_stereo = sample_aac(48_000, 2);
    let aac_mono = sample_aac(48_000, 1);
    let opus_mono = OpusConfig::new(1).expect("mono opus");
    let opus_stereo = OpusConfig::new(2).expect("stereo opus");

    let presentation = RecordingPresentation {
        audio_start: 1024,
        audio_frames: 1024 * 250,
        leading_frames: 2112,
        trailing_frames: 307,
        video_start: Some(90_000),
        video_end: Some(90_000 * 6),
    };
    let mut ledger = ProgrammeWindowLedger::default();
    ledger
        .begin(
            ProgrammeWindowStart {
                generation: 7,
                coded_origin: 48_000,
                preparation_frames: 8192,
                measured_displacement: 2048,
                discard_prefix_frames: 8192,
                movie_delay_ticks: 0,
            },
            0,
        )
        .expect("begin");
    let prog = ledger
        .complete(
            ProgrammeGenerationEnd {
                generation: 7,
                queued: QueuedProgrammeFrames {
                    preparation: 8192,
                    programme_raw: 1517,
                    programme_zero: 1248,
                    block_padding: 307,
                    codec_drain: 4096,
                },
                coded_frames: 15_360,
            },
            ObservedProgrammeSpan {
                first_dts: 56_192,
                end_dts: 61_312,
                access_units: 5,
            },
        )
        .expect("complete")
        .presentation();

    let cases = [
        init_segment(&video, Some(&aac_stereo)),
        init_segment(&video, None),
        init_segment_for_file(&video, Some(&aac_stereo), Duration::from_secs(90)),
        init_segment_for_tracks(None, Some(&aac_mono), Duration::from_millis(12_345))
            .expect("audio-only init"),
        init_segment_for_audio_tracks(
            Some(&video),
            Some(&AudioConfig::Opus(opus_mono)),
            Duration::ZERO,
        )
        .expect("h264+opus mono"),
        init_segment_for_audio_tracks(
            None,
            Some(&AudioConfig::Opus(opus_stereo)),
            Duration::from_secs(10),
        )
        .expect("opus stereo"),
        init_segment_for_native_recording(Some(&video), &aac_mono, &presentation)
            .expect("native recording"),
        init_segment_for_programme_recording(&aac_mono, &prog).expect("programme recording"),
    ];

    for init in &cases {
        assert_init_parity(init, false);
    }
}

#[test]
fn parity_across_sapflow_fragments_and_rebased_stream() {
    let video = sample_h264();
    let aac = sample_aac(48_000, 1);
    let init_bytes = init_segment(&video, Some(&aac));
    let (parsed_init, _) = assert_init_parity(&init_bytes, false);

    let v_samples = [
        Sample {
            duration: 3000,
            cts: 3000,
            sync: true,
            data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
        },
        Sample {
            duration: 3000,
            cts: -1500,
            sync: false,
            data: Bytes::from_static(&[0, 0, 0, 2, 0x41, 7]),
        },
    ];
    let a_samples = [
        Sample {
            duration: 1024,
            cts: 0,
            sync: true,
            data: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
        },
        Sample {
            duration: 1024,
            cts: 0,
            sync: true,
            data: Bytes::from_static(&[0xca, 0xfe]),
        },
    ];

    let part_av = encode_part(
        1,
        &[
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 90_000,
                samples: &v_samples,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 48_000,
                samples: &a_samples,
            },
        ],
    );
    let part_audio_only = encode_part(
        2,
        &[TrackRun {
            track_id: AUDIO_TRACK,
            base_time: 50_048,
            samples: &a_samples,
        }],
    );
    let part_roll = encode_native_recording_part(
        3,
        &[
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 96_000,
                samples: &v_samples,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 52_096,
                samples: &a_samples,
            },
        ],
    );
    let part_final = encode_native_recording_part_with_final_audio_duration(
        4,
        &[TrackRun {
            track_id: AUDIO_TRACK,
            base_time: 54_144,
            samples: &a_samples,
        }],
        512,
    );
    let part_empty = encode_part(5, &[]);

    for part in [
        &part_av,
        &part_audio_only,
        &part_roll,
        &part_final,
        &part_empty,
    ] {
        assert_fragment_parity(part, &parsed_init, true);
    }

    let part_av_2 = encode_part(
        6,
        &[
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 96_000,
                samples: &v_samples,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 50_048,
                samples: &a_samples,
            },
        ],
    );

    // Concatenated rebased recording file walk.
    let mut origin = None;
    let rebased_1 = rebase_part_for_file(&part_av, Some(48_000), &mut origin).expect("rebase 1");
    let rebased_2 = rebase_part_for_file(&part_av_2, Some(48_000), &mut origin).expect("rebase 2");
    let mut stream = Vec::new();
    stream.extend_from_slice(&init_bytes);
    stream.extend_from_slice(&rebased_1);
    stream.extend_from_slice(&rebased_2);

    let (init_parsed, init_len) = assert_init_parity(&stream, true);
    let mut rest = &stream[init_len..];
    let mut count = 0usize;
    while !rest.is_empty() {
        let (_, used) = assert_fragment_parity(rest, &init_parsed, false);
        rest = &rest[used..];
        count += 1;
    }
    assert_eq!(count, 2);
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn next_temp_dir(label: &str) -> TempDirGuard {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sapflow-fmp4-diff-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    TempDirGuard(dir)
}

fn find_ffmpeg() -> Option<String> {
    if Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        return Some("ffmpeg".to_owned());
    }
    if std::env::var_os("SAPFLOW_REQUIRE_FFMPEG").is_some() {
        panic!("SAPFLOW_REQUIRE_FFMPEG is set, but `ffmpeg` was not found on PATH");
    }
    None
}

fn verify_ffmpeg_stream(ffmpeg: &str, audio_codec: &str, expect_codec: &str) {
    let dir = next_temp_dir(audio_codec);
    let out_path = dir.0.join(format!("generated-{audio_codec}.mp4"));
    let status = Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=30:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "30",
            "-keyint_min",
            "30",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            audio_codec,
            "-b:a",
            "64k",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
        ])
        .arg(&out_path)
        .output()
        .expect("run ffmpeg");
    assert!(
        status.status.success(),
        "ffmpeg generation failed for {audio_codec}: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    let data = fs::read(&out_path).expect("read generated mp4");
    let (init, init_used) = assert_init_parity(&data, true);
    assert_eq!(init.track_count(), 2);

    let audio_track = init
        .tracks()
        .find(|t| &t.handler == b"soun")
        .expect("audio track");
    match (expect_codec, audio_track.codec) {
        ("aac", TrackCodec::Aac(cfg)) => assert!(!cfg.audio_specific_config.is_empty()),
        ("opus", TrackCodec::Opus(cfg)) => assert_eq!(cfg.channels, 1),
        (expected, actual) => {
            panic!("unexpected FFmpeg audio codec {actual:?} (wanted {expected})")
        }
    }

    let mut rest = &data[init_used..];
    let mut fragments = 0usize;
    while !rest.is_empty() {
        if let Some((kind, _)) = next_box_header(rest)
            && &kind == b"mfra"
        {
            break;
        }
        let (_frag, used) = assert_fragment_parity(rest, &init, false);
        rest = &rest[used..];
        fragments += 1;
    }
    assert!(
        fragments >= 2,
        "expected >= 2 fragments in FFmpeg {audio_codec} output, got {fragments}"
    );
}

#[test]
fn parity_against_ffmpeg_generated_fmp4_aac_and_opus() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    verify_ffmpeg_stream(&ffmpeg, "aac", "aac");
    verify_ffmpeg_stream(&ffmpeg, "libopus", "opus");
}

#[test]
fn replays_committed_fmp4_kit_fuzz_seeds() {
    use crate::fmp4_kit::read::{MAX_TRACKS, MAX_TRAFS, MAX_TRUNS_PER_TRAF};

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let init_dir = manifest.join("../../fuzz/seeds/fmp4_kit_init");
    let frag_dir = manifest.join("../../fuzz/seeds/fmp4_kit_fragment");

    let mut init_count = 0usize;
    for entry in fs::read_dir(&init_dir).expect("read fmp4_kit_init seeds") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let bytes = fs::read(entry.path()).expect("read init seed");
        if name.starts_with("valid-") {
            let init = parse_init(&bytes).unwrap_or_else(|e| panic!("seed {name} failed: {e}"));
            assert!(init.track_count() <= MAX_TRACKS);
            let (pref, rem) = parse_init_prefix(&bytes).expect("prefix");
            assert_eq!(pref, init);
            assert!(rem.is_empty());
        } else {
            if let Ok((init, rem)) = parse_init_prefix(&bytes) {
                assert!(rem.len() <= bytes.len());
                let used = bytes.len() - rem.len();
                assert_eq!(parse_init(&bytes[..used]).expect("reparse init"), init);
            }
            let _ = parse_init(&bytes);
        }
        init_count += 1;
    }
    assert!(
        init_count >= 10,
        "expected >= 10 init seeds, got {init_count}"
    );

    let init_reg_dir = manifest.join("../../fuzz/regressions/fmp4_kit_init");
    let mut reg_count = 0usize;
    for entry in fs::read_dir(&init_reg_dir).expect("read fmp4_kit_init regressions") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let bytes = fs::read(entry.path()).expect("read init regression");
        assert!(
            parse_init(&bytes).is_err(),
            "regression {name} must be rejected"
        );
        if name == "dops-zero-channels" {
            assert_eq!(
                parse_init(&bytes),
                Err(crate::fmp4_kit::Error::InvalidFormat)
            );
        }
        reg_count += 1;
    }
    assert!(reg_count >= 1, "expected >= 1 init regression input");

    let mut frag_count = 0usize;
    for entry in fs::read_dir(&frag_dir).expect("read fmp4_kit_fragment seeds") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let bytes = fs::read(entry.path()).expect("read fragment seed");
        if name.starts_with("valid-") {
            let (frag, rem) =
                parse_fragment_prefix(&bytes).unwrap_or_else(|e| panic!("seed {name} failed: {e}"));
            assert!(rem.is_empty(), "fragment seed {name} had trailing bytes");
            assert!(frag.track_count() <= MAX_TRAFS);
            for traf in frag.tracks() {
                assert!(traf.trun_count() <= MAX_TRUNS_PER_TRAF);
                for trun in traf.truns() {
                    let slices = frag
                        .sample_slices(traf, trun, None)
                        .expect("valid fragment seed sample_slices");
                    assert_eq!(slices.count(), trun.sample_count as usize);
                }
            }
        } else {
            if let Ok((frag, rem)) = parse_fragment_prefix(&bytes) {
                assert!(rem.len() <= bytes.len());
                for traf in frag.tracks() {
                    for trun in traf.truns() {
                        if let Ok(iter) = frag.sample_slices(traf, trun, None) {
                            assert_eq!(iter.count(), trun.sample_count as usize);
                        }
                    }
                }
            }
            let _ = parse_fragment(&bytes);
        }
        frag_count += 1;
    }
    assert!(
        frag_count >= 10,
        "expected >= 10 fragment seeds, got {frag_count}"
    );
}

#[test]
#[ignore]
fn write_fmp4_read_fuzz_seeds() {
    use crate::fmp4_kit::read::MAX_BOX_DEPTH;

    fn ffmpeg_first_init_and_fragment(audio_codec: &str) -> (Vec<u8>, Vec<u8>) {
        let dir = next_temp_dir(audio_codec);
        let out_path = dir.0.join(format!("seed-{audio_codec}.mp4"));
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "15",
                "-keyint_min",
                "15",
                "-sc_threshold",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                audio_codec,
                "-b:a",
                "48k",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
            ])
            .arg(&out_path)
            .output()
            .expect("ffmpeg");
        assert!(status.status.success());
        let data = fs::read(&out_path).expect("read seed mp4");
        let (_, init_rem) = parse_init_prefix(&data).expect("init prefix");
        let init_len = data.len() - init_rem.len();
        let (_, frag_rem) = parse_fragment_prefix(init_rem).expect("frag prefix");
        let frag_len = init_rem.len() - frag_rem.len();
        (data[..init_len].to_vec(), init_rem[..frag_len].to_vec())
    }

    fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let init_dir = manifest.join("../../fuzz/seeds/fmp4_kit_init");
    let frag_dir = manifest.join("../../fuzz/seeds/fmp4_kit_fragment");
    fs::create_dir_all(&init_dir).expect("mkdir init seeds");
    fs::create_dir_all(&frag_dir).expect("mkdir frag seeds");

    let video = sample_h264();
    let aac_stereo = sample_aac(48_000, 2);
    let aac_mono = sample_aac(48_000, 1);
    let opus = OpusConfig::new(2).expect("stereo opus");
    let presentation = RecordingPresentation {
        audio_start: 1024,
        audio_frames: 1024 * 250,
        leading_frames: 2112,
        trailing_frames: 307,
        video_start: Some(90_000),
        video_end: Some(90_000 * 6),
    };

    let init_h264_aac = init_segment(&video, Some(&aac_stereo)).to_vec();
    let init_h264_opus = init_segment_for_audio_tracks(
        Some(&video),
        Some(&AudioConfig::Opus(opus)),
        Duration::from_secs(10),
    )
    .expect("h264+opus")
    .to_vec();
    let init_audio_only = init_segment_for_tracks(None, Some(&aac_mono), Duration::from_secs(5))
        .expect("audio only")
        .to_vec();
    let init_edited = init_segment_for_native_recording(Some(&video), &aac_mono, &presentation)
        .expect("edited")
        .to_vec();
    let (ff_aac_init, ff_aac_frag) = ffmpeg_first_init_and_fragment("aac");
    let (ff_opus_init, ff_opus_frag) = ffmpeg_first_init_and_fragment("libopus");

    let mut init_free_skip = make_box(b"free", b"pad");
    init_free_skip.extend_from_slice(&init_h264_aac);
    let init_truncated = init_h264_aac[..init_h264_aac.len() / 2].to_vec();
    let mut init_deep_nesting = b"leaf".to_vec();
    for _ in 0..=MAX_BOX_DEPTH {
        init_deep_nesting = make_box(b"moov", &init_deep_nesting);
    }
    let mut init_oversized = (u32::MAX).to_be_bytes().to_vec();
    init_oversized.extend_from_slice(b"ftypiso5");

    for (name, data) in [
        ("valid-sapflow-h264-aac", init_h264_aac),
        ("valid-sapflow-h264-opus", init_h264_opus),
        ("valid-sapflow-audio-only", init_audio_only),
        ("valid-sapflow-edited", init_edited),
        ("valid-ffmpeg-h264-aac", ff_aac_init),
        ("valid-ffmpeg-h264-opus", ff_opus_init),
        ("edge-free-skip-prefix", init_free_skip),
        ("edge-truncated", init_truncated),
        ("edge-deep-nesting", init_deep_nesting),
        ("edge-oversized-box", init_oversized),
    ] {
        fs::write(init_dir.join(name), data).expect("write init seed");
    }

    let v_samples = [
        Sample {
            duration: 3000,
            cts: 1500,
            sync: true,
            data: Bytes::from_static(&[0, 0, 0, 4, 0x65, 1, 2, 3]),
        },
        Sample {
            duration: 3000,
            cts: -1500,
            sync: false,
            data: Bytes::from_static(&[0, 0, 0, 2, 0x41, 7]),
        },
    ];
    let a_samples = [Sample {
        duration: 1024,
        cts: 0,
        sync: true,
        data: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
    }];
    let frag_mixed = encode_part(
        1,
        &[
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 90_000,
                samples: &v_samples[..1],
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 48_000,
                samples: &a_samples,
            },
        ],
    )
    .to_vec();
    let frag_audio_only = encode_part(
        2,
        &[TrackRun {
            track_id: AUDIO_TRACK,
            base_time: 49_024,
            samples: &a_samples,
        }],
    )
    .to_vec();
    let frag_signed_cts = encode_part(
        3,
        &[TrackRun {
            track_id: VIDEO_TRACK,
            base_time: 93_000,
            samples: &v_samples,
        }],
    )
    .to_vec();
    let frag_native_roll = encode_native_recording_part_with_final_audio_duration(
        4,
        &[TrackRun {
            track_id: AUDIO_TRACK,
            base_time: 50_048,
            samples: &a_samples,
        }],
        512,
    )
    .to_vec();

    let mut frag_styp_prefix = make_box(b"styp", b"msdh\0\0\0\0msdhmsix");
    frag_styp_prefix.extend_from_slice(&make_box(b"sidx", &[0u8; 24]));
    frag_styp_prefix.extend_from_slice(&frag_mixed);

    let mut frag_bad_offset = frag_mixed.clone();
    // Corrupt data_offset inside moof/traf/trun near middle if possible
    if let Some(byte) = frag_bad_offset.get_mut(70) {
        *byte ^= 0x80;
    }
    let frag_truncated_mdat = frag_mixed[..frag_mixed.len() - 2].to_vec();

    // size=1 64-bit box header mdat seed
    let moof_end = parse_fragment(&frag_audio_only)
        .expect("audio frag")
        .moof_len;
    let payload = b"\xaa\xbb\xcc\xdd";
    let mut frag_size1 = frag_audio_only[..moof_end].to_vec();
    // Note: keep original moof data_offset or adjust by +8 if needed; parser handles size=1 header offset
    frag_size1.extend_from_slice(&1u32.to_be_bytes());
    frag_size1.extend_from_slice(b"mdat");
    frag_size1.extend_from_slice(&((16 + payload.len()) as u64).to_be_bytes());
    frag_size1.extend_from_slice(payload);

    for (name, data) in [
        ("valid-sapflow-mixed", frag_mixed),
        ("valid-sapflow-audio-only", frag_audio_only),
        ("valid-sapflow-signed-cts", frag_signed_cts),
        ("valid-sapflow-native-roll", frag_native_roll),
        ("valid-ffmpeg-h264-aac", ff_aac_frag),
        ("valid-ffmpeg-h264-opus", ff_opus_frag),
        ("edge-styp-sidx-prefix", frag_styp_prefix),
        ("edge-bad-offset", frag_bad_offset),
        ("edge-truncated-mdat", frag_truncated_mdat),
        ("edge-size1-box", frag_size1),
    ] {
        fs::write(frag_dir.join(name), data).expect("write fragment seed");
    }
}

#[test]
fn ffmpeg_hevc_and_av1_fmp4_parity_and_framemd5_decode() {
    let Some(ffmpeg) = find_ffmpeg() else {
        return;
    };
    for (codec_name, extra_args) in [
        (
            "hvc1",
            vec![
                "-c:v",
                "libx265",
                "-tag:v",
                "hvc1",
                "-x265-params",
                "log-level=none:repeat-headers=1",
            ],
        ),
        (
            "hev1",
            vec![
                "-c:v",
                "libx265",
                "-tag:v",
                "hev1",
                "-x265-params",
                "log-level=none:repeat-headers=1",
            ],
        ),
        ("av01", vec!["-c:v", "libsvtav1", "-preset", "12"]),
    ] {
        let mut cmd = Command::new(&ffmpeg);
        cmd.args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=25:d=0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=0.4",
        ]);
        cmd.args(&extra_args);
        cmd.args([
            "-video_track_timescale",
            "90000",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ]);
        let out = cmd.output().expect("ffmpeg hevc/av1 mp4");
        assert!(
            out.status.success(),
            "{codec_name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let data = &out.stdout;

        let (init, rest) = parse_init_prefix(data).expect("kit parse_init_prefix");
        let vt = init.track(1).expect("video track");
        let (rebuilt_init, first_frag) = match (&vt.codec, codec_name) {
            (TrackCodec::Hevc(h), "hvc1" | "hev1") => {
                assert_eq!(&h.sample_entry, codec_name.as_bytes());
                assert_eq!((h.width, h.height), (160, 120));
                let entry = if codec_name == "hvc1" {
                    HevcSampleEntry::Hvc1
                } else {
                    HevcSampleEntry::Hev1
                };
                let init_built = crate::fmp4_kit::Init::with_tracks(
                    Some(VideoConfig::Hevc(Hevc {
                        width: h.width,
                        height: h.height,
                        sample_entry: entry,
                        hvcc: h.raw,
                    })),
                    None,
                    Presentation::Live,
                )
                .expect("hevc init")
                .to_vec()
                .expect("hevc init vec");
                assert!(matches!(
                    parse_init(&init_built)
                        .expect("parse built hevc init")
                        .track(1)
                        .expect("track 1")
                        .codec,
                    TrackCodec::Hevc(_)
                ));
                let (frag, _) = parse_fragment_prefix(rest).expect("frag prefix");
                (init_built, frag)
            }
            (TrackCodec::Av1(a), "av01") => {
                assert_eq!((a.width, a.height), (160, 120));
                let init_built = crate::fmp4_kit::Init::with_tracks(
                    Some(VideoConfig::Av1(Av1 {
                        width: a.width,
                        height: a.height,
                        av1c: a.raw,
                    })),
                    None,
                    Presentation::Live,
                )
                .expect("av1 init")
                .to_vec()
                .expect("av1 init vec");
                assert!(matches!(
                    parse_init(&init_built)
                        .expect("parse built av1 init")
                        .track(1)
                        .expect("track 1")
                        .codec,
                    TrackCodec::Av1(_)
                ));
                let (frag, _) = parse_fragment_prefix(rest).expect("frag prefix");
                (init_built, frag)
            }
            (other, want) => panic!("codec mismatch {want}: {other:?}"),
        };

        // Re-mux first video fragment samples through fmp4_kit::Fragment and verify independent FFmpeg decode!
        let v_traf = first_frag.track(1).expect("v traf");
        let v_trun = v_traf.truns().next().expect("v trun");
        let fb = init.track_defaults(1).map(|d| d.default_sample_size);
        let slices: Vec<_> = first_frag
            .sample_slices(v_traf, v_trun, fb)
            .expect("sample_slices")
            .collect();
        let samples: Vec<_> = slices
            .iter()
            .enumerate()
            .map(|(i, (s, bytes))| crate::fmp4_kit::Sample {
                duration: s
                    .duration
                    .or(v_traf.tfhd.default_sample_duration)
                    .unwrap_or(3600),
                cts: s.cts.unwrap_or(0) as i32,
                sync: i == 0,
                data: bytes,
            })
            .collect();
        let frag_bytes = crate::fmp4_kit::Fragment::new(
            1,
            &[crate::fmp4_kit::TrackRun {
                track: crate::fmp4_kit::Track::Video,
                base_time: 0,
                samples: &samples,
            }],
            crate::fmp4_kit::AudioMode::Standard,
        )
        .expect("rebuilt fragment")
        .to_vec()
        .expect("rebuilt fragment vec");
        let mut combined = rebuilt_init;
        combined.extend_from_slice(&frag_bytes);

        let dir = std::env::temp_dir().join(format!(
            "sf-fmp4-m4-{}-{}.mp4",
            codec_name,
            std::process::id()
        ));
        fs::write(&dir, &combined).expect("write temp mp4");
        let check = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-i",
                dir.to_str().expect("temp path utf8"),
                "-f",
                "framemd5",
                "-",
            ])
            .output()
            .expect("ffmpeg framemd5");
        let _ = fs::remove_file(&dir);
        assert!(
            check.status.success(),
            "framemd5 failed for {codec_name}: {}",
            String::from_utf8_lossy(&check.stderr)
        );
        let decoded_lines = String::from_utf8_lossy(&check.stdout)
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .count();
        assert_eq!(
            decoded_lines,
            samples.len(),
            "{codec_name} decoded frame count"
        );
    }
}
