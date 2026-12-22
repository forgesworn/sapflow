//! Milestone 5 tests covering Enhanced RTMP (`hvc1`, `av01`, `Opus`, `avc1`,
//! `mp4a`), MPEG-TS HEVC/AV1/Opus ingest, RFC 6381 playlists, LL-HLS rules,
//! mid-stream epoch reconfiguration and FFmpeg decode parity.

use std::process::Command;
use std::time::{Duration, SystemTime};

use bytes::Bytes;

use crate::bitstream_kit::av1;
use crate::bitstream_kit::hevc;
use crate::codec::{Av1Config, HevcConfig};
use crate::mpegts_kit::{
    ContinuityCounter, PacketHeader, PatEntry, Pcr, PesHeader, Pid, PmtStream, StreamId,
    StreamType, TS_PACKET_SIZE, Timestamp, write_pat, write_pcr, write_pes_continuation,
    write_pes_start, write_pmt,
};
use crate::playlist::{self, RuleCheck};
use crate::{FlvIngest, IngestError, MuxerConfig, PartLookup, TrackSet, TsIngest};

const NOW: SystemTime = SystemTime::UNIX_EPOCH;

fn collect_fmp4(muxer: &crate::Muxer) -> Vec<u8> {
    let mut out = muxer.init().to_vec();
    for id in muxer.epoch_first_part_id()..muxer.next_part_id() {
        if let PartLookup::Found(p) = muxer.part(id) {
            out.extend_from_slice(&p.data);
        }
    }
    out
}

fn check_playlists(muxer: &crate::Muxer, expected_video: &str, expected_audio: &str) {
    assert!(muxer.has_content(), "muxer must have sealed content");
    let mv = playlist::multivariant(muxer);
    assert!(
        mv.contains(expected_video),
        "multivariant missing {expected_video}: {mv}"
    );
    assert!(
        mv.contains(expected_audio),
        "multivariant missing {expected_audio}: {mv}"
    );
    let media = playlist::media(muxer, "s");
    let check = RuleCheck::default().check_with_byte_cap(&media, muxer.window_byte_capped());
    assert!(check.is_ok(), "RuleCheck failed: {check:?}\n{media}");
}

fn find_enhanced_rtmp_ffmpeg() -> Option<String> {
    let out = Command::new("ffmpeg").arg("-version").output().ok();
    let ver = out
        .as_ref()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let major = ver
        .lines()
        .next()
        .and_then(|line| line.split("ffmpeg version ").nth(1))
        .and_then(|rest| rest.split('.').next())
        .and_then(|m| m.trim_start_matches('n').parse::<u32>().ok())
        .unwrap_or(0);
    // Enhanced RTMP (hvc1/av01/Opus in FLV) requires FFmpeg 7+.
    if major >= 7 {
        return Some("ffmpeg".to_owned());
    }
    if std::env::var_os("SAPFLOW_REQUIRE_FFMPEG").is_some() {
        panic!("SAPFLOW_REQUIRE_FFMPEG is set, but FFmpeg >= 7 is required (got: {ver})");
    }
    None
}

