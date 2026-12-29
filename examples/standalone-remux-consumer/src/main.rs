//! Independent consumer of `sapflow-core` and `sapflow-hls` public APIs (LQ7).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sapflow_core::StreamPath;
use sapflow_hls::mpegts_kit::{
    ContinuityCounter, PacketHeader, PatEntry, Pcr, PesHeader, Pid, PmtStream, StreamId,
    StreamType, TS_PACKET_SIZE, Timestamp, write_pat, write_pcr, write_pes_continuation,
    write_pes_start, write_pmt,
};
use sapflow_hls::playlist::{self, RuleCheck};
use sapflow_hls::{MuxerConfig, TsIngest, muxer::Entry};

const START_TIME: SystemTime = SystemTime::UNIX_EPOCH;

struct RemuxSummary {
    segments: usize,
    init_bytes: usize,
    media_bytes: usize,
    codecs_line: String,
    #[cfg_attr(not(test), allow(dead_code))]
    combined_fmp4: Vec<u8>,
}

fn remux_ts_bytes(stream: &StreamPath, ts_bytes: &[u8]) -> Result<RemuxSummary, String> {
    let mut ingest = TsIngest::new(MuxerConfig::default());
    let mut now = START_TIME;
    for chunk in ts_bytes.chunks(7 * TS_PACKET_SIZE) {
        ingest
            .push(chunk, now)
            .map_err(|err| format!("ts ingest failed for {}: {err:?}", stream.event_id()))?;
        now += Duration::from_millis(10);
    }
    ingest
        .finish_after_clean_close(now + Duration::from_secs(2))
        .map_err(|err| format!("ts finish failed for {}: {err:?}", stream.event_id()))?;

    let muxer = ingest
        .muxer()
        .ok_or_else(|| "no media segments produced".to_owned())?;
    if !muxer.has_content() {
        return Err("muxer finished without a completed segment".to_owned());
    }

    let multivariant = playlist::multivariant(muxer);
    let media = playlist::media(muxer, "stream");
    RuleCheck::default()
        .check_with_byte_cap(&media, muxer.window_byte_capped())
        .map_err(|err| format!("Apple RuleCheck failed: {err}"))?;

    let init = muxer.init();
    let mut combined = init.to_vec();
    let mut segments = 0usize;
    let mut media_bytes = 0usize;
    for entry in muxer.entries() {
        if let Entry::Segment(seg) = entry {
            segments += 1;
            for chunk in seg.data.chunks() {
                media_bytes += chunk.len();
                combined.extend_from_slice(chunk);
            }
        }
    }
    if segments == 0 {
        return Err("expected at least one whole segment".to_owned());
    }

    let codecs_line = multivariant
        .lines()
        .find(|l| l.starts_with("#EXT-X-STREAM-INF:"))
        .unwrap_or_default()
        .to_owned();

    Ok(RemuxSummary {
        segments,
        init_bytes: init.len(),
        media_bytes,
        codecs_line,
        combined_fmp4: combined,
    })
}

fn write_hls_outputs(
    out_dir: &Path,
    ts_bytes: &[u8],
    stream: &StreamPath,
) -> Result<RemuxSummary, String> {
    let summary = remux_ts_bytes(stream, ts_bytes)?;
    fs::create_dir_all(out_dir).map_err(|e| format!("create out dir: {e}"))?;

    let mut ingest = TsIngest::new(MuxerConfig::default());
    let mut now = START_TIME;
    for chunk in ts_bytes.chunks(7 * TS_PACKET_SIZE) {
        ingest.push(chunk, now).map_err(|e| format!("{e:?}"))?;
        now += Duration::from_millis(10);
    }
    ingest
        .finish_after_clean_close(now + Duration::from_secs(2))
        .map_err(|e| format!("{e:?}"))?;
    let muxer = ingest.muxer().ok_or_else(|| "missing muxer".to_owned())?;

    fs::write(out_dir.join("index.m3u8"), playlist::multivariant(muxer))
        .map_err(|e| format!("write index.m3u8: {e}"))?;
    fs::write(
        out_dir.join("stream.m3u8"),
        playlist::media(muxer, "stream"),
    )
    .map_err(|e| format!("write stream.m3u8: {e}"))?;
    fs::write(out_dir.join(playlist::init_name("stream")), muxer.init())
        .map_err(|e| format!("write init: {e}"))?;
    for entry in muxer.entries() {
        if let Entry::Segment(seg) = entry {
            let mut body = Vec::with_capacity(seg.data.len());
            for chunk in seg.data.chunks() {
                body.extend_from_slice(chunk);
            }
            fs::write(
                out_dir.join(playlist::segment_name("stream", seg.id)),
                &body,
            )
            .map_err(|e| format!("write segment {}: {e}", seg.id))?;
        }
    }
    Ok(summary)
}

