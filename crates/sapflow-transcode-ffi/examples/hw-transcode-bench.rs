//! Hardware-first zero-copy live ABR transcoding benchmark binary.
//!
//! Reads a generated H.264 or HEVC fragmented MP4 source file, decodes and scales
//! in GPU memory (`VideoToolbox` + `IOSurface` + `Metal`-compatible buffers on
//! macOS), encodes one H.264 rendition per `--rung`, packages each into LL-HLS
//! fragmented MP4 via `sapflow-hls`, and prints scalar metrics as JSON.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::time::{Duration, Instant, SystemTime};

use sapflow_hls::codec::{H264Config, access_unit_avcc};
use sapflow_hls::fmp4_kit::read::{TrackCodec, parse_fragment_prefix, parse_init_prefix};
use sapflow_hls::{EsIngest, MuxerConfig, PartLookup};
use sapflow_transcode_ffi::{
    CodecKind, RenditionSpec, SessionMode, TranscodeSession, TranscodedSample,
};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn arg_u32(args: &[String], flag: &str, default: u32) -> u32 {
    arg_value(args, flag)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Parses one `WIDTHxHEIGHT:BITRATE:PATH` rung.
fn parse_rung(text: &str) -> Option<(u16, u16, u32, PathBuf)> {
    let mut parts = text.splitn(3, ':');
    let (width, height) = parts.next()?.split_once('x')?;
    let bitrate = parts.next()?.parse().ok()?;
    let path = PathBuf::from(parts.next()?);
    Some((width.parse().ok()?, height.parse().ok()?, bitrate, path))
}

fn usage() -> ! {
    eprintln!(
        "usage: hw-transcode-bench --input <fmp4> --rung <WxH:bitrate:out.mp4> [--rung ...] [--mode live|file] [--fps 30] [--kf 30]"
    );
    process::exit(2);
}

fn collect_fmp4(muxer: &sapflow_hls::Muxer) -> Vec<u8> {
    let mut out = muxer.init().to_vec();
    for id in muxer.epoch_first_part_id()..muxer.next_part_id() {
        if let PartLookup::Found(p) = muxer.part(id) {
            out.extend_from_slice(&p.data);
        }
    }
    out
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let Some(input_path) = arg_value(&args, "--input").map(PathBuf::from) else {
        usage();
    };
    let mode = match arg_value(&args, "--mode").as_deref() {
        None | Some("file") => SessionMode::File,
        Some("live") => SessionMode::Live,
        Some(_) => usage(),
    };
    let Some(rungs) = args
        .windows(2)
        .filter(|w| w[0] == "--rung")
        .map(|w| parse_rung(&w[1]))
        .collect::<Option<Vec<_>>>()
        .filter(|rungs| !rungs.is_empty())
    else {
        usage();
    };
    let fps = arg_u32(&args, "--fps", 30) as u16;
    let kf = arg_u32(&args, "--kf", 30) as u16;

    let total_start = Instant::now();
    let mp4 = fs::read(&input_path).expect("read input fmp4");
    let (init, mut rest) = parse_init_prefix(&mp4).expect("parse init segment");
    let track = init.tracks().next().expect("video track in init");
    let (source_codec, source_config) = match track.codec {
        TrackCodec::Avc(c) => (CodecKind::H264, c.raw),
        TrackCodec::Hevc(c) => (CodecKind::Hevc, c.raw),
        _ => panic!("expected an H.264 or HEVC source track"),
    };
    let fallback_duration = init
        .track_defaults(track.track_id)
        .map(|d| d.default_sample_duration)
        .unwrap_or(3_000);
    let fallback_size = init
        .track_defaults(track.track_id)
        .map(|d| d.default_sample_size);

    let renditions: Vec<RenditionSpec> = rungs
        .iter()
        .enumerate()
        .map(|(id, &(width, height, bitrate_bps, _))| RenditionSpec {
            id: id as u8,
            codec: CodecKind::H264,
            width,
            height,
            bitrate_bps,
            fps,
            keyframe_interval_frames: kf,
            allow_b_frames: false,
        })
        .collect();

    let transcode_start = Instant::now();
    let mut session = TranscodeSession::with_mode(mode, source_codec, source_config, &renditions)
        .expect("create hardware transcode session");

    let cfg = MuxerConfig {
        part_min: Duration::from_millis(200),
        segment_min: Duration::from_secs(1),
        ..MuxerConfig::default()
    };
    let mut ingests: Vec<EsIngest> = rungs.iter().map(|_| EsIngest::new(cfg)).collect();
    for ing in &mut ingests {
        ing.set_expect_audio(false);
    }

    let now = SystemTime::UNIX_EPOCH;
    let timescale = u64::from(track.timescale.max(1));
    let mut input_frames = 0u64;
    let mut encoded_packets = 0u64;

    let mut feed_packet = |pkt: TranscodedSample| {
        let idx = usize::from(pkt.rendition_index);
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
            .expect("mux output sample");
        encoded_packets += 1;
    };

    while !rest.is_empty() {
        if rest.len() >= 8 && &rest[4..8] == b"mfra" {
            break;
        }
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
                let dur = u64::from(
                    sample
                        .duration
                        .or(traf.tfhd.default_sample_duration)
                        .unwrap_or(fallback_duration),
                );
                let dts_90k = ((u128::from(cursor) * 90_000) / u128::from(timescale)) as i64;
                let pts_ticks =
                    (i128::from(cursor) + i128::from(sample.cts.unwrap_or(0))).max(0) as u128;
                let pts_90k = ((pts_ticks * 90_000) / u128::from(timescale)) as i64;
                let batch = session
                    .submit_frame(payload, pts_90k, dts_90k, input_frames == 0)
                    .expect("submit frame");
                for pkt in batch {
                    feed_packet(pkt);
                }
                cursor = cursor.saturating_add(dur);
                input_frames += 1;
            }
        }
    }

    for pkt in session.flush().expect("flush session") {
        feed_packet(pkt);
    }
    let transcode_wall_ms = transcode_start.elapsed().as_secs_f64() * 1000.0;

    let mut out_bytes = 0usize;
    for (ingest, (_, _, _, path)) in ingests.iter().zip(&rungs) {
        let bytes = collect_fmp4(ingest.muxer().expect("rendition muxer"));
        out_bytes += bytes.len();
        fs::write(path, &bytes).expect("write rendition output");
    }

    let telemetry = session.telemetry();
    let total_wall_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    let secs = (transcode_wall_ms / 1000.0).max(1e-6);

    println!(
        "{{\"mode\":\"{}\",\"input_frames\":{},\"encoded_packets\":{},\"frames_decoded\":{},\"frames_encoded\":{},\"hardware_accelerated\":{},\"zero_copy_surface\":{},\"metal_compatible_surfaces\":{},\"gpu_surface_transfers\":{},\"transcode_wall_ms\":{:.3},\"total_wall_ms\":{:.3},\"fps_in\":{:.2},\"fps_out_total\":{:.2},\"real_time_encoding\":{},\"out_bytes\":{}}}",
        if mode == SessionMode::File {
            "file"
        } else {
            "live"
        },
        input_frames,
        encoded_packets,
        telemetry.frames_decoded,
        telemetry.frames_encoded,
        telemetry.hardware_accelerated,
        telemetry.zero_copy_surface,
        telemetry.metal_compatible_surfaces,
        telemetry.gpu_surface_transfers,
        transcode_wall_ms,
        total_wall_ms,
        input_frames as f64 / secs,
        telemetry.frames_encoded as f64 / secs,
        telemetry.real_time_encoding,
        out_bytes,
    );
}