fn decode_framemd5(ffmpeg: &str, mp4: &[u8]) -> usize {
    let mut child = Command::new(ffmpeg)
        .args([
            "-nostdin", "-v", "error", "-xerror", "-i", "pipe:0", "-f", "framemd5", "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("ffmpeg installed");
    use std::io::Write;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(mp4)
        .expect("write mp4");
    let out = child.wait_with_output().expect("wait ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg framemd5 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let frames = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .count();
    assert!(frames > 10, "expected decoded frames, got {frames}");
    frames
}

fn generate_ffmpeg(ffmpeg: &str, args: &[&str]) -> Vec<u8> {
    let out = Command::new(ffmpeg)
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .args(args)
        .output()
        .expect("ffmpeg available");
    assert!(
        out.status.success(),
        "ffmpeg fixture gen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn parse_flv_tags(bytes: &[u8]) -> Vec<(u8, u32, Vec<u8>)> {
    assert!(bytes.len() >= 13 && &bytes[..3] == b"FLV");
    let header_len = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
    let mut pos = header_len + 4;
    let mut tags = Vec::new();
    while pos + 11 <= bytes.len() {
        let kind = bytes[pos] & 0x1f;
        let size = ((bytes[pos + 1] as usize) << 16)
            | ((bytes[pos + 2] as usize) << 8)
            | (bytes[pos + 3] as usize);
        let ts_low = ((bytes[pos + 4] as u32) << 16)
            | ((bytes[pos + 5] as u32) << 8)
            | (bytes[pos + 6] as u32);
        let ms = ((bytes[pos + 7] as u32) << 24) | ts_low;
        pos += 11;
        assert!(pos + size + 4 <= bytes.len());
        if kind == 8 || kind == 9 {
            tags.push((kind, ms, bytes[pos..pos + size].to_vec()));
        }
        pos += size + 4;
    }
    tags
}

#[test]
fn ffmpeg_hevc_aac_ts_and_enhanced_rtmp_ingest_decode_cleanly() {
    let Some(ffmpeg_bin) = find_enhanced_rtmp_ffmpeg() else {
        return;
    };
    let ts = generate_ffmpeg(
        &ffmpeg_bin,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=2",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "keyint=30:min-keyint=30:scenecut=0:bframes=0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "128k",
            "-f",
            "mpegts",
            "pipe:1",
        ],
    );

    let mut ts_ing = TsIngest::new(MuxerConfig::default());
    for (i, chunk) in ts.chunks(7 * TS_PACKET_SIZE).enumerate() {
        ts_ing
            .push(chunk, NOW + Duration::from_millis(i as u64 * 2))
            .expect("HEVC+AAC TS push");
    }
    ts_ing
        .finish_after_clean_close(NOW + Duration::from_secs(2))
        .expect("HEVC+AAC TS finish");
    let ts_mux = ts_ing.muxer().expect("HEVC+AAC TS muxer started");
    check_playlists(ts_mux, "hvc1.", "mp4a.40.2");
    assert!(decode_framemd5(&ffmpeg_bin, &collect_fmp4(ts_mux)) >= 100);

    let flv = generate_ffmpeg(
        &ffmpeg_bin,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=2",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "keyint=30:min-keyint=30:scenecut=0:bframes=0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "128k",
            "-f",
            "flv",
            "pipe:1",
        ],
    );
    let mut flv_ing = FlvIngest::new(MuxerConfig::default());
    for (kind, ms, body) in parse_flv_tags(&flv) {
        let now = NOW + Duration::from_millis(u64::from(ms));
        if kind == 9 {
            flv_ing.video_owned(ms, body, now).expect("HEVC FLV video");
        } else {
            flv_ing.audio_at(ms, &body, now).expect("HEVC FLV audio");
        }
    }
    let _ = flv_ing.finish(NOW + Duration::from_secs(2));
    let flv_mux = flv_ing.muxer().expect("HEVC+AAC FLV muxer started");
    check_playlists(flv_mux, "hvc1.", "mp4a.40.2");
    assert!(decode_framemd5(&ffmpeg_bin, &collect_fmp4(flv_mux)) >= 100);
}

#[test]
fn ffmpeg_av1_opus_enhanced_rtmp_and_h264_opus_ts_decode_cleanly() {
    let Some(ffmpeg_bin) = find_enhanced_rtmp_ffmpeg() else {
        return;
    };
    let av1_flv = generate_ffmpeg(
        &ffmpeg_bin,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=2",
            "-c:v",
            "libsvtav1",
            "-preset",
            "12",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-b:a",
            "96k",
            "-frame_duration",
            "20",
            "-f",
            "flv",
            "pipe:1",
        ],
    );

    let mut flv_ing = FlvIngest::new(MuxerConfig::default());
    for (kind, ms, body) in parse_flv_tags(&av1_flv) {
        let now = NOW + Duration::from_millis(u64::from(ms));
        if kind == 9 {
            flv_ing.video_owned(ms, body, now).expect("AV1 FLV video");
        } else {
            flv_ing.audio_at(ms, &body, now).expect("Opus FLV audio");
        }
    }
    let _ = flv_ing.finish(NOW + Duration::from_secs(2));
    let flv_mux = flv_ing.muxer().expect("AV1+Opus FLV muxer started");
    check_playlists(flv_mux, "av01.", "Opus");
    assert!(decode_framemd5(&ffmpeg_bin, &collect_fmp4(flv_mux)) >= 100);

    let opus_ts = generate_ffmpeg(
        &ffmpeg_bin,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "30",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-b:a",
            "96k",
            "-frame_duration",
            "20",
            "-f",
            "mpegts",
            "pipe:1",
        ],
    );

    let mut ts_ing = TsIngest::new(MuxerConfig::default());
    for (i, chunk) in opus_ts.chunks(7 * TS_PACKET_SIZE).enumerate() {
        ts_ing
            .push(chunk, NOW + Duration::from_millis(i as u64 * 2))
            .expect("H264+Opus TS push");
    }
    ts_ing
        .finish_after_clean_close(NOW + Duration::from_secs(2))
        .expect("H264+Opus TS finish");
    let ts_mux = ts_ing.muxer().expect("H264+Opus TS muxer started");
    check_playlists(ts_mux, "avc1.", "Opus");
    assert!(decode_framemd5(&ffmpeg_bin, &collect_fmp4(ts_mux)) >= 100);
}