fn synthetic_avc_aac_ts() -> Vec<u8> {
    let pmt_pid = Pid::new(0x1000).expect("pmt pid");
    let v_pid = Pid::new(0x0100).expect("video pid");
    let a_pid = Pid::new(0x0101).expect("audio pid");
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
        Some(v_pid),
        &[
            PmtStream::new(StreamType::H264, v_pid, &[]),
            PmtStream::new(StreamType::AdtsAac, a_pid, &[]),
        ],
    )
    .expect("pmt");
    ts.extend_from_slice(&pkt);

    let mut pcr_pkt = [0xffu8; TS_PACKET_SIZE];
    write_pcr(
        &mut pcr_pkt,
        PacketHeader::new(v_pid),
        false,
        false,
        Pcr::from_90khz(0),
    )
    .expect("pcr");
    ts.extend_from_slice(&pcr_pkt);

    // Minimal valid Baseline H.264 SPS + PPS + IDR Annex-B frame and silent ADTS frames.
    let sps = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x40, 0x7b, 0x20,
    ];
    let pps = [0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80];
    let idr = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xa0];
    let non_idr = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x21, 0x00];

    let mut adts = [
        0xff, 0xf1, 0x4c, 0x80, 0x01, 0xbf, 0xfc, 0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c,
    ];
    let frame_len = adts.len() as u16;
    adts[3] = (adts[3] & 0xfc) | ((frame_len >> 11) as u8 & 0x03);
    adts[4] = ((frame_len >> 3) & 0xff) as u8;
    adts[5] = ((frame_len & 0x07) << 5) as u8 | 0x1f;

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
            let pes_len = if stream_id == 0xc0 {
                u16::try_from(8 + payload.len()).expect("aac pes len")
            } else {
                0
            };
            let first_cap = (184 - pes_hdr.encoded_len()).min(payload.len());
            write_pes_start(&mut p, hdr, None, &pes_hdr, pes_len, &payload[..first_cap])
                .expect("pes");
            out.extend_from_slice(&p);
            for chunk in payload[first_cap..].chunks(184) {
                let mut ch = PacketHeader::new(pid);
                ch.continuity_counter = ContinuityCounter::from_u8(*cc).expect("cc");
                *cc = (*cc + 1) & 0x0f;
                write_pes_continuation(&mut p, ch, chunk).expect("cont");
                out.extend_from_slice(&p);
            }
        };

    for idx in 0..75u64 {
        let pts = idx * 3_000;
        let mut au = Vec::new();
        if idx % 30 == 0 {
            au.extend_from_slice(&sps);
            au.extend_from_slice(&pps);
            au.extend_from_slice(&idr);
        } else {
            au.extend_from_slice(&non_idr);
        }
        push_pes(&mut ts, v_pid, &mut v_cc, 0xe0, pts, &au);
        if idx % 2 == 0 {
            push_pes(&mut ts, a_pid, &mut a_cc, 0xc0, pts, &adts);
        }
    }
    ts
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stream = StreamPath::parse("live/event-standalone-consumer").expect("valid stream path");

    if args.first().map(String::as_str) == Some("--self-test") {
        let summary = remux_ts_bytes(&stream, &synthetic_avc_aac_ts()).expect("self-test remux");
        println!(
            "standalone-remux-consumer ok segments={} init_bytes={} media_bytes={} {}",
            summary.segments, summary.init_bytes, summary.media_bytes, summary.codecs_line
        );
        return;
    }

    if args.len() != 2 {
        eprintln!("usage: standalone-remux-consumer (--self-test | <input.ts> <out-dir>)");
        std::process::exit(2);
    }
    let input = PathBuf::from(&args[0]);
    let out_dir = PathBuf::from(&args[1]);
    let ts = fs::read(&input).expect("read input ts");
    let summary = write_hls_outputs(&out_dir, &ts, &stream).expect("remux outputs");
    println!(
        "wrote {} segments ({} init + {} media bytes) {}",
        summary.segments, summary.init_bytes, summary.media_bytes, summary.codecs_line
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    fn find_ffmpeg() -> Option<String> {
        if Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some("ffmpeg".to_owned());
        }
        if std::env::var_os("SAPFLOW_REQUIRE_FFMPEG").is_some() {
            panic!("SAPFLOW_REQUIRE_FFMPEG is set, but `ffmpeg` is missing from PATH");
        }
        None
    }

    #[test]
    fn remuxes_synthetic_mpegts_using_public_api_only() {
        let stream = StreamPath::parse("live/event-standalone").expect("stream path");
        let summary = remux_ts_bytes(&stream, &synthetic_avc_aac_ts()).expect("remux");
        assert!(summary.segments >= 2);
        assert!(summary.codecs_line.contains("avc1."));
        assert!(summary.codecs_line.contains("mp4a.40.2"));
        assert!(!summary.combined_fmp4.is_empty());
    }

    #[test]
    fn remuxes_generated_ffmpeg_hevc_and_verifies_framemd5_when_ffmpeg_available() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let generated = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30:d=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:d=3",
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
                "-b:a",
                "96k",
                "-f",
                "mpegts",
                "pipe:1",
            ])
            .output()
            .expect("generate hevc ts");
        assert!(generated.status.success());

        let stream = StreamPath::parse("live/event-standalone-hevc").expect("stream path");
        let summary = remux_ts_bytes(&stream, &generated.stdout).expect("hevc remux");
        assert!(summary.codecs_line.contains("hvc1."));

        let mut decode = Command::new(&ffmpeg)
            .args([
                "-nostdin", "-v", "error", "-xerror", "-i", "pipe:0", "-f", "framemd5", "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn framemd5");
        decode
            .stdin
            .take()
            .expect("stdin")
            .write_all(&summary.combined_fmp4)
            .expect("write fmp4");
        let out = decode.wait_with_output().expect("wait decode");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let frames = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .count();
        assert!(frames >= 60, "expected >= 60 decoded frames, got {frames}");
    }
}