#[test]
fn constructed_av1_opus_mpegts_ingest_and_decode_when_ffmpeg_present() {
    let Some(ffmpeg_bin) = find_enhanced_rtmp_ffmpeg() else {
        return;
    };
    let av1_flv = generate_ffmpeg(
        &ffmpeg_bin,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=2",
            "-c:v",
            "libsvtav1",
            "-preset",
            "12",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-b:a",
            "64k",
            "-frame_duration",
            "20",
            "-f",
            "flv",
            "pipe:1",
        ],
    );

    let pmt_pid = Pid::new(0x1000).expect("pmt pid");
    let av1_pid = Pid::new(0x0100).expect("av1 pid");
    let opus_pid = Pid::new(0x0101).expect("opus pid");
    let mut ts = Vec::new();
    let mut pkt = [0xffu8; TS_PACKET_SIZE];
    let mut pat_hdr = PacketHeader::new(Pid::PAT);
    pat_hdr.payload_unit_start_indicator = true;
    pat_hdr.continuity_counter = ContinuityCounter::from_u8(0).expect("cc");
    write_pat(
        &mut pkt,
        pat_hdr,
        1,
        0,
        &[PatEntry {
            program_number: 1,
            pid: pmt_pid,
        }],
    )
    .expect("pat");
    ts.extend_from_slice(&pkt);

    let mut pmt_hdr = PacketHeader::new(pmt_pid);
    pmt_hdr.payload_unit_start_indicator = true;
    pmt_hdr.continuity_counter = ContinuityCounter::from_u8(0).expect("cc");
    write_pmt(
        &mut pkt,
        pmt_hdr,
        1,
        0,
        Some(av1_pid),
        &[
            PmtStream::new(StreamType::Av1, av1_pid, &[0x05, 4, b'A', b'V', b'0', b'1']),
            PmtStream::new(
                StreamType::Opus,
                opus_pid,
                &[0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 2],
            ),
        ],
    )
    .expect("pmt");
    ts.extend_from_slice(&pkt);

    let mut v_cc = 0u8;
    let mut a_cc = 0u8;
    let push_pes =
        |out: &mut Vec<u8>, pid: Pid, cc: &mut u8, stream_id: u8, pts_90k: u64, payload: &[u8]| {
            let mut p = [0xffu8; TS_PACKET_SIZE];
            let mut hdr = PacketHeader::new(pid);
            hdr.payload_unit_start_indicator = true;
            hdr.continuity_counter = ContinuityCounter::from_u8(*cc).expect("cc");
            *cc = (*cc + 1) & 0x0f;
            let pes_hdr = PesHeader {
                stream_id: StreamId::new(stream_id),
                priority: false,
                data_alignment_indicator: false,
                copyright: false,
                original_or_copy: false,
                pts: Some(Timestamp::new(pts_90k).expect("pts")),
                dts: None,
                escr: None,
                header_data_length: 5,
            };
            let pes_len = if stream_id == 0xbd {
                u16::try_from(8 + payload.len()).expect("bounded opus pes")
            } else {
                0
            };
            let first_cap = (184 - pes_hdr.encoded_len()).min(payload.len());
            write_pes_start(&mut p, hdr, None, &pes_hdr, pes_len, &payload[..first_cap])
                .expect("pes start");
            out.extend_from_slice(&p);
            for chunk in payload[first_cap..].chunks(184) {
                let mut ch = PacketHeader::new(pid);
                ch.continuity_counter = ContinuityCounter::from_u8(*cc).expect("cc");
                *cc = (*cc + 1) & 0x0f;
                write_pes_continuation(&mut p, ch, chunk).expect("pes cont");
                out.extend_from_slice(&p);
            }
        };

    let mut pcr_pkt = [0xffu8; TS_PACKET_SIZE];
    write_pcr(
        &mut pcr_pkt,
        PacketHeader::new(av1_pid),
        false,
        false,
        Pcr::from_90khz(0),
    )
    .expect("pcr pkt");
    ts.extend_from_slice(&pcr_pkt);

    for (kind, ms, body) in parse_flv_tags(&av1_flv) {
        let ptype = body[0] & 0x0f;
        if kind == 9 && (ptype == 1 || ptype == 3) {
            push_pes(
                &mut ts,
                av1_pid,
                &mut v_cc,
                0xe0,
                u64::from(ms) * 90,
                &body[5..],
            );
        } else if kind == 8 && ptype == 1 && body.len() > 5 {
            let opus_raw = &body[5..];
            let mut wrapped = vec![0x7f, 0xe0];
            let mut rem = opus_raw.len();
            while rem >= 255 {
                wrapped.push(255);
                rem -= 255;
            }
            wrapped.push(rem as u8);
            wrapped.extend_from_slice(opus_raw);
            push_pes(
                &mut ts,
                opus_pid,
                &mut a_cc,
                0xbd,
                u64::from(ms) * 90,
                &wrapped,
            );
        }
    }
    push_pes(&mut ts, av1_pid, &mut v_cc, 0xe0, 200_000, &[0x12, 0x00]);

    let mut ts_ing = TsIngest::new(MuxerConfig::default());
    for chunk in ts.chunks(7 * TS_PACKET_SIZE) {
        ts_ing.push(chunk, NOW).expect("AV1+Opus TS push");
    }
    ts_ing
        .finish_after_clean_close(NOW + Duration::from_secs(2))
        .expect("finish");
    let muxer = ts_ing.muxer().expect("AV1+Opus TS muxer");
    check_playlists(muxer, "av01.", "Opus");
    assert!(decode_framemd5(&ffmpeg_bin, &collect_fmp4(muxer)) >= 20);
}

#[test]
fn enhanced_rtmp_edge_cases_and_codec_epoch_switch_work_without_external_tools() {
    // Enhanced RTMP avc1, colorInfo metadata ignore, SequenceEnd ignore, and legacy refusal.
    let mut flv = FlvIngest::new(MuxerConfig::default());
    flv.video(0, &[0xd4, b'h', b'v', b'c', b'1', 0, 1, 2], NOW)
        .expect("ignore command frame");
    assert_eq!(
        flv.video(0, &[0x90, b'v', b'p', b'0', b'9', 1, 2, 3], NOW),
        Err(IngestError::UnsupportedVideo)
    );
    assert_eq!(
        flv.video(0, &[0x1c, 1, 0, 0, 0, 1, 2], NOW),
        Err(IngestError::UnsupportedVideo)
    );

    // Mid-stream codec switch: HEVC (hvcc + hvc1) -> AV1 (av1c + av01).
    let vps = [
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x98, 0x09,
    ];
    let sps = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x1e, 0xa0, 0x14, 0x20, 0x79, 0x65, 0x95, 0x9a, 0x49, 0x32, 0xbc, 0x05, 0xa0,
        0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
    ];
    let pps = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
    let hevc_cfg = HevcConfig::from_parameter_sets(&vps, &sps, &pps).expect("hevc cfg");
    let seq_obu = [
        0x0a, 0x0a, 0x00, 0x00, 0x00, 0x03, 0xb4, 0xff, 0x70, 0x0b, 0xe0, 0x01,
    ];
    let av1_cfg = Av1Config::from_sequence_header_obu(&seq_obu).expect("av1 cfg");

    let mut ex_flv = FlvIngest::new(MuxerConfig::default());
    ex_flv.expect_audio(false);
    let mut seq_tag = vec![0x90, b'h', b'v', b'c', b'1'];
    seq_tag.extend_from_slice(&hevc_cfg.hvcc);
    ex_flv.video(0, &seq_tag, NOW).expect("hevc seq");
    ex_flv
        .video_owned(
            0,
            vec![
                0x93, b'h', b'v', b'c', b'1', 0, 0, 0, 4, 0x26, 0x01, 0xaf, 0x01,
            ],
            NOW,
        )
        .expect("hevc idr 1");
    ex_flv
        .video_owned(
            1000,
            vec![
                0x93, b'h', b'v', b'c', b'1', 0, 0, 0, 4, 0x26, 0x01, 0xaf, 0x02,
            ],
            NOW,
        )
        .expect("hevc idr 2");
    assert!(
        ex_flv
            .muxer()
            .expect("hevc muxer")
            .video_config()
            .and_then(|v| v.hevc())
            .is_some()
    );

    let mut av1_seq_tag = vec![0x90, b'a', b'v', b'0', b'1'];
    av1_seq_tag.extend_from_slice(&av1_cfg.av1c);
    ex_flv.video(2000, &av1_seq_tag, NOW).expect("av1 seq");
    let mut av1_frame_tag = vec![0x91, b'a', b'v', b'0', b'1', 0x12, 0x00];
    av1_frame_tag.extend_from_slice(&seq_obu);
    av1_frame_tag.extend_from_slice(&[0x32, 0x02, 0x10, 0x00]);
    let up = ex_flv
        .video_owned(2000, av1_frame_tag, NOW)
        .expect("av1 idr");
    assert!(
        up.restarted,
        "mid-stream codec change must start a new epoch"
    );
    assert!(
        ex_flv
            .muxer()
            .expect("av1 muxer")
            .video_config()
            .and_then(|v| v.av1())
            .is_some()
    );

    let _ = (
        TrackSet::AudioVideo,
        Bytes::new(),
        hevc::nal_type::VPS,
        av1::obu_type::FRAME,
    );
}
